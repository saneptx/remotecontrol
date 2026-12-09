//! Linux 共用代码（被控端与控制端）。

#[cfg(target_os = "linux")]
pub mod clipboard;

/// 本机锁定键状态 (Caps Lock, Num Lock)：X11 指针查询返回的修饰键掩码里 Lock / Mod2 位。连不上 X 时为 None。
#[cfg(target_os = "linux")]
pub fn lock_state() -> Option<(bool, bool)> {
    use std::sync::Mutex;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, KeyButMask};
    use x11rb::rust_connection::RustConnection;
    static CONN: Mutex<Option<(RustConnection, u32)>> = Mutex::new(None);
    let mut guard = CONN.lock().ok()?;
    if guard.is_none() {
        let (conn, screen) = RustConnection::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        *guard = Some((conn, root));
    }
    let (conn, root) = guard.as_ref()?;
    let mask = conn.query_pointer(*root).ok()?.reply().ok()?.mask;
    Some((mask.contains(KeyButMask::LOCK), mask.contains(KeyButMask::MOD2)))
}

/// 文件路径 ↔ `file://` URI（`text/uri-list`）。不依赖 X11，在 macOS 上也能跑测试。
#[cfg(unix)]
pub mod uri {
    use std::path::{Path, PathBuf};

    pub fn from_path(p: &Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        let mut s = String::from("file://");
        for &b in p.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                s.push(b as char);
            } else {
                s.push_str(&format!("%{b:02X}"));
            }
        }
        s
    }

    /// 解析 uri-list（或 GNOME 的 “copy\nfile://…” 格式），只取本地文件。
    pub fn parse_list(text: &str) -> Vec<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        text.lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("file://"))
            // file://host/path：去掉主机名部分
            .filter_map(|rest| rest.find('/').map(|i| &rest[i..]))
            .filter_map(|p| decode(p).map(|b| PathBuf::from(std::ffi::OsString::from_vec(b))))
            .collect()
    }

    fn decode(s: &str) -> Option<Vec<u8>> {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn roundtrip() {
            let p = Path::new("/home/shawn/下载/a b%.txt");
            let u = from_path(p);
            assert_eq!(u, "file:///home/shawn/%E4%B8%8B%E8%BD%BD/a%20b%25.txt");
            assert_eq!(parse_list(&format!("{u}\r\n")), vec![p.to_path_buf()]);
        }

        #[test]
        fn gnome_format_and_noise() {
            let list = parse_list("copy\nfile:///tmp/x\nhttps://example.com/\nfile://localhost/tmp/y\n");
            assert_eq!(list, vec![PathBuf::from("/tmp/x"), PathBuf::from("/tmp/y")]);
        }
    }
}
