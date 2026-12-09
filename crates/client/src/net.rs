//! 连接、握手，以及视频接收 / 心跳线程。

use crate::config;
use crate::display::VideoSink;
use anyhow::{bail, Context, Result};
use rc_protocol::{self as proto, video, ClientMsg, HostMsg};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// 已完成握手的连接。
pub struct Connection {
    pub tcp: TcpStream,
    pub udp: UdpSocket,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// 被控端选定的视频格式
    pub codec: proto::Codec,
    /// 把麦克风声音发到被控端的这个 UDP 端口；0 表示对方没有虚拟声卡或没请求
    pub mic_port: u16,
    pub host_name: String,
    pub addr: SocketAddr,
    /// 打开数据通道（剪贴板、文件）用的凭据
    pub data_token: [u8; 16],
    /// 接收声音的 UDP 端口（不要声音时为 None）
    pub audio: Option<UdpSocket>,
}

/// 握手过程中需要告知用户的事件。
pub enum HandshakeEvent<'a> {
    /// 需要在被控端确认配对；两边显示同一个配对码。
    PairCode { host_name: &'a str, code: &'a str },
}

pub fn parse_addr(host: &str) -> Result<SocketAddr> {
    let addr = if host.contains(':') { host.to_string() } else { format!("{host}:{}", proto::DEFAULT_PORT) };
    addr.to_socket_addrs()?.next().context("无法解析被控端地址")
}

/// 只做配对（已配对则直接返回）：拿到配对密钥并确认对方接受后立即断开，不打开远程画面。
/// 问本机被控端：现在是谁在控制本机？（只连本机回环地址）
pub fn local_status() -> Result<Option<String>> {
    local_request(ClientMsg::LocalStatus)
}

/// 让本机被控端断开当前的控制端。
pub fn local_disconnect() -> Result<()> {
    local_request(ClientMsg::LocalDisconnect).map(|_| ())
}

fn local_request(msg: ClientMsg) -> Result<Option<String>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], proto::DEFAULT_PORT));
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
    proto::write_msg(&mut tcp, &msg)?;
    match proto::read_msg(&mut tcp)? {
        HostMsg::LocalStatus { controller } => Ok(controller),
        other => bail!("意外的回复: {other:?}"),
    }
}

pub fn pair(addr: SocketAddr, on_event: impl FnMut(HandshakeEvent)) -> Result<()> {
    handshake(addr, on_event, true, None).map(|_| ())
}

/// 连接并完成握手。未配对时会发起配对：`on_event` 收到配对码，用户需要在被控端点“允许”。
/// 连接选项。
pub struct Options {
    pub audio: bool,
    /// 本机能解码的视频格式，按优先顺序
    pub codecs: Vec<proto::Codec>,
    pub mute_host: bool,
    pub mic: bool,
}

pub fn connect(addr: SocketAddr, opts: Options, on_event: impl FnMut(HandshakeEvent)) -> Result<Connection> {
    handshake(addr, on_event, false, Some(opts))?.context("握手未完成")
}

