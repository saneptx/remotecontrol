//! 会话期间让本机扬声器静音（控制端要求时）。声音采集不受影响：
//! Windows 用按进程环回采集（不经过扬声器音量），macOS 的 ScreenCaptureKit 也不受系统静音影响。
//! Linux 的监听源跟着扬声器音量走，静音了就录不到，所以改为把声音转到一个虚拟输出设备（见下面的 imp）。
//!
//! 静音前记下原来的状态，会话结束时恢复；只有原本没静音才会去取消静音。
//! 为防止被控端中途崩溃让电脑一直静音，静音时在配置目录留一个标记文件，下次启动时据此恢复。

use std::path::PathBuf;

fn marker() -> PathBuf {
    crate::trust::config_dir().join("muted-by-supercontrol")
}

/// 静音期间持有；析构时恢复。
pub struct MuteGuard(());

impl MuteGuard {
    /// 本机原本没静音时静音并返回守卫；原本就静音或做不到时返回 None。
    pub fn engage() -> Option<Self> {
        match imp::muted() {
            Some(false) => {}
            Some(true) => return None,
            None => {
                eprintln!("无法读取扬声器静音状态，不自动静音");
                return None;
            }
        }
        let _ = std::fs::write(marker(), b"1");
        if !imp::set_muted(true) {
            let _ = std::fs::remove_file(marker());
            eprintln!("无法让扬声器静音");
            return None;
        }
        println!("已让本机扬声器静音（会话结束后恢复）");
        Some(Self(()))
    }
}

impl Drop for MuteGuard {
    fn drop(&mut self) {
        imp::set_muted(false);
        let _ = std::fs::remove_file(marker());
        println!("已恢复本机扬声器");
    }
}

/// 启动时调用：上次是本程序静音的、却没来得及恢复（崩溃、断电），现在恢复。
pub fn recover() {
    if marker().exists() {
        imp::set_muted(false);
        let _ = std::fs::remove_file(marker());
        println!("恢复了上次会话留下的扬声器静音");
    }
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};

    fn endpoint() -> Option<IAudioEndpointVolume> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let dev = e.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            dev.Activate(CLSCTX_ALL, None).ok()
        }
    }

    pub fn muted() -> Option<bool> {
        unsafe { endpoint()?.GetMute().ok().map(|b| b.as_bool()) }
    }

    pub fn set_muted(on: bool) -> bool {
        unsafe { endpoint().is_some_and(|v| v.SetMute(on, std::ptr::null()).is_ok()) }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::Command;

    fn osascript(script: &str) -> Option<String> {
        let out = Command::new("/usr/bin/osascript").args(["-e", script]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn muted() -> Option<bool> {
        // 没有静音开关的输出设备（例如部分 HDMI 显示器）返回 missing value
        match osascript("output muted of (get volume settings)")?.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    pub fn set_muted(on: bool) -> bool {
        osascript(&format!("set volume output muted {on}")).is_some()
    }
}

/// Linux（PipeWire / PulseAudio）：建一个名为 SuperControl 的虚拟输出设备，设为默认输出并把正在播放的声音移过去。
/// 本机扬声器不再出声，而虚拟设备的监听源是满音量的，声音采集录的就是它。恢复时把默认输出和各路声音移回原设备。
#[cfg(target_os = "linux")]
mod imp {
    use std::process::Command;

    const SINK: &str = "supercontrol";

    fn pactl(args: &[&str]) -> Option<String> {
        let out = Command::new("pactl").args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// 记下原来的默认输出设备，恢复时用。
    fn state() -> std::path::PathBuf {
        crate::trust::config_dir().join("audio-redirect")
    }

    fn sink_inputs() -> Vec<String> {
        pactl(&["list", "short", "sink-inputs"])
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(String::from))
            .collect()
    }

    pub fn muted() -> Option<bool> {
        let default = pactl(&["get-default-sink"])?;
        if default == SINK {
            return Some(true);
        }
        match pactl(&["get-sink-mute", "@DEFAULT_SINK@"])?.as_str() {
            "Mute: yes" => Some(true),
            "Mute: no" => Some(false),
            _ => None,
        }
    }

    pub fn set_muted(on: bool) -> bool {
        if on {
            let Some(prev) = pactl(&["get-default-sink"]).filter(|s| !s.is_empty() && s != SINK) else { return false };
            if std::fs::write(state(), &prev).is_err() {
                return false;
            }
            if pactl(&["load-module", "module-null-sink", &format!("sink_name={SINK}"), "sink_properties=device.description=SuperControl"]).is_none()
                || pactl(&["set-default-sink", SINK]).is_none()
            {
                restore();
                return false;
            }
            for id in sink_inputs() {
                let _ = pactl(&["move-sink-input", &id, SINK]);
            }
            true
        } else {
            restore();
            true
        }
    }

    fn restore() {
        let prev = std::fs::read_to_string(state()).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(prev) = &prev {
            let _ = pactl(&["set-default-sink", prev]);
            for id in sink_inputs() {
                let _ = pactl(&["move-sink-input", &id, prev]);
            }
        }
        // 卸载虚拟设备（可能被加载过不止一次）
        for line in pactl(&["list", "short", "modules"]).unwrap_or_default().lines() {
            if line.contains("module-null-sink") && line.contains(&format!("sink_name={SINK}")) {
                if let Some(id) = line.split_whitespace().next() {
                    let _ = pactl(&["unload-module", id]);
                }
            }
        }
        let _ = std::fs::remove_file(state());
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod imp {
    pub fn muted() -> Option<bool> {
        None
    }
    pub fn set_muted(_on: bool) -> bool {
        false
    }
}
