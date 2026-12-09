//! Linux 被控端（X11 会话）。
//!
//! - 采集：XShm 把根窗口里当前显示器的区域读进共享内存；XDamage 告诉我们画面有没有变化，没变就不截。
//! - 编码：共享内存登记给 CUDA，DMA 拷进显存，交给 NVENC（见 [`nvenc`]）。CPU 不碰像素，5K 画面也拷得动。
//! - 光标：不画进画面（XShm 读到的本来就没有光标），由 XFixes 读出光标名称，换成标准形状发给控制端；
//!   没有名字的光标按图片和光标主题比对（见 [`cursor_theme`]）。
//! - 输入：XTest，见 [`input`]。
//!
//! Wayland 会话暂不支持（需要经过桌面门户授权）。

pub mod cuda;
mod cursor_theme;
pub mod input;
mod nvenc;

use crate::source::{Area, EncodedFrame, VideoSource};
use crate::{now_us, Args};
use anyhow::{bail, Context, Result};
use rc_protocol::{Codec, CursorShape, DisplayInfo};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// 当前图形会话是不是 X11（Wayland 下 XShm 只能截到 XWayland 窗口，没法用）。
pub fn check_session() -> Result<()> {
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
        bail!("当前是 Wayland 会话，暂不支持被控制。请在登录界面右下角的齿轮里选择“Ubuntu on Xorg”后重新登录");
    }
    if std::env::var_os("DISPLAY").is_none() {
        bail!("没有图形会话（DISPLAY 未设置）：请在桌面里启动 SuperControl");
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Monitor {
    name: String,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    primary: bool,
}

fn monitors(conn: &RustConnection, root: u32) -> Result<Vec<Monitor>> {
    let reply = conn.randr_get_monitors(root, true)?.reply()?;
    let mut out = Vec::new();
    for m in reply.monitors {
        let name = conn
            .get_atom_name(m.name)?
            .reply()
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_default();
        out.push(Monitor { name, x: m.x, y: m.y, w: m.width, h: m.height, primary: m.primary });
    }
    // 主显示器排在前面
    out.sort_by_key(|m| (!m.primary, m.x, m.y));
    if out.is_empty() {
        let s = &conn.setup().roots[0];
        out.push(Monitor { name: "屏幕".into(), x: 0, y: 0, w: s.width_in_pixels, h: s.height_in_pixels, primary: true });
    }
    Ok(out)
}

/// 显示器的刷新率（取当前所有 CRTC 里最高的），读不到时按 60。
fn refresh_rate(conn: &RustConnection, root: u32) -> u32 {
    let Ok(Ok(res)) = conn.randr_get_screen_resources_current(root).map(|c| c.reply()) else { return 60 };
    let mut best = 0.0f64;
    for crtc in &res.crtcs {
        let Ok(Ok(info)) = conn.randr_get_crtc_info(*crtc, res.config_timestamp).map(|c| c.reply()) else { continue };
        if let Some(mode) = res.modes.iter().find(|m| m.id == info.mode) {
            let total = mode.htotal as f64 * mode.vtotal as f64;
            if total > 0.0 {
                best = best.max(mode.dot_clock as f64 / total);
            }
        }
    }
    if best >= 1.0 {
        best.round() as u32
    } else {
        60
    }
}

/// 和 X 服务器共享的一块内存（memfd），XShm 把画面直接写进来。
struct Shm {
    seg: u32,
    ptr: *mut u8,
    len: usize,
}

impl Shm {
    fn new(conn: &RustConnection, len: usize) -> Result<Self> {
        unsafe {
            let fd = libc::memfd_create(c"supercontrol-capture".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                bail!("memfd_create 失败: {}", std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            use std::os::fd::AsRawFd;
            if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) != 0 {
                bail!("ftruncate 失败: {}", std::io::Error::last_os_error());
            }
            let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if ptr == libc::MAP_FAILED {
                bail!("mmap 失败: {}", std::io::Error::last_os_error());
            }
            let seg = conn.generate_id()?;
            conn.shm_attach_fd(seg, fd, false)?;
            conn.flush()?;
            Ok(Self { seg, ptr: ptr as *mut u8, len })
        }
    }

    fn free(self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg);
        let _ = conn.flush();
        unsafe { libc::munmap(self.ptr as *mut _, self.len) };
    }
}

/// 一块显示器的采集与编码资源（切换显示器时整体重建）。
struct Pipeline {
    shm: Shm,
    registered: bool,
    enc: nvenc::Encoder,
}

impl Pipeline {
    fn new(conn: &RustConnection, cuda: &Arc<cuda::Cuda>, w: u32, h: u32, fps: u32, bitrate: u32, codec: Codec) -> Result<Self> {
        let shm = Shm::new(conn, w as usize * h as usize * 4)?;
        let registered = cuda.register_host(shm.ptr as *mut _, shm.len);
        if !registered {
            eprintln!("注意：截屏内存无法锁页，画面拷贝会占用较多 CPU");
        }
        match nvenc::Encoder::new(cuda.clone(), w, h, fps, bitrate, codec) {
            Ok(enc) => Ok(Self { shm, registered, enc }),
            Err(e) => {
                if registered {
                    cuda.unregister_host(shm.ptr as *mut _);
                }
                shm.free(conn);
                Err(e)
            }
        }
    }

    fn free(self, conn: &RustConnection, cuda: &cuda::Cuda) {
        let Pipeline { shm, registered, enc } = self;
        drop(enc);
        if registered {
            cuda.unregister_host(shm.ptr as *mut _);
        }
        shm.free(conn);
    }
}

/// 每 5 秒打印一次平均耗时。
struct Profile {
    since: Instant,
    frames: u32,
    capture: Duration,
    encode: Duration,
}

impl Profile {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, capture: Duration::ZERO, encode: Duration::ZERO }
    }

    fn add(&mut self, capture: Duration, encode: Duration) {
        self.frames += 1;
        self.capture += capture;
        self.encode += encode;
        let elapsed = self.since.elapsed();
        if elapsed >= Duration::from_secs(5) {
            let avg = |d: Duration| d.as_secs_f64() * 1000.0 / self.frames as f64;
            println!(
                "性能: {:.0} fps，截屏 {:.1} ms，编码 {:.1} ms",
                self.frames as f64 / elapsed.as_secs_f64(),
                avg(self.capture),
                avg(self.encode)
            );
            *self = Self::new();
        }
    }
}

