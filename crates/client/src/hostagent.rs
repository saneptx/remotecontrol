//! Mac / Linux：界面打开期间在后台运行同目录下的 rc-host（子进程），界面关闭后它随之退出。
//! 首次运行时 macOS 会请求“录屏与系统录音”和“辅助功能”权限（记在 SuperControl 应用上）；Linux（X11）不需要授权。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

/// 旧版本用 LaunchAgent 让被控端登录后常驻，现在改为随界面运行。
const LEGACY_LABEL: &str = "com.remotecontrol.host";

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn log_path() -> PathBuf {
    if cfg!(target_os = "linux") {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".local/state"))
            .join("RemoteControl/host.log")
    } else {
        home().join("Library/Logs/RemoteControl/host.log")
    }
}

/// 应用包里的被控端程序（与本程序同目录）。
fn host_binary() -> Option<PathBuf> {
    let p = std::env::current_exe().ok()?.parent()?.join("rc-host");
    p.exists().then_some(p)
}

/// 移除旧版本安装的常驻 LaunchAgent（否则它会占着端口）。
pub fn remove_legacy_agent() {
    if !cfg!(target_os = "macos") {
        return;
    }
    let plist = home().join("Library/LaunchAgents").join(format!("{LEGACY_LABEL}.plist"));
    if plist.exists() {
        let uid = Command::new("id").arg("-u").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        let _ = Command::new("launchctl").args(["bootout", &format!("gui/{uid}/{LEGACY_LABEL}")]).output();
        let _ = std::fs::remove_file(&plist);
    }
}

/// 启动被控端子进程，输出写入日志文件。
pub fn spawn() -> Result<Child> {
    let Some(bin) = host_binary() else {
        bail!("找不到被控端程序 rc-host（应与 SuperControl 放在同一目录）");
    };
    let log = log_path();
    std::fs::create_dir_all(log.parent().unwrap())?;
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(&log, log.with_extension("old.log"));
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&log)?;
    // 默认按系统设置睡眠，只在有连接时保持唤醒
    Command::new(bin)
        .args(["--exit-with-parent"])
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file)
        .spawn()
        .context("启动被控端失败")
}

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

/// 系统权限：(录屏与系统录音, 辅助功能)。
///
/// 被控端是本程序启动的子进程，macOS 把它的权限算在本应用（SuperControl）上，所以在界面进程里查询的结果
/// 与被控端一致。辅助功能的授权立即生效；录屏的查询结果在进程启动后可能不再更新。
#[cfg(target_os = "macos")]
pub fn permissions() -> (bool, bool) {
    unsafe { (CGPreflightScreenCaptureAccess(), AXIsProcessTrusted()) }
}

/// Linux（X11）：截屏和键鼠注入不需要授权。
#[cfg(not(target_os = "macos"))]
pub fn permissions() -> (bool, bool) {
    (true, true)
}
