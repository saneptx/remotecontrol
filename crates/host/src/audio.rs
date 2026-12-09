//! 声音采集（被控端）：Windows 上用 WASAPI 按进程环回录下各程序正在播放的声音，打包成 PCM 发给控制端。
//! macOS 上用 ScreenCaptureKit 采集系统声音；Linux 上从 PipeWire / PulseAudio 的默认输出监听源录音；
//! 测试图像源模式发送 440 Hz 测试音。

use rc_protocol::audio::{self, MAX_FRAMES};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 把交错的立体声 i16 按包发出。
struct Sender {
    udp: UdpSocket,
    rate: u32,
    seq: u32,
    pending: Vec<i16>,
}

impl Sender {
    fn push(&mut self, stereo: impl Iterator<Item = i16>) {
        self.pending.extend(stereo);
        while self.pending.len() >= MAX_FRAMES * 2 {
            let chunk: Vec<i16> = self.pending.drain(..MAX_FRAMES * 2).collect();
            let _ = self.udp.send(&audio::encode(self.seq, self.rate, 2, &chunk));
            self.seq = self.seq.wrapping_add(1);
        }
    }
}

/// 在后台线程采集并发送，直到 `alive` 变为 false。
/// `udp` 已 connect 到控制端的声音端口。
pub fn spawn(udp: UdpSocket, alive: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        if let Err(e) = run(udp, &alive) {
            eprintln!("声音不可用: {e:#}");
        }
    });
}

/// Windows：优先用按进程环回采集（Windows 10 2004 起）——采所有程序发出的声音、排除本进程，
/// 不经过扬声器音量，所以扬声器静音时照样能采到；本进程放进虚拟声卡的麦克风声音也不会被采回去。
/// 不支持时退回整个播放设备的环回采集。
#[cfg(windows)]
fn run(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    let udp2 = udp.try_clone()?;
    match process_loopback::run(udp, alive) {
        Ok(()) => Ok(()),
        Err(e) => {
            eprintln!("按进程采集声音不可用，改为采集整个播放设备（扬声器静音时将没有声音）: {e:#}");
            run_endpoint(udp2, alive)
        }
    }
}

#[cfg(windows)]
mod process_loopback {
    use super::Sender;
    use anyhow::{bail, Context, Result};
    use rc_protocol::audio::MAX_FRAMES;
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use windows::core::{implement, Interface, Ref};
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{CoInitializeEx, BLOB, COINIT_MULTITHREADED};
    use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;