fn handshake(
    addr: SocketAddr,
    mut on_event: impl FnMut(HandshakeEvent),
    pair_only: bool,
    opts: Option<Options>,
) -> Result<Option<Connection>> {
    let opts = opts.unwrap_or(Options { audio: false, codecs: Vec::new(), mute_host: false, mic: false });
    let want_audio = opts.audio;
    let device_id = config::device_id()?;
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).with_context(|| format!("连接 {addr} 失败"))?;
    tcp.set_nodelay(true)?;
    // 被控端初始化编码器可能要一两秒
    tcp.set_read_timeout(Some(Duration::from_secs(15)))?;

    let udp = UdpSocket::bind("0.0.0.0:0")?;
    let rcvbuf = enlarge_recv_buffer(&udp);
    if rcvbuf < 2 << 20 {
        eprintln!("警告：UDP 接收缓冲区只有 {} KB，关键帧可能丢包", rcvbuf / 1024);
    }
    udp.set_read_timeout(Some(Duration::from_millis(100)))?;

    let client_nonce = proto::random_nonce();
    let hello = ClientMsg::Hello { version: proto::PROTOCOL_VERSION, device_id, device_name: config::device_name(), client_nonce };
    proto::write_msg(&mut tcp, &hello)?;

    let mut paired_now = false;
    let mut first = proto::read_msg::<HostMsg>(&mut tcp)?;
    // 对方记得本机、本机却没有对方的配对信息：请求重新配对
    if let HostMsg::Challenge { host_id, .. } = &first {
        if config::key_for(host_id).is_none() {
            proto::write_msg(&mut tcp, &ClientMsg::RequestPairing)?;
            tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
            first = proto::read_msg(&mut tcp)?;
        }
    }
    let (host_id, host_name, key, host_nonce) = match first {
        HostMsg::Challenge { host_id, host_name, nonce } => {
            let key = config::key_for(&host_id).context("缺少配对信息")?;
            if pair_only {
                return Ok(None);
            }
            (host_id, host_name, key, nonce)
        }
        HostMsg::PairRequired { host_id, host_name, public_key } => {
            let eph = proto::pair::Ephemeral::generate();
            proto::write_msg(&mut tcp, &ClientMsg::PairKey { public_key: eph.public })?;
            let key = eph.derive(&public_key, &host_id, &device_id).context("配对失败：被控端公钥无效")?;
            on_event(HandshakeEvent::PairCode { host_name: &host_name, code: &proto::pair::pair_code(&key) });
            // 等对方在被控端点“允许”（被控端 60 秒超时）
            tcp.set_read_timeout(Some(Duration::from_secs(75)))?;
            let nonce = match proto::read_msg(&mut tcp)? {
                HostMsg::Challenge { nonce, .. } => nonce,
                HostMsg::Reject { reason } => bail!("{reason}"),
                other => bail!("配对失败: {other:?}"),
            };
            tcp.set_read_timeout(Some(Duration::from_secs(15)))?;
            paired_now = true;
            if pair_only {
                // 对方已确认：配对码经用户核对，密钥可信，直接保存
                config::remember(&host_id, &host_name, &key, &addr.to_string())?;
                return Ok(None);
            }
            (host_id, host_name, key, nonce)
        }
        HostMsg::Reject { reason } => bail!("被控端拒绝连接: {reason}"),
        other => bail!("握手失败: {other:?}"),
    };

    let mac = proto::pair::client_mac(&key, &host_nonce, &client_nonce);
    let audio = if want_audio { UdpSocket::bind("0.0.0.0:0").ok() } else { None };
    let audio_port = audio.as_ref().and_then(|a| a.local_addr().ok()).map(|a| a.port()).unwrap_or(0);
    proto::write_msg(&mut tcp, &ClientMsg::Auth {
        mac,
        udp_port: udp.local_addr()?.port(),
        audio_port,
        codecs: opts.codecs,
        mute_host: opts.mute_host,
        mic: opts.mic,
    })?;
    match proto::read_msg(&mut tcp)? {
        HostMsg::Welcome { width, height, fps, host_proof, data_token, video_port, audio_port, codec, mic_port } => {
            if !proto::pair::ct_eq(&host_proof, &proto::pair::host_proof(&key, &host_nonce, &client_nonce)) {
                bail!("被控端身份验证失败：对方不是配对时的那台机器（可能被冒充），已中止连接");
            }
            // 握手全部成功后才保存配对信息，并更新名称与地址
            config::remember(&host_id, &host_name, &key, &addr.to_string())?;
            if paired_now {
                eprintln!("已与「{host_name}」配对，以后可直接连接");
            }
            tcp.set_read_timeout(None)?;
            spawn_punch(&udp, SocketAddr::new(addr.ip(), video_port));
            if let Some(a) = &audio {
                if audio_port != 0 {
                    spawn_punch(a, SocketAddr::new(addr.ip(), audio_port));
                }
            }
            Ok(Some(Connection { tcp, udp, width, height, fps, codec, mic_port, host_name, addr, data_token, audio }))
        }
        HostMsg::Reject { reason } => bail!("被控端拒绝连接: {reason}"),
        other => bail!("握手失败: {other:?}"),
    }
}

