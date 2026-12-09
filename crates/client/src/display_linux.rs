//! Linux 远程画面：FFmpeg（libavcodec，运行时动态加载）解码，wgpu 画到窗口上。
//!
//! 解码优先用 NVIDIA 硬件解码（`hevc_cuvid` / `h264_cuvid`），没有就用软件解码。
//! 解出的 YUV 平面上传为纹理，着色器里按码流标注的色彩矩阵转成 RGB，等比缩放、留黑边。

use anyhow::{bail, Context, Result};
use eframe::wgpu;
use rc_protocol::Codec;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::Arc;
use winit::window::Window;

/// 软件解码时 H.264 比 HEVC 快得多；有 NVIDIA 硬件解码时两者都行，HEVC 码率更省。
pub fn supported_codecs() -> Vec<Codec> {
    match Av::load() {
        Ok(av) if av.has_decoder(c"hevc_cuvid") => vec![Codec::Hevc, Codec::H264],
        Ok(_) => vec![Codec::H264, Codec::Hevc],
        Err(e) => {
            eprintln!("{e:#}");
            vec![Codec::H264, Codec::Hevc]
        }
    }
}

pub struct VideoSink {
    window: Arc<Window>,
    codec: Codec,
    decoder: Option<Decoder>,
    renderer: Option<Renderer>,
    failed: bool,
}

impl VideoSink {
    pub fn attach(window: Arc<Window>, codec: Codec) -> Self {
        Self { window, codec, decoder: None, renderer: None, failed: false }
    }

    /// 提交一个访问单元。返回 `false` 表示无法解码（调用方会请求关键帧）。
    pub fn push(&mut self, au: &[u8]) -> bool {
        if self.failed {
            return false;
        }
        if self.decoder.is_none() {
            match Decoder::new(self.codec) {
                Ok(d) => self.decoder = Some(d),
                Err(e) => {
                    eprintln!("无法创建解码器: {e:#}");
                    self.failed = true;
                    return false;
                }
            }
        }
        let dec = self.decoder.as_mut().unwrap();
        let ok = match dec.decode(au) {
            Ok(Some(frame)) => {
                if self.renderer.is_none() {
                    match Renderer::new(self.window.clone()) {
                        Ok(r) => self.renderer = Some(r),
                        Err(e) => {
                            eprintln!("无法初始化显示: {e:#}");
                            self.failed = true;
                            return false;
                        }
                    }
                }
                self.renderer.as_mut().unwrap().draw(&frame);
                true
            }
            Ok(None) => true,
            Err(e) => {
                eprintln!("解码失败: {e:#}");
                false
            }
        };
        ok
    }
}

// ---------------------------------------------------------------------------
// FFmpeg

type FindByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type AllocCtx = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FreeCtx = unsafe extern "C" fn(*mut *mut c_void);
type Open2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int;
type SendPacket = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type ReceiveFrame = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type PacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type PacketFree = unsafe extern "C" fn(*mut *mut c_void);
type FrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FrameFree = unsafe extern "C" fn(*mut *mut c_void);
type OptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type OptGetInt = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut i64) -> c_int;

struct Av {
    find_by_name: FindByName,
    alloc_ctx: AllocCtx,
    free_ctx: FreeCtx,
    open2: Open2,
    send_packet: SendPacket,
    receive_frame: ReceiveFrame,
    packet_alloc: PacketAlloc,
    packet_free: PacketFree,
    frame_alloc: FrameAlloc,
    frame_free: FrameFree,
    opt_set: OptSet,
    opt_get_int: OptGetInt,
    _libs: (libloading::Library, libloading::Library),
}

fn open_any(names: &[&str]) -> Result<libloading::Library> {
    for n in names {
        if let Ok(l) = unsafe { libloading::Library::new(n) } {
            return Ok(l);
        }
    }
    bail!("找不到 {}（请安装 FFmpeg：sudo apt install ffmpeg）", names[0])
}

impl Av {
    fn load() -> Result<Self> {
        let codec = open_any(&["libavcodec.so.61", "libavcodec.so.60", "libavcodec.so.59", "libavcodec.so.58"])?;
        let util = open_any(&["libavutil.so.59", "libavutil.so.58", "libavutil.so.57", "libavutil.so.56"])?;
        unsafe {
            Ok(Self {
                find_by_name: *codec.get(b"avcodec_find_decoder_by_name\0")?,
                alloc_ctx: *codec.get(b"avcodec_alloc_context3\0")?,
                free_ctx: *codec.get(b"avcodec_free_context\0")?,
                open2: *codec.get(b"avcodec_open2\0")?,
                send_packet: *codec.get(b"avcodec_send_packet\0")?,
                receive_frame: *codec.get(b"avcodec_receive_frame\0")?,
                packet_alloc: *codec.get(b"av_packet_alloc\0")?,
                packet_free: *codec.get(b"av_packet_free\0")?,
                frame_alloc: *util.get(b"av_frame_alloc\0")?,
                frame_free: *util.get(b"av_frame_free\0")?,
                opt_set: *util.get(b"av_opt_set\0")?,
                opt_get_int: *util.get(b"av_opt_get_int\0")?,
                _libs: (codec, util),
            })
        }
    }