pub struct LinuxSource {
    conn: RustConnection,
    root: u32,
    damage: u32,
    cuda: Arc<cuda::Cuda>,
    pipe: Option<Pipeline>,
    monitors: Vec<Monitor>,
    current: usize,
    area: Area,
    fps: u32,
    bitrate: u32,
    codec: Codec,
    frame_interval: Duration,
    next_tick: Instant,
    /// 上次截屏之后画面有变化
    dirty: bool,
    /// 显存里有一帧可以重新编码（补关键帧用）
    have_frame: bool,
    pending_key: bool,
    prof: Profile,
    cursor: (u32, CursorShape),
    theme_cursors: cursor_theme::ThemeCursors,
}

impl LinuxSource {
    pub fn new(args: &Args, codecs: &[Codec]) -> Result<Self> {
        check_session()?;
        let (conn, screen) = RustConnection::connect(None).context("连接 X 服务器失败")?;
        let root = conn.setup().roots[screen].root;
        conn.shm_query_version()?.reply().context("X 服务器不支持 MIT-SHM")?;
        conn.damage_query_version(1, 1)?.reply().context("X 服务器不支持 DAMAGE")?;
        conn.xfixes_query_version(5, 0)?.reply().context("X 服务器不支持 XFIXES")?;
        let damage = conn.generate_id()?;
        conn.damage_create(damage, root, damage::ReportLevel::NON_EMPTY)?;

        let resources = conn
            .get_property(false, root, xproto::AtomEnum::RESOURCE_MANAGER, xproto::AtomEnum::STRING, 0, 1 << 20)?
            .reply()
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        let theme_cursors = cursor_theme::ThemeCursors::new(&resources);

        let monitors = monitors(&conn, root)?;
        let m = monitors[0].clone();
        let codec = pick_codec(codecs, m.w as u32)?;
        let fps = args.fps.unwrap_or_else(|| refresh_rate(&conn, root)).clamp(1, 240);
        let cuda = Arc::new(cuda::Cuda::new()?);
        let pipe = Pipeline::new(&conn, &cuda, m.w as u32, m.h as u32, fps, args.bitrate, codec)?;
        println!("采集 {}（{}x{}）@ {fps}Hz，NVENC {}，{} Mbps", m.name, m.w, m.h, codec.name(), args.bitrate);
        Ok(Self {
            area: Arc::new(Mutex::new((m.x as f64, m.y as f64, m.w as f64, m.h as f64))),
            conn,
            root,
            damage,
            cuda,
            pipe: Some(pipe),
            monitors,
            current: 0,
            fps,
            bitrate: args.bitrate,
            codec,
            frame_interval: Duration::from_secs(1) / fps,
            next_tick: Instant::now(),
            dirty: true,
            have_frame: false,
            pending_key: true,
            prof: Profile::new(),
            cursor: (u32::MAX, CursorShape::Arrow),
            theme_cursors,
        })
    }