/// UDP 打洞：每 3 秒从接收端口向被控端的发送端口发一个小包，让本机防火墙把对方的数据当作回复放行。
/// 接收端口关闭（连接结束）后发送失败，线程随之退出。
fn spawn_punch(sock: &UdpSocket, to: SocketAddr) {
    let Ok(s) = sock.try_clone() else { return };
    std::thread::spawn(move || {
        for _ in 0..100_000 {
            if s.send_to(b"rc-punch", to).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

/// 局域网里发现的一台被控端。
#[derive(Clone, Debug)]
pub struct Discovered {
    pub host_id: proto::DeviceId,
    pub name: String,
    pub os: String,
    pub addr: SocketAddr,
    pub paired: bool,
    pub version: u32,
    pub macs: Vec<[u8; 6]>,
}

/// 本机各网卡的子网广播地址，加上 255.255.255.255。
fn broadcast_targets() -> Vec<std::net::Ipv4Addr> {
    let mut targets: Vec<std::net::Ipv4Addr> = vec![std::net::Ipv4Addr::BROADCAST];
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if let Some(b) = v4.broadcast {
                if !v4.ip.is_loopback() && !targets.contains(&b) {
                    targets.push(b);
                }
            }
        }
    }
    targets
}

/// 发网络唤醒包（Wake-on-LAN）：向各子网广播，并直接发给对方上次的地址；端口 9 和 7 都发。
/// 睡眠中的网卡只认包里的硬件地址，不看端口和目标 IP。
pub fn wake(macs: &[[u8; 6]], last_ip: Option<std::net::IpAddr>) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_broadcast(true)?;
    let mut targets: Vec<std::net::IpAddr> = broadcast_targets().into_iter().map(Into::into).collect();
    targets.extend(last_ip);
    let mut sent = 0;
    for mac in macs {
        let pkt = proto::discovery::magic_packet(mac);
        for t in &targets {
            for port in [9, 7] {
                if sock.send_to(&pkt, (*t, port)).is_ok() {
                    sent += 1;
                }
            }
        }
    }
    anyhow::ensure!(sent > 0, "唤醒包发送失败");
    Ok(())
}

/// 从本机的 ARP 表里查对方的网卡地址。用于对方没有报出自己网卡地址的情况
/// （macOS 不让普通程序读真实网卡地址）。刚和对方收发过包，表里一定有它。
#[cfg(windows)]
pub fn neighbor_mac(ip: std::net::IpAddr) -> Option<[u8; 6]> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIpNetTable2, MIB_IPNET_TABLE2};
    use windows::Win32::Networking::WinSock::AF_INET;
    let std::net::IpAddr::V4(ip) = ip else { return None };
    unsafe {
        let mut table: *mut MIB_IPNET_TABLE2 = std::ptr::null_mut();
        if GetIpNetTable2(AF_INET, &mut table).is_err() || table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let found = rows.iter().find_map(|r| {
            let addr = std::net::Ipv4Addr::from(u32::from_be(r.Address.Ipv4.sin_addr.S_un.S_addr));
            // 状态 4 = 过期（仍然有效），5 = 可达
            (addr == ip && r.PhysicalAddressLength == 6 && r.State.0 >= 4).then(|| {
                let mut mac = [0u8; 6];
                mac.copy_from_slice(&r.PhysicalAddress[..6]);
                mac
            })
        });
        FreeMibTable(table as *const _);
        found.filter(|m| *m != [0; 6] && m[0] & 1 == 0)
    }
}

#[cfg(not(windows))]
pub fn neighbor_mac(_ip: std::net::IpAddr) -> Option<[u8; 6]> {
    None
}