    const RATE: u32 = 48_000;

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Done(mpsc::Sender<()>);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
        fn ActivateCompleted(&self, _op: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
            let _ = self.0.send(());
            Ok(())
        }
    }

    pub fn run(udp: UdpSocket, alive: &AtomicBool) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: GetCurrentProcessId(),
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            let mut pv = PROPVARIANT::default();
            {
                let inner = &mut pv.Anonymous.Anonymous;
                inner.vt = VT_BLOB;
                inner.Anonymous.blob = BLOB {
                    cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                    pBlobData: &mut params as *mut _ as *mut u8,
                };
            }
            let (tx, rx) = mpsc::channel();
            let handler: IActivateAudioInterfaceCompletionHandler = Done(tx).into();
            let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&pv), &handler)
                .context("ActivateAudioInterfaceAsync")?;
            rx.recv_timeout(std::time::Duration::from_secs(5)).context("等待激活超时")?;
            let mut hr = windows::core::HRESULT(0);
            let mut unk = None;
            op.GetActivateResult(&mut hr, &mut unk)?;
            hr.ok().context("激活按进程环回")?;
            let client: IAudioClient = unk.context("没有返回 IAudioClient")?.cast()?;
            // 按进程环回不能查询混音格式，必须自己指定：48 kHz 立体声 16 位
            let fmt = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    200_000, // 20 ms
                    0,
                    &fmt,
                    None,
                )
                .context("IAudioClient::Initialize")?;
            let event = CreateEventW(None, false, false, None)?;
            client.SetEventHandle(event)?;
            let cap: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            println!("声音：按进程环回采集 {RATE} Hz，2 声道（不受扬声器静音影响）");
            let mut sender = Sender { udp, rate: RATE, seq: 0, pending: Vec::with_capacity(MAX_FRAMES * 4) };
            let result = (|| -> Result<()> {
                while alive.load(Ordering::Relaxed) {
                    // 没有声音时不会有事件，超时后再看看会话是否结束
                    if WaitForSingleObject(event, 200) != WAIT_OBJECT_0 {
                        continue;
                    }
                    loop {
                        if cap.GetNextPacketSize()? == 0 {
                            break;
                        }
                        let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                        cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                        let n = frames as usize * 2;
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            sender.push(std::iter::repeat_n(0i16, n));
                        } else {
                            sender.push(std::slice::from_raw_parts(data as *const i16, n).iter().copied());
                        }
                        cap.ReleaseBuffer(frames)?;
                    }
                }
                Ok(())
            })();
            let _ = client.Stop();
            let _ = CloseHandle(event);
            if result.is_err() && !alive.load(Ordering::Relaxed) {
                return Ok(());
            }
            if let Err(e) = result {
                bail!("采集中断: {e:#}");
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
fn run_endpoint(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    use anyhow::Context;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    let host = cpal::default_host();
    let device = host.default_output_device().context("没有默认的播放设备")?;
    let cfg = device.default_output_config().context("读取播放设备格式")?;
    let (rate, channels) = (cfg.sample_rate(), cfg.channels() as usize);
    println!("声音：环回采集 {} Hz，{} 声道", rate, channels);
    let mut sender = Sender { udp, rate, seq: 0, pending: Vec::with_capacity(MAX_FRAMES * 4) };
    // 多声道只取前两个；单声道复制成立体声
    let pick = move |frame: &[f32]| -> [i16; 2] {
        let l = audio::f32_to_i16(frame[0]);
        [l, if channels > 1 { audio::f32_to_i16(frame[1]) } else { l }]
    };
    let config = cpal::StreamConfig { channels: channels as u16, sample_rate: rate, buffer_size: cpal::BufferSize::Default };
    let err = |e: cpal::Error| {
        if !e.to_string().contains("underrun") {
            eprintln!("声音采集出错: {e}")
        }
    };
    // 在播放设备上建立输入流，cpal 会自动启用 WASAPI 环回模式
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _: &_| sender.push(data.chunks_exact(channels).flat_map(pick)),
            err,
            None,
        )?,
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _: &_| {
                sender.push(data.chunks_exact(channels).flat_map(|f| [f[0], if channels > 1 { f[1] } else { f[0] }]))
            },
            err,
            None,
        )?,
        other => anyhow::bail!("不支持的采样格式 {other:?}"),
    };
    stream.play()?;
    while alive.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    if crate::test_source() {
        return run_tone(udp, alive);
    }
    use screencapturekit::prelude::*;
    let content = SCShareableContent::get().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let display = content.displays().into_iter().next().ok_or_else(|| anyhow::anyhow!("没有显示器"))?;
    let filter = SCContentFilter::create().with_display(&display).with_excluding_windows(&[]).build().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    // 只要声音：画面设成最小、每秒一帧
    let config = SCStreamConfiguration::new()
        .with_width(2)
        .with_height(2)
        .with_minimum_frame_interval(&CMTime::new(1, 1))
        .with_captures_audio(true)
        .with_sample_rate(48_000)
        .with_channel_count(2)
        .with_excludes_current_process_audio(true);
    let sender = std::sync::Mutex::new(Sender { udp, rate: 48_000, seq: 0, pending: Vec::new() });
    let mut stream = SCStream::new(&filter, &config).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    stream
        .add_output_handler(
            move |sample: CMSampleBuffer, ty: SCStreamOutputType| {
                if ty != SCStreamOutputType::Audio {
                    return;
                }
                let Ok(list) = sample.audio_buffer_list() else { return };
                let as_f32 = |b: &[u8]| -> Vec<f32> { b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect() };
                // 通常是两个非交错缓冲（每声道一个）；也兼容单个交错缓冲
                let (Some(a), b) = (list.get(0), list.get(1)) else { return };
                let left = as_f32(a.data());
                let stereo: Vec<i16> = match b {
                    Some(b) => {
                        let right = as_f32(b.data());
                        left.iter().zip(&right).flat_map(|(l, r)| [audio::f32_to_i16(*l), audio::f32_to_i16(*r)]).collect()
                    }
                    None if a.number_channels >= 2 => left.iter().map(|s| audio::f32_to_i16(*s)).collect(),
                    None => left.iter().flat_map(|s| [audio::f32_to_i16(*s); 2]).collect(),
                };
                sender.lock().unwrap().push(stereo.into_iter());
            },
            SCStreamOutputType::Audio,
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    stream.start_capture().map_err(|e| anyhow::anyhow!("开始采集声音失败: {e:?}"))?;
    println!("声音：系统声音采集 48000 Hz，2 声道");
    while alive.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = stream.stop_capture();
    Ok(())
}