    /// 当前显示器在根窗口里的位置，交给输入注入使用（切换显示器时随之更新）。
    pub fn area(&self) -> Area {
        self.area.clone()
    }

    fn monitor(&self) -> &Monitor {
        &self.monitors[self.current]
    }

    /// 截屏并拷进编码器的输入显存。
    fn capture(&mut self) -> Result<()> {
        let m = self.monitor().clone();
        let pipe = self.pipe.as_ref().context("编码器未就绪")?;
        self.conn
            .shm_get_image(self.root, m.x, m.y, m.w, m.h, !0, ImageFormat::Z_PIXMAP.into(), pipe.shm.seg, 0)?
            .reply()
            .context("截屏失败")?;
        let row = m.w as usize * 4;
        self.cuda.copy_to_device(pipe.shm.ptr as *const _, row, pipe.enc.input, pipe.enc.input_pitch, row, m.h as usize)?;
        let _ = pipe.registered;
        self.have_frame = true;
        Ok(())
    }
}

/// HEVC 优先；H.264 的硬件编码最大只到 4096 宽。
fn pick_codec(codecs: &[Codec], width: u32) -> Result<Codec> {
    for &c in codecs {
        if c == Codec::H264 && width > 4096 {
            continue;
        }
        return Ok(c);
    }
    bail!("控制端只支持 H.264，而这块显示器宽 {width} 像素，超出了 H.264 硬件编码的上限（4096）")
}

/// X 光标名称 → 标准形状（GNOME 用 CSS 名称，老程序用 X 光标字体的名称）。
fn shape_from_name(name: &str) -> CursorShape {
    use CursorShape::*;
    match name {
        "text" | "xterm" | "ibeam" | "vertical-text" => Text,
        "pointer" | "hand" | "hand1" | "hand2" | "pointing_hand" => Hand,
        "wait" | "watch" => Wait,
        "progress" | "left_ptr_watch" | "half-busy" => Progress,
        "crosshair" | "cross" | "tcross" | "cell" | "plus" => Crosshair,
        "ns-resize" | "n-resize" | "s-resize" | "row-resize" | "sb_v_double_arrow" | "v_double_arrow" | "top_side" | "bottom_side" => ResizeNS,
        "ew-resize" | "e-resize" | "w-resize" | "col-resize" | "sb_h_double_arrow" | "h_double_arrow" | "left_side" | "right_side" => ResizeEW,
        "nwse-resize" | "nw-resize" | "se-resize" | "top_left_corner" | "bottom_right_corner" | "bd_double_arrow" | "size_fdiag" => ResizeNWSE,
        "nesw-resize" | "ne-resize" | "sw-resize" | "top_right_corner" | "bottom_left_corner" | "fd_double_arrow" | "size_bdiag" => ResizeNESW,
        "move" | "dnd-move" | "all-scroll" | "fleur" | "grabbing" | "grab" | "size_all" => Move,
        "not-allowed" | "no-drop" | "crossed_circle" | "forbidden" => NotAllowed,
        "help" | "question_arrow" | "whats_this" | "left_ptr_help" => Help,
        _ => Arrow,
    }
}