    fn has_decoder(&self, name: &CStr) -> bool {
        unsafe { !(self.find_by_name)(name.as_ptr()).is_null() }
    }
}

/// AVFrame / AVPacket 开头这几个字段的位置在 FFmpeg 4 到 7 之间没有变过。
mod layout {
    pub const FRAME_DATA: usize = 0;
    pub const FRAME_LINESIZE: usize = 64;
    pub const FRAME_WIDTH: usize = 104;
    pub const FRAME_HEIGHT: usize = 108;
    pub const FRAME_FORMAT: usize = 116;
    pub const PACKET_DATA: usize = 24;
    pub const PACKET_SIZE: usize = 32;
}

const PIX_YUV420P: i32 = 0;
const PIX_YUVJ420P: i32 = 12;
const PIX_NV12: i32 = 23;
const EAGAIN: c_int = -11;
const AV_OPT_SEARCH_CHILDREN: c_int = 1;

struct Decoder {
    av: Av,
    ctx: *mut c_void,
    pkt: *mut c_void,
    frame: *mut c_void,
    /// receive_frame 失败时也会清空传入的帧，所以先收到这里，成功再与 frame 交换
    spare: *mut c_void,
}

// 只在接收线程里使用
unsafe impl Send for Decoder {}

/// 一帧解码结果（借用解码器内部的缓冲，下次解码前有效）。
struct Frame<'a> {
    width: u32,
    height: u32,
    /// 平面：Y, U, V（NV12 时只有 Y 和交错的 UV）
    planes: Vec<(&'a [u8], u32)>,
    nv12: bool,
    /// YCbCr → RGB 矩阵（3 行，每行 4 个数：系数和偏移）
    matrix: [[f32; 4]; 3],
}

impl Decoder {
    fn new(codec: Codec) -> Result<Self> {
        let av = Av::load()?;
        let (hw, sw) = match codec {
            Codec::Hevc => (c"hevc_cuvid", c"hevc"),
            Codec::H264 => (c"h264_cuvid", c"h264"),
        };
        unsafe {
            for (name, hardware) in [(hw, true), (sw, false)] {
                let dec = (av.find_by_name)(name.as_ptr());
                if dec.is_null() {
                    continue;
                }
                let mut ctx = (av.alloc_ctx)(dec);
                if ctx.is_null() {
                    continue;
                }
                // 低延迟：不缓存帧（cuvid 的显示延迟也随之为 0）；软件解码只用切片多线程，帧多线程会多压几帧
                (av.opt_set)(ctx, c"flags".as_ptr(), c"+low_delay".as_ptr(), AV_OPT_SEARCH_CHILDREN);
                if !hardware {
                    (av.opt_set)(ctx, c"threads".as_ptr(), c"8".as_ptr(), AV_OPT_SEARCH_CHILDREN);
                    (av.opt_set)(ctx, c"thread_type".as_ptr(), c"slice".as_ptr(), AV_OPT_SEARCH_CHILDREN);
                }
                let r = (av.open2)(ctx, dec, std::ptr::null_mut());
                if r < 0 {
                    eprintln!("打开解码器 {} 失败（{r}）", name.to_string_lossy());
                    (av.free_ctx)(&mut ctx);
                    continue;
                }
                println!("解码器: {}", name.to_string_lossy());
                let pkt = (av.packet_alloc)();
                let frame = (av.frame_alloc)();
                let spare = (av.frame_alloc)();
                return Ok(Self { av, ctx, pkt, frame, spare });
            }
        }
        bail!("FFmpeg 里没有可用的 {} 解码器", sw.to_string_lossy())
    }