#[cfg(target_os = "linux")]
fn run(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    if crate::test_source() {
        return run_tone(udp, alive);
    }
    pulse::run(udp, alive)
}

/// 通过 libpulse-simple 录默认输出设备的监听源（PipeWire 自带 PulseAudio 兼容层）。运行时动态加载，不需要开发包。
#[cfg(target_os = "linux")]
mod pulse {
    use super::Sender;
    use anyhow::{bail, Context, Result};
    use std::ffi::{c_char, c_int, c_void};
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[repr(C)]
    struct SampleSpec {
        format: u32,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    struct BufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    const SAMPLE_S16LE: u32 = 3;
    const STREAM_RECORD: u32 = 2;
    const RATE: u32 = 48_000;
    /// 每次读 10 ms
    const FRAMES: usize = 480;

    type New = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        u32,
        *const c_char,
        *const c_char,
        *const SampleSpec,
        *const c_void,
        *const BufferAttr,
        *mut c_int,
    ) -> *mut c_void;
    type Read = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut c_int) -> c_int;
    type Free = unsafe extern "C" fn(*mut c_void);

    pub fn run(udp: UdpSocket, alive: &AtomicBool) -> Result<()> {
        unsafe {
            let lib = libloading::Library::new("libpulse-simple.so.0").context("加载 libpulse-simple.so.0 失败")?;
            let new: libloading::Symbol<New> = lib.get(b"pa_simple_new\0")?;
            let read: libloading::Symbol<Read> = lib.get(b"pa_simple_read\0")?;
            let free: libloading::Symbol<Free> = lib.get(b"pa_simple_free\0")?;
            let spec = SampleSpec { format: SAMPLE_S16LE, rate: RATE, channels: 2 };
            // 每 10 ms 交一次数据，延迟低
            let attr = BufferAttr { maxlength: u32::MAX, tlength: u32::MAX, prebuf: u32::MAX, minreq: u32::MAX, fragsize: (FRAMES * 4) as u32 };
            let mut err = 0;
            let s = new(
                std::ptr::null(),
                c"SuperControl".as_ptr(),
                STREAM_RECORD,
                c"@DEFAULT_MONITOR@".as_ptr(),
                c"远程控制声音".as_ptr(),
                &spec,
                std::ptr::null(),
                &attr,
                &mut err,
            );
            if s.is_null() {
                bail!("打开录音失败（PulseAudio 错误 {err}）");
            }
            let mut sender = Sender { udp, rate: RATE, seq: 0, pending: Vec::new() };
            let mut buf = vec![0i16; FRAMES * 2];
            let mut result = Ok(());
            while alive.load(Ordering::Relaxed) {
                if read(s, buf.as_mut_ptr() as *mut c_void, buf.len() * 2, &mut err) < 0 {
                    result = Err(anyhow::anyhow!("录音中断（PulseAudio 错误 {err}）"));
                    break;
                }
                sender.push(buf.iter().copied());
            }
            free(s);
            result
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn run(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    run_tone(udp, alive)
}

#[cfg(not(windows))]
fn run_tone(udp: UdpSocket, alive: &AtomicBool) -> anyhow::Result<()> {
    let rate = 48_000u32;
    let mut sender = Sender { udp, rate, seq: 0, pending: Vec::new() };
    let mut phase = 0f32;
    let start = std::time::Instant::now();
    let mut sent_frames = 0u64;
    while alive.load(Ordering::Relaxed) {
        // 按真实时间节奏生成 440 Hz 测试音
        let due = (start.elapsed().as_secs_f64() * rate as f64) as u64;
        let n = due.saturating_sub(sent_frames) as usize;
        let tone: Vec<i16> = (0..n)
            .flat_map(|_| {
                phase = (phase + 440.0 / rate as f32) % 1.0;
                let s = audio::f32_to_i16((phase * std::f32::consts::TAU).sin() * 0.2);
                [s, s]
            })
            .collect();
        sender.push(tone.into_iter());
        sent_frames += n as u64;
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