impl VideoSource for LinuxSource {
    fn size(&self) -> (u32, u32) {
        let m = self.monitor();
        (m.w as u32, m.h as u32)
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn codec(&self) -> Codec {
        self.codec
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.monitors
            .iter()
            .map(|m| DisplayInfo { name: m.name.clone(), width: m.w as u32, height: m.h as u32, primary: m.primary })
            .collect()
    }

    fn current_display(&self) -> u32 {
        self.current as u32
    }

    fn select_display(&mut self, index: u32) -> Result<()> {
        let m = self.monitors.get(index as usize).context("没有这块显示器")?.clone();
        if index as usize == self.current {
            return Ok(());
        }
        if m.w as u32 > 4096 && self.codec == Codec::H264 {
            bail!("这块显示器超出了 H.264 硬件编码的上限");
        }
        if let Some(old) = self.pipe.take() {
            old.free(&self.conn, &self.cuda);
        }
        self.pipe = Some(Pipeline::new(&self.conn, &self.cuda, m.w as u32, m.h as u32, self.fps, self.bitrate, self.codec)?);
        self.current = index as usize;
        *self.area.lock().unwrap() = (m.x as f64, m.y as f64, m.w as f64, m.h as f64);
        self.dirty = true;
        self.have_frame = false;
        self.pending_key = true;
        println!("采集 {}（{}x{}）", m.name, m.w, m.h);
        Ok(())
    }

    fn cursor(&mut self) -> Option<CursorShape> {
        let reply = self.conn.xfixes_get_cursor_image_and_name().ok()?.reply().ok()?;
        if reply.cursor_serial != self.cursor.0 {
            let name = String::from_utf8_lossy(&reply.name).into_owned();
            // 没有名字的光标多是程序自己画的；完全透明的就是隐藏了光标
            let shape = if !name.is_empty() {
                shape_from_name(&name)
            } else if reply.cursor_image.iter().all(|p| p >> 24 == 0) {
                CursorShape::Hidden
            } else {
                let (w, h) = (reply.width as u32, reply.height as u32);
                self.theme_cursors
                    .lookup(w, h, reply.xhot as u32, reply.yhot as u32, &reply.cursor_image)
                    .unwrap_or(CursorShape::Arrow)
            };
            self.cursor = (reply.cursor_serial, shape);
        }
        Some(self.cursor.1)
    }

    fn next_frame(&mut self, force_key: bool) -> Result<Option<EncodedFrame>> {
        self.pending_key |= force_key;
        // 按帧率节拍走：落后太多就从现在重新计时，不追帧
        let now = Instant::now();
        if self.next_tick > now {
            std::thread::sleep(self.next_tick - now);
        }
        self.next_tick = (self.next_tick + self.frame_interval).max(Instant::now());

        while let Some(ev) = self.conn.poll_for_event()? {
            if let Event::DamageNotify(_) = ev {
                self.dirty = true;
            }
        }
        if !self.dirty && !(self.pending_key && self.have_frame) {
            return Ok(None);
        }
        let capture_us = now_us();
        let t0 = Instant::now();
        if self.dirty || !self.have_frame {
            // 先清掉累计的变化区域再截屏：截屏之后的变化会再次通知
            self.conn.damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)?;
            self.dirty = false;
            self.capture()?;
        }
        let t1 = Instant::now();
        let (data, keyframe) = self.pipe.as_mut().context("编码器未就绪")?.enc.encode(self.pending_key)?;
        self.prof.add(t1 - t0, t1.elapsed());
        if keyframe {
            self.pending_key = false;
        }
        Ok(Some(EncodedFrame { data, keyframe, capture_us }))
    }
}

impl Drop for LinuxSource {
    fn drop(&mut self) {
        if let Some(p) = self.pipe.take() {
            p.free(&self.conn, &self.cuda);
        }
        let _ = self.conn.damage_destroy(self.damage);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_choice() {
        assert_eq!(pick_codec(&[Codec::Hevc, Codec::H264], 5120).unwrap(), Codec::Hevc);
        assert_eq!(pick_codec(&[Codec::H264, Codec::Hevc], 5120).unwrap(), Codec::Hevc);
        assert_eq!(pick_codec(&[Codec::H264], 1920).unwrap(), Codec::H264);
        assert!(pick_codec(&[Codec::H264], 5120).is_err());
    }

    #[test]
    fn cursor_names() {
        assert_eq!(shape_from_name("text"), CursorShape::Text);
        assert_eq!(shape_from_name("xterm"), CursorShape::Text);
        assert_eq!(shape_from_name("hand2"), CursorShape::Hand);
        assert_eq!(shape_from_name("left_ptr"), CursorShape::Arrow);
        assert_eq!(shape_from_name("sb_h_double_arrow"), CursorShape::ResizeEW);
    }
}
