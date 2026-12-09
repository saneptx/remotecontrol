//! 剪贴板自测：`cliptest watch` 打印变化；`cliptest set-text 文字` / `set-files 路径…` 写入后保持 30 秒；`cliptest files` 读复制的文件。
#[cfg(target_os = "linux")]
fn main() {
    use rc_linux::clipboard::Clipboard;
    use rc_protocol::data::{ClipData, ClipEvent};
    let args: Vec<String> = std::env::args().skip(1).collect();
    let c = Clipboard::spawn(Box::new(|ev| match ev {
        ClipEvent::Data(ClipData::Text(t)) => println!("变化: 文字 {t:?}"),
        ClipEvent::Data(ClipData::Image(p)) => println!("变化: 图片 {} 字节 PNG={}", p.len(), p.starts_with(b"\x89PNG")),
        ClipEvent::Data(d) => println!("变化: {d:?}"),
        ClipEvent::Files(f) => println!("变化: 文件 {f:?}"),
    }));
    std::thread::sleep(std::time::Duration::from_millis(300));
    match args.first().map(String::as_str) {
        Some("set-text") => c.set(ClipData::Text(args[1].clone())),
        Some("set-files") => c.set_files(args[1..].iter().map(Into::into).collect()),
        Some("files") => {
            println!("文件: {:?}", c.files());
            return;
        }
        _ => {}
    }
    std::thread::sleep(std::time::Duration::from_secs(args.get(0).map_or(30, |_| 15)));
}
#[cfg(not(target_os = "linux"))]
fn main() {}