    fn decode(&mut self, au: &[u8]) -> Result<Option<Frame<'_>>> {
        unsafe {
            let pkt = self.pkt as *mut u8;
            *(pkt.add(layout::PACKET_DATA) as *mut *const u8) = au.as_ptr();
            *(pkt.add(layout::PACKET_SIZE) as *mut c_int) = au.len() as c_int;
            let r = (self.av.send_packet)(self.ctx, self.pkt);
            *(pkt.add(layout::PACKET_DATA) as *mut *const u8) = std::ptr::null();
            *(pkt.add(layout::PACKET_SIZE) as *mut c_int) = 0;
            if r < 0 && r != EAGAIN {
                bail!("送入数据失败（{r}）");
            }
            // 取出所有已解出的帧，只显示最新的一帧
            let mut got = false;
            loop {
                let r = (self.av.receive_frame)(self.ctx, self.spare);
                if r < 0 {
                    break;
                }
                std::mem::swap(&mut self.frame, &mut self.spare);
                got = true;
            }
            if !got {
                return Ok(None);
            }
            let f = self.frame as *const u8;
            let width = *(f.add(layout::FRAME_WIDTH) as *const c_int) as u32;
            let height = *(f.add(layout::FRAME_HEIGHT) as *const c_int) as u32;
            let format = *(f.add(layout::FRAME_FORMAT) as *const c_int);
            let data = f.add(layout::FRAME_DATA) as *const *const u8;
            let linesize = f.add(layout::FRAME_LINESIZE) as *const c_int;
            let plane = |i: usize, rows: u32| {
                let stride = *linesize.add(i) as u32;
                (std::slice::from_raw_parts(*data.add(i), (stride * rows) as usize), stride)
            };
            let ch = height.div_ceil(2);
            let (planes, nv12) = match format {
                PIX_NV12 => (vec![plane(0, height), plane(1, ch)], true),
                PIX_YUV420P | PIX_YUVJ420P => (vec![plane(0, height), plane(1, ch), plane(2, ch)], false),
                other => bail!("不支持的像素格式 {other}"),
            };
            let mut space = 0i64;
            let mut range = 0i64;
            (self.av.opt_get_int)(self.ctx, c"colorspace".as_ptr(), 0, &mut space);
            (self.av.opt_get_int)(self.ctx, c"color_range".as_ptr(), 0, &mut range);
            let full = range == 2 || format == PIX_YUVJ420P;
            Ok(Some(Frame { width, height, planes, nv12, matrix: yuv_matrix(space, full) }))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            (self.av.frame_free)(&mut self.frame);
            (self.av.frame_free)(&mut self.spare);
            (self.av.packet_free)(&mut self.pkt);
            (self.av.free_ctx)(&mut self.ctx);
        }
    }
}

/// 码流标注的色彩矩阵：1 = BT.709，5/6 = BT.601，9 = BT.2020，未标注按 BT.709。
fn yuv_matrix(space: i64, full: bool) -> [[f32; 4]; 3] {
    let (kr, kb) = match space {
        5 | 6 => (0.299, 0.114),
        9 | 10 => (0.2627, 0.0593),
        _ => (0.2126, 0.0722),
    };
    let kg = 1.0 - kr - kb;
    // 先把 Y、Cb、Cr 归一到 [0,1] 与 [-0.5,0.5]
    let (ys, yo, cs) = if full { (1.0, 0.0, 1.0) } else { (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0) };
    let co = -128.0 / 255.0 * cs;
    let rv = 2.0 * (1.0 - kr);
    let bu = 2.0 * (1.0 - kb);
    let gu = -bu * kb / kg;
    let gv = -rv * kr / kg;
    // rgb = M * (y, u, v, 1)
    let row = |a: f32, b: f32| [ys, a * cs, b * cs, yo + (a + b) * co];
    [row(0.0, rv), row(gu, gv), row(bu, 0.0)]
}

// ---------------------------------------------------------------------------
// wgpu 显示

const SHADER: &str = r#"
struct Params { m0: vec4<f32>, m1: vec4<f32>, m2: vec4<f32>, nv12: u32 };
@group(0) @binding(0) var ty: texture_2d<f32>;
@group(0) @binding(1) var tu: texture_2d<f32>;
@group(0) @binding(2) var tv: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> p: Params;

