//! X11 输入注入（XTest）。键盘按物理键注入：PC Set-1 扫描码 → Linux evdev 键码 → X 键码（evdev + 8），
//! 由 X 服务器按当前键盘布局解释。

use crate::source::{Area, InputSink};
use rc_protocol::InputEvent;
use std::collections::HashSet;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// PC Set-1 扫描码 → Linux evdev 键码。不带 E0 前缀的 0x01..=0x58 两者相同。
pub fn to_evdev(scancode: u16, extended: bool) -> Option<u8> {
    let code = match (extended, scancode) {
        (false, 0x01..=0x58) => scancode,
        (false, 0x59) => 117, // 小键盘 =
        (false, 0x64) => 183, // F13
        (false, 0x65) => 184, // F14
        (false, 0x66) => 185, // F15
        (false, 0x70) => 93,  // 日文 片假名/平假名
        (false, 0x73) => 89,  // 日文 \ ろ
        (false, 0x79) => 92,  // 变换
        (false, 0x7b) => 94,  // 无变换
        (false, 0x7d) => 124, // 日文 ¥
        (true, 0x1c) => 96,   // 小键盘回车
        (true, 0x1d) => 97,   // 右 Ctrl
        (true, 0x35) => 98,   // 小键盘 /
        (true, 0x37) => 99,   // PrintScreen
        (true, 0x38) => 100,  // 右 Alt
        (true, 0x47) => 102,  // Home
        (true, 0x48) => 103,  // ↑
        (true, 0x49) => 104,  // PageUp
        (true, 0x4b) => 105,  // ←
        (true, 0x4d) => 106,  // →
        (true, 0x4f) => 107,  // End
        (true, 0x50) => 108,  // ↓
        (true, 0x51) => 109,  // PageDown
        (true, 0x52) => 110,  // Insert
        (true, 0x53) => 111,  // Delete
        (true, 0x5b) => 125,  // 左 Win / Super
        (true, 0x5c) => 126,  // 右 Win / Super
        (true, 0x5d) => 127,  // 菜单键
        (true, 0x20) => 113,  // 静音
        (true, 0x2e) => 114,  // 音量 -
        (true, 0x30) => 115,  // 音量 +
        (true, 0x22) => 164,  // 播放 / 暂停
        (true, 0x10) => 165,  // 上一曲
        (true, 0x19) => 163,  // 下一曲
        _ => return None,
    };
    Some(code as u8)
}

pub struct Injector {
    conn: RustConnection,
    root: u32,
    area: Area,
    keys_down: HashSet<u8>,
    buttons_down: HashSet<u8>,
    wheel_acc: (i32, i32),
}

impl Injector {
    pub fn new(area: Area) -> anyhow::Result<Self> {
        let (conn, screen) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen].root;
        conn.xtest_get_version(2, 2)?.reply()?;
        Ok(Self { conn, root, area, keys_down: HashSet::new(), buttons_down: HashSet::new(), wheel_acc: (0, 0) })
    }

    fn fake(&self, ty: u8, detail: u8, x: i16, y: i16) {
        let _ = self.conn.xtest_fake_input(ty, detail, 0, self.root, x, y, 0);
    }

    fn button(&mut self, b: u8, down: bool) {
        if down {
            self.buttons_down.insert(b);
        } else {
            self.buttons_down.remove(&b);
        }
        self.fake(if down { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT }, b, 0, 0);
    }

    fn key(&mut self, keycode: u8, down: bool) {
        if down {
            self.keys_down.insert(keycode);
        } else {
            self.keys_down.remove(&keycode);
        }
        self.fake(if down { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT }, keycode, 0, 0);
    }

    /// 与控制端的锁定键状态对齐：不一致就按一次 Caps Lock / Num Lock。
    /// 当前状态取自指针查询返回的修饰键掩码（Lock = Caps Lock，Mod2 通常是 Num Lock）。
    fn sync_locks(&mut self, caps: Option<bool>, num: Option<bool>) {
        use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask};
        let Ok(Ok(reply)) = self.conn.query_pointer(self.root).map(|c| c.reply()) else { return };
        let mask = reply.mask;
        // evdev 键码 + 8：Caps Lock 58，Num Lock 69
        for (want, bit, code) in [(caps, KeyButMask::LOCK, 58 + 8), (num, KeyButMask::MOD2, 69 + 8)] {
            if want.is_some_and(|w| w != mask.contains(bit)) {
                self.key(code, true);
                self.key(code, false);
            }
        }
    }

    /// 滚轮：X11 用按钮 4/5（上/下）、6/7（左/右）表示，每 120 单位点一次。
    fn wheel(&mut self, acc: i32, positive: u8, negative: u8) -> i32 {
        let mut acc = acc;
        while acc.abs() >= 120 {
            let b = if acc > 0 { positive } else { negative };
            self.fake(BUTTON_PRESS_EVENT, b, 0, 0);
            self.fake(BUTTON_RELEASE_EVENT, b, 0, 0);
            acc -= 120 * acc.signum();
        }
        acc
    }
}

impl InputSink for Injector {
    fn inject(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::MouseMoveAbs { x, y } => {
                let (bx, by, bw, bh) = *self.area.lock().unwrap();
                let px = bx + x as f64 / 65535.0 * (bw - 1.0);
                let py = by + y as f64 / 65535.0 * (bh - 1.0);
                self.fake(MOTION_NOTIFY_EVENT, 0, px.round() as i16, py.round() as i16);
            }
            InputEvent::MouseButton { button, down } => {
                let b = match button {
                    0 => 1,
                    1 => 3,
                    2 => 2,
                    3 => 8,
                    4 => 9,
                    _ => return,
                };
                self.button(b, down);
            }
            InputEvent::Wheel { dx, dy } => {
                let acc_y = self.wheel(self.wheel_acc.1 + dy as i32, 4, 5);
                let acc_x = self.wheel(self.wheel_acc.0 + dx as i32, 7, 6);
                self.wheel_acc = (acc_x, acc_y);
            }
            InputEvent::Key { scancode, extended, down } => {
                if let Some(code) = to_evdev(scancode, extended) {
                    self.key(code + 8, down);
                }
            }
            InputEvent::LockState { caps, num } => self.sync_locks(caps, num),
        }
        let _ = self.conn.flush();
    }
}

impl Drop for Injector {
    /// 连接断开时松开所有仍按下的键和鼠标键，避免卡键。
    fn drop(&mut self) {
        for k in std::mem::take(&mut self.keys_down) {
            self.fake(KEY_RELEASE_EVENT, k, 0, 0);
        }
        for b in std::mem::take(&mut self.buttons_down) {
            self.fake(BUTTON_RELEASE_EVENT, b, 0, 0);
        }
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::to_evdev;

    #[test]
    fn scancodes() {
        assert_eq!(to_evdev(0x1e, false), Some(30)); // A
        assert_eq!(to_evdev(0x2e, false), Some(46)); // C
        assert_eq!(to_evdev(0x1d, false), Some(29)); // 左 Ctrl
        assert_eq!(to_evdev(0x1d, true), Some(97)); // 右 Ctrl
        assert_eq!(to_evdev(0x5b, true), Some(125)); // Super
        assert_eq!(to_evdev(0x4b, true), Some(105)); // ←
        assert_eq!(to_evdev(0x4b, false), Some(75)); // 小键盘 4
        assert_eq!(to_evdev(0x58, false), Some(88)); // F12
        assert_eq!(to_evdev(0x7f, true), None);
    }
}