/// 向本机各网卡的子网广播探测包，收集 `wait` 时间内的回复。
pub fn discover(wait: Duration) -> Result<Vec<Discovered>> {
    let probe = proto::discovery::encode(&proto::discovery::Probe::new(config::device_id()?));
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_broadcast(true)?;
    for t in &broadcast_targets() {
        let _ = sock.send_to(&probe, (*t, proto::DISCOVERY_PORT));
    }

    let deadline = Instant::now() + wait;
    let mut found: Vec<Discovered> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        sock.set_read_timeout(Some(left))?;
        let Ok((n, from)) = sock.recv_from(&mut buf) else { break };
        let Some(a) = proto::discovery::decode_announce(&buf[..n]) else { continue };
        if found.iter().any(|d| d.host_id == a.host_id) {
            continue;
        }
        found.push(Discovered {
            host_id: a.host_id,
            name: a.name,
            os: a.os,
            addr: SocketAddr::new(from.ip(), a.port),
            paired: a.paired && config::key_for(&a.host_id).is_some(),
            version: a.version,
            macs: a.macs,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// 视频帧是突发到达的（关键帧一次上千个包），接收缓冲区要足够大。
/// macOS 上限由 kern.ipc.maxsockbuf 决定（默认 8MB，实际可用略少），请求过大会直接失败，
/// 所以从大到小逐级尝试。返回最终生效的大小。
fn enlarge_recv_buffer(udp: &UdpSocket) -> usize {
    let sock = socket2::SockRef::from(udp);
    for mb in [16usize, 8, 7, 6, 4, 2] {
        if sock.set_recv_buffer_size(mb << 20).is_ok() {
            break;
        }
    }
    sock.recv_buffer_size().unwrap_or(0)
}

/// 控制通道的写端，多线程共享。
#[derive(Clone)]
pub struct Control(Arc<Mutex<TcpStream>>);

impl Control {
    pub fn new(tcp: TcpStream) -> Self {
        Self(Arc::new(Mutex::new(tcp)))
    }

    pub fn send(&self, msg: &ClientMsg) -> bool {
        proto::write_msg(&mut *self.0.lock().unwrap(), msg).is_ok()
    }
}

/// 各线程共享的运行状态。
#[derive(Default)]
pub struct Shared {
    pub alive: AtomicBool,
    /// 被控端时钟 - 本地时钟（微秒），由心跳估算。
    clock_offset_us: AtomicI64,
    rtt_us: AtomicU64,
    /// 被控端发来的状态提示。
    pub notice: Mutex<Option<String>>,
    /// 被控端有多块显示器时，当前显示的是哪一块（显示在窗口标题里）。
    pub display_label: Mutex<Option<String>>,
    /// 声音相关的提示（例如麦克风传不过去的原因），显示在窗口标题里。
    pub audio_note: Mutex<Option<String>>,
    /// 对方电脑上的用户主动断开了这次控制
    pub kicked: AtomicBool,
}

/// 读控制通道：处理 Pong 估算时钟差；连接断开时调用 `on_closed`。
pub fn spawn_control_reader(
    mut tcp: TcpStream,
    shared: Arc<Shared>,
    on_cursor: impl Fn(proto::CursorShape) + Send + 'static,
    on_displays: impl Fn(Vec<proto::DisplayInfo>, u32) + Send + 'static,
    on_mic_port: impl Fn(u16) + Send + 'static,
    on_closed: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut best_rtt = u64::MAX;
        while let Ok(msg) = proto::read_msg::<HostMsg>(&mut tcp) {
            if let HostMsg::Cursor { shape } = msg {
                on_cursor(shape);
            } else if let HostMsg::Displays { list, current } = msg {
                on_displays(list, current);
            } else if let HostMsg::MicPort { port } = msg {
                on_mic_port(port);
            } else if let HostMsg::Kicked = msg {
                shared.kicked.store(true, Ordering::Relaxed);
            } else if let HostMsg::Notice { text } = msg {
                match &text {
                    Some(t) => eprintln!("被控端: {t}"),
                    None => eprintln!("被控端: 画面已恢复"),
                }
                *shared.notice.lock().unwrap() = text;
            } else if let HostMsg::Pong { t_us, host_us } = msg {
                let rtt = now_us().saturating_sub(t_us);
                shared.rtt_us.store(rtt, Ordering::Relaxed);
                // 往返最短的那次样本最接近“对称延迟”假设，用它估算时钟差；
                // 让最优值缓慢老化，以跟上两端时钟的漂移。
                best_rtt = best_rtt.saturating_add(best_rtt / 50 + 1);
                if rtt <= best_rtt {
                    best_rtt = rtt;
                    let offset = host_us as i64 - (t_us + rtt / 2) as i64;
                    shared.clock_offset_us.store(offset, Ordering::Relaxed);
                }
            }
        }
        shared.alive.store(false, Ordering::Relaxed);
        on_closed();
    });
}

pub fn spawn_pinger(control: Control, shared: Arc<Shared>) {
    std::thread::spawn(move || {
        while shared.alive.load(Ordering::Relaxed) && control.send(&ClientMsg::Ping { t_us: now_us() }) {
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

pub struct Stats {
    pub fps: u32,
    pub mbps: f64,
    /// 画面更新 → 提交解码 的平均耗时（毫秒）。
    pub latency_ms: f64,
    pub latency_max_ms: f64,
    /// 其中被控端（采集等待 + 编码）的平均耗时。
    pub host_ms: f64,
    pub rtt_ms: f64,
    pub lost: u32,
    /// 靠 FEC 还原的帧数。
    pub recovered: u32,
    /// AWDL（AirDrop 等使用的无线通道）处于开启状态。
    pub awdl_active: bool,
}


/// 把当前线程标记为“用户交互”级 QoS，避免被系统降频或推迟调度。
#[cfg(windows)]
fn set_latency_critical_qos() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(target_os = "linux")]
fn set_latency_critical_qos() {}

#[cfg(target_os = "macos")]
fn set_latency_critical_qos() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    extern "C" {
        fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// 视频接收线程：UDP → 重组 → 解码显示。每秒回调一次统计信息。
pub fn spawn_video_receiver(
    udp: UdpSocket,
    mut sink: VideoSink,
    control: Control,
    shared: Arc<Shared>,
    mut on_stats: impl FnMut(Stats) + Send + 'static,
) {
    std::thread::spawn(move || {
        set_latency_critical_qos();
        let mut reasm = video::Reassembler::new();
        let mut buf = [0u8; 2048];
        let mut last_key_request = Instant::now() - Duration::from_secs(1);
        let mut request_key = |force: bool| {
            // 节流：关键帧很大，重复请求只会加重拥塞。
            if force || last_key_request.elapsed() > Duration::from_millis(200) {
                last_key_request = Instant::now();
                control.send(&ClientMsg::RequestKeyframe);
            }
        };

        let (mut frames, mut bytes, mut lost, mut recovered) = (0u32, 0usize, 0u32, 0u32);
        let (mut latency_sum, mut latency_max, mut host_sum) = (0i64, 0i64, 0i64);
        let mut window_start = Instant::now();
        let awdl_check = || {
            #[cfg(target_os = "macos")]
            return crate::awdl::active();
            #[cfg(not(target_os = "macos"))]
            return false;
        };
        let mut awdl = awdl_check();
        let mut awdl_warned = false;
        let mut stats_ticks = 0u32;

        while shared.alive.load(Ordering::Relaxed) {
            match udp.recv(&mut buf) {
                Ok(n) => {
                    bytes += n;
                    match reasm.push(&buf[..n]) {
                        video::Output::Frame(frame) => {
                            if sink.push(&frame.data) {
                                frames += 1;
                                recovered += frame.recovered as u32;
                                let host_now = now_us() as i64 + shared.clock_offset_us.load(Ordering::Relaxed);
                                let latency = (host_now - frame.capture_us as i64).max(0);
                                latency_sum += latency;
                                latency_max = latency_max.max(latency);
                                host_sum += frame.host_us as i64;
                            } else {
                                request_key(false);
                            }
                        }
                        video::Output::Lost => {
                            lost += 1;
                            request_key(false);
                        }
                        video::Output::Pending => {}
                    }
                }
                // 读超时：若有凑不齐的帧，说明尾包丢了且后面没有新帧（画面静止），主动要关键帧。
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if reasm.on_timeout() {
                        lost += 1;
                        request_key(true);
                    }
                }
                Err(_) => {}
            }

            let elapsed = window_start.elapsed();
            if elapsed >= Duration::from_secs(1) {
                stats_ticks += 1;
                if stats_ticks % 3 == 0 {
                    awdl = awdl_check();
                }
                if awdl && !awdl_warned {
                    awdl_warned = true;
                    eprintln!("提示：AWDL 处于开启状态，Wi-Fi 下会造成周期性延迟尖峰。可运行 packaging/macos/awdl-guard.sh 安装自动处理。");
                }
                let avg = |sum: i64| if frames > 0 { sum as f64 / frames as f64 / 1000.0 } else { 0.0 };
                on_stats(Stats {
                    fps: (frames as f64 / elapsed.as_secs_f64()).round() as u32,
                    mbps: bytes as f64 * 8.0 / 1e6 / elapsed.as_secs_f64(),
                    latency_ms: avg(latency_sum),
                    latency_max_ms: latency_max as f64 / 1000.0,
                    host_ms: avg(host_sum),
                    rtt_ms: shared.rtt_us.load(Ordering::Relaxed) as f64 / 1000.0,
                    lost,
                    recovered,
                    awdl_active: awdl,
                });
                (frames, bytes, lost, recovered) = (0, 0, 0, 0);
                (latency_sum, latency_max, host_sum) = (0, 0, 0);
                window_start = Instant::now();
            }
        }
    });
}