struct Out { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: Out;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

@fragment
fn fs(in: Out) -> @location(0) vec4<f32> {
    let y = textureSample(ty, samp, in.uv).r;
    var u: f32;
    var v: f32;
    if (p.nv12 != 0u) {
        let c = textureSample(tu, samp, in.uv).rg;
        u = c.r;
        v = c.g;
    } else {
        u = textureSample(tu, samp, in.uv).r;
        v = textureSample(tv, samp, in.uv).r;
    }
    let yuv = vec4<f32>(y, u, v, 1.0);
    return vec4<f32>(clamp(vec3<f32>(dot(p.m0, yuv), dot(p.m1, yuv), dot(p.m2, yuv)), vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
"#;

struct Textures {
    size: (u32, u32, bool),
    planes: Vec<wgpu::Texture>,
    bind: wgpu::BindGroup,
}

struct Renderer {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    textures: Option<Textures>,
}

impl Renderer {
    fn new(window: Arc<Window>) -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone())));
        let surface = instance.create_surface(window.clone()).context("创建绘制表面")?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .context("找不到可用的显卡")?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).context("打开显卡")?;
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("窗口不支持显示")?;
        let caps = surface.get_capabilities(&adapter);
        // 有 Mailbox 就用（不撕裂也不等垂直同步）；否则 Fifo，只排一帧
        config.present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        config.desired_maximum_frame_latency = 1;
        // 不用 sRGB 格式：着色器输出的已经是要显示的值
        if let Some(f) = caps.formats.iter().find(|f| !f.is_srgb()) {
            config.format = *f;
        }
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(config.format.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self { window, surface, device, queue, config, pipeline, layout, sampler, params, textures: None })
    }

    fn textures(&mut self, w: u32, h: u32, nv12: bool) -> &Textures {
        if self.textures.as_ref().is_none_or(|t| t.size != (w, h, nv12)) {
            let make = |w: u32, h: u32, format| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let planes = if nv12 {
                vec![make(w, h, wgpu::TextureFormat::R8Unorm), make(cw, ch, wgpu::TextureFormat::Rg8Unorm), make(1, 1, wgpu::TextureFormat::R8Unorm)]
            } else {
                vec![make(w, h, wgpu::TextureFormat::R8Unorm), make(cw, ch, wgpu::TextureFormat::R8Unorm), make(cw, ch, wgpu::TextureFormat::R8Unorm)]
            };
            let views: Vec<_> = planes.iter().map(|t| t.create_view(&Default::default())).collect();
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&views[0]) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&views[1]) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&views[2]) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                    wgpu::BindGroupEntry { binding: 4, resource: self.params.as_entire_binding() },
                ],
            });
            self.textures = Some(Textures { size: (w, h, nv12), planes, bind });
        }
        self.textures.as_ref().unwrap()
    }

    fn draw(&mut self, f: &Frame) {
        // 窗口大小变了就重新配置
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        if (size.width, size.height) != (self.config.width, self.config.height) {
            self.config.width = size.width;
            self.config.height = size.height;
            self.surface.configure(&self.device, &self.config);
        }

        let mut params = [0u8; 64];
        for (i, v) in f.matrix.iter().flatten().enumerate() {
            params[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
        }
        params[48..52].copy_from_slice(&(f.nv12 as u32).to_ne_bytes());
        self.queue.write_buffer(&self.params, 0, &params);

        let (cw, ch) = (f.width.div_ceil(2), f.height.div_ceil(2));
        let queue = self.queue.clone();
        let tex = self.textures(f.width, f.height, f.nv12);
        for (i, (data, stride)) in f.planes.iter().enumerate() {
            let (w, h) = if i == 0 { (f.width, f.height) } else { (cw, ch) };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &tex.planes[i], mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(*stride), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }

        let out = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            _ => return,
        };
        let view = out.texture.create_view(&Default::default());
        // 等比缩放、居中
        let (ww, wh) = (self.config.width as f32, self.config.height as f32);
        let scale = (ww / f.width as f32).min(wh / f.height as f32);
        let (vw, vh) = ((f.width as f32 * scale).round(), (f.height as f32 * scale).round());
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            pass.set_viewport(((ww - vw) / 2.0).floor(), ((wh - vh) / 2.0).floor(), vw, vh, 0.0, 1.0);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.textures.as_ref().unwrap().bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([enc.finish()]);
        self.queue.present(out);
    }
}

#[cfg(test)]
mod tests {
    use super::yuv_matrix;

    fn apply(m: &[[f32; 4]; 3], y: f32, u: f32, v: f32) -> [f32; 3] {
        let p = [y / 255.0, u / 255.0, v / 255.0, 1.0];
        m.map(|r| r.iter().zip(p).map(|(a, b)| a * b).sum())
    }

    #[test]
    fn limited_range_white_and_black() {
        let m = yuv_matrix(1, false);
        for (c, want) in [(apply(&m, 235.0, 128.0, 128.0), 1.0), (apply(&m, 16.0, 128.0, 128.0), 0.0)] {
            for x in c {
                assert!((x - want).abs() < 0.01, "{c:?}");
            }
        }
    }

    #[test]
    fn bt709_red() {
        // BT.709 有限范围的纯红：Y=63, Cb=102, Cr=240
        let c = apply(&yuv_matrix(1, false), 63.0, 102.0, 240.0);
        assert!((c[0] - 1.0).abs() < 0.02 && c[1].abs() < 0.02 && c[2].abs() < 0.02, "{c:?}");
    }
}
