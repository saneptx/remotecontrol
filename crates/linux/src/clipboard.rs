//! X11 剪贴板（CLIPBOARD 选区）：变化时回调（XFixes），写入时由本进程持有选区、响应别的程序的粘贴请求。
//!
//! 所有 X 操作都在一个后台线程里完成；其它线程通过通道发命令。

use crate::uri;
use rc_protocol::data::{ClipData, ClipEvent};
use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

pub struct Clipboard {
    tx: Sender<Cmd>,
}

enum Cmd {
    Set(Owned),
    Files(Sender<Vec<PathBuf>>),
}

#[derive(Clone)]
enum Owned {
    Text(String),
    Image(Vec<u8>),
    Files(Vec<PathBuf>),
}

impl Clipboard {
    /// 连不上 X 服务器时返回的对象什么也不做（并打印原因）。
    pub fn spawn(on_change: Box<dyn Fn(ClipEvent) + Send>) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                if let Err(e) = Worker::new(on_change).and_then(|w| w.run(rx)) {
                    eprintln!("剪贴板不可用: {e}");
                }
            })
            .ok();
        Self { tx }
    }

    pub fn set(&self, data: ClipData) {
        let owned = match data {
            ClipData::Text(t) => Owned::Text(t),
            ClipData::Image(png) => Owned::Image(png),
            ClipData::Files { .. } => return,
        };
        let _ = self.tx.send(Cmd::Set(owned));
    }

    pub fn set_files(&self, paths: Vec<PathBuf>) {
        let _ = self.tx.send(Cmd::Set(Owned::Files(paths)));
    }

    /// 当前剪贴板里复制的文件（最多等 2 秒）。
    pub fn files(&self) -> Vec<PathBuf> {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Cmd::Files(tx)).is_err() {
            return Vec::new();
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default()
    }
}

type Err = Box<dyn std::error::Error>;

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    incr: Atom,
    prop: Atom,
    utf8: Atom,
    text_plain_utf8: Atom,
    text_plain: Atom,
    text: Atom,
    png: Atom,
    uri_list: Atom,
    gnome_files: Atom,
}

/// 向剪贴板所有者要数据的目的
enum Want {
    /// 剪贴板变了：先问有哪些格式
    Targets,
    Text,
    Image,
    /// 复制的文件（没有本地文件时退回文字）
    Files { has_text: bool },
    /// 其它线程在问当前复制的文件
    Query(Sender<Vec<PathBuf>>),
}

struct Active {
    want: Want,
    started: Instant,
    /// INCR 分段传输中累积的数据
    incr: Option<Vec<u8>>,
}

struct Worker {
    conn: RustConnection,
    win: Window,
    a: Atoms,
    on_change: Box<dyn Fn(ClipEvent) + Send>,
    owned: Option<Owned>,
    queue: VecDeque<(Atom, Want)>,
    active: Option<Active>,
    /// 上次上报的内容：GTK 程序复制后系统剪贴板管理器会接管一次选区，内容相同，不重复上报
    last: Option<ClipEvent>,
}

impl Worker {
    fn new(on_change: Box<dyn Fn(ClipEvent) + Send>) -> Result<Self, Err> {
        let (conn, screen) = RustConnection::connect(None)?;
        conn.prefetch_maximum_request_bytes();
        let root = conn.setup().roots[screen].root;
        let win = conn.generate_id()?;
        conn.create_window(
            0,
            win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let atom = |name: &str| -> Result<Atom, Err> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let a = Atoms {
            clipboard: atom("CLIPBOARD")?,
            targets: atom("TARGETS")?,
            incr: atom("INCR")?,
            prop: atom("SUPERCONTROL_CLIP")?,
            utf8: atom("UTF8_STRING")?,
            text_plain_utf8: atom("text/plain;charset=utf-8")?,
            text_plain: atom("text/plain")?,
            text: atom("TEXT")?,
            png: atom("image/png")?,
            uri_list: atom("text/uri-list")?,
            gnome_files: atom("x-special/gnome-copied-files")?,
        };
        conn.xfixes_query_version(5, 0)?.reply()?;
        conn.xfixes_select_selection_input(win, a.clipboard, xfixes::SelectionEventMask::SET_SELECTION_OWNER)?;
        conn.flush()?;
        Ok(Self { conn, win, a, on_change, owned: None, queue: VecDeque::new(), active: None, last: None })
    }

    fn run(mut self, rx: Receiver<Cmd>) -> Result<(), Err> {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(cmd) => self.command(cmd)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            while let Some(ev) = self.conn.poll_for_event()? {
                self.event(ev)?;
            }
            if self.active.as_ref().is_some_and(|a| a.started.elapsed() > Duration::from_secs(2)) {
                let a = self.active.take().unwrap();
                self.finish(a.want, None)?;
            }
            self.start_next()?;
            self.conn.flush()?;
            let mut pfd = libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, 30) };
        }
    }

    fn command(&mut self, cmd: Cmd) -> Result<(), Err> {
        match cmd {
            Cmd::Set(o) => {
                self.last = None;
                self.owned = Some(o);
                self.conn.set_selection_owner(self.win, self.a.clipboard, CURRENT_TIME)?;
            }
            Cmd::Files(reply) => match &self.owned {
                Some(Owned::Files(p)) => {
                    let _ = reply.send(p.clone());
                }
                Some(_) => {
                    let _ = reply.send(Vec::new());
                }
                None => self.queue.push_back((self.a.uri_list, Want::Query(reply))),
            },
        }
        Ok(())
    }

    fn event(&mut self, ev: Event) -> Result<(), Err> {
        match ev {
            Event::XfixesSelectionNotify(e) if e.selection == self.a.clipboard => {
                if e.owner == self.win || e.owner == NONE {
                    return Ok(());
                }
                self.owned = None;
                // 只关心最新的内容：丢掉还没开始的“剪贴板变化”请求
                self.queue.retain(|(_, w)| matches!(w, Want::Query(_)));
                self.queue.push_back((self.a.targets, Want::Targets));
            }
            Event::SelectionClear(e) if e.selection == self.a.clipboard => self.owned = None,
            Event::SelectionRequest(e) => self.serve(e)?,
            Event::SelectionNotify(e) if e.requestor == self.win => {
                let Some(mut active) = self.active.take() else { return Ok(()) };
                if e.property == NONE {
                    return self.finish(active.want, None);
                }
                let r = self.conn.get_property(true, self.win, self.a.prop, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
                if r.type_ == self.a.incr {
                    active.incr = Some(Vec::new());
                    active.started = Instant::now();
                    self.active = Some(active);
                } else {
                    self.finish(active.want, Some((r.type_, r.value)))?;
                }
            }
            Event::PropertyNotify(e) if e.window == self.win && e.atom == self.a.prop && e.state == Property::NEW_VALUE => {
                if self.active.as_ref().is_some_and(|a| a.incr.is_some()) {
                    let r = self.conn.get_property(true, self.win, self.a.prop, AtomEnum::ANY, 0, u32::MAX / 4)?.reply()?;
                    let mut active = self.active.take().unwrap();
                    if r.value.is_empty() {
                        let data = active.incr.take().unwrap();
                        self.finish(active.want, Some((r.type_, data)))?;
                    } else {
                        active.incr.as_mut().unwrap().extend_from_slice(&r.value);
                        active.started = Instant::now();
                        self.active = Some(active);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn report(&mut self, ev: ClipEvent) {
        if self.last.as_ref() != Some(&ev) {
            (self.on_change)(ev.clone());
            self.last = Some(ev);
        }
    }

    fn start_next(&mut self) -> Result<(), Err> {
        if self.active.is_some() {
            return Ok(());
        }
        let Some((target, want)) = self.queue.pop_front() else { return Ok(()) };
        self.conn.delete_property(self.win, self.a.prop)?;
        self.conn.convert_selection(self.win, self.a.clipboard, target, self.a.prop, CURRENT_TIME)?;
        self.active = Some(Active { want, started: Instant::now(), incr: None });
        Ok(())
    }

    /// 一次请求结束（`data` 为 None 表示对方拒绝或超时）。
    fn finish(&mut self, want: Want, data: Option<(Atom, Vec<u8>)>) -> Result<(), Err> {
        let a = &self.a;
        match want {
            Want::Targets => {
                let Some((_, bytes)) = data else { return Ok(()) };
                let targets: Vec<Atom> = bytes.chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]])).collect();
                let has = |t: Atom| targets.contains(&t);
                let text = [a.utf8, a.text_plain_utf8, AtomEnum::STRING.into()].into_iter().find(|t| has(*t));
                let next = if has(a.uri_list) || has(a.gnome_files) {
                    let t = if has(a.uri_list) { a.uri_list } else { a.gnome_files };
                    Some((t, Want::Files { has_text: text.is_some() }))
                } else if has(a.png) {
                    Some((a.png, Want::Image))
                } else {
                    text.map(|t| (t, Want::Text))
                };
                if let Some(n) = next {
                    self.queue.push_front(n);
                }
            }
            Want::Text => {
                if let Some((_, bytes)) = data {
                    let t = String::from_utf8_lossy(&bytes).into_owned();
                    if !t.is_empty() {
                        self.report(ClipEvent::Data(ClipData::Text(t)));
                    }
                }
            }
            Want::Image => {
                if let Some((_, png)) = data.filter(|(_, d)| !d.is_empty()) {
                    self.report(ClipEvent::Data(ClipData::Image(png)));
                }
            }
            Want::Files { has_text } => {
                let files = data.map(|(_, d)| uri::parse_list(&String::from_utf8_lossy(&d))).unwrap_or_default();
                if !files.is_empty() {
                    self.report(ClipEvent::Files(files));
                } else if has_text {
                    // 例如浏览器复制的链接：不是本地文件，按文字同步
                    self.queue.push_front((a.utf8, Want::Text));
                }
            }
            Want::Query(reply) => {
                let files = data.map(|(_, d)| uri::parse_list(&String::from_utf8_lossy(&d))).unwrap_or_default();
                let _ = reply.send(files);
            }
        }
        Ok(())
    }

    /// 别的程序要粘贴本进程持有的内容。
    fn serve(&mut self, e: SelectionRequestEvent) -> Result<(), Err> {
        let property = if e.property == NONE { e.target } else { e.property };
        let a = &self.a;
        let mut reply_prop = NONE;
        if e.selection == a.clipboard {
            if let Some(owned) = &self.owned {
                let text_targets = [a.utf8, a.text_plain_utf8, a.text_plain, a.text, AtomEnum::STRING.into()];
                let targets: Vec<Atom> = match owned {
                    Owned::Text(_) => text_targets.to_vec(),
                    Owned::Image(_) => vec![a.png],
                    Owned::Files(_) => vec![a.uri_list, a.gnome_files, a.utf8, a.text_plain],
                };
                if e.target == a.targets {
                    let mut all = vec![a.targets];
                    all.extend(&targets);
                    self.conn.change_property32(PropMode::REPLACE, e.requestor, property, AtomEnum::ATOM, &all)?;
                    reply_prop = property;
                } else if targets.contains(&e.target) {
                    let data: Vec<u8> = match owned {
                        Owned::Text(t) => t.as_bytes().to_vec(),
                        Owned::Image(png) => png.clone(),
                        Owned::Files(paths) => {
                            let uris: Vec<String> = paths.iter().map(|p| uri::from_path(p)).collect();
                            if e.target == a.uri_list {
                                uris.join("\r\n").into_bytes()
                            } else if e.target == a.gnome_files {
                                format!("copy\n{}", uris.join("\n")).into_bytes()
                            } else {
                                paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n").into_bytes()
                            }
                        }
                    };
                    // 超过单个请求上限的内容（几十 MB 的图片）不提供，免得连接出错
                    if data.len() + 1024 < self.conn.maximum_request_bytes() {
                        let ty = if e.target == a.text { a.utf8 } else { e.target };
                        self.conn.change_property8(PropMode::REPLACE, e.requestor, property, ty, &data)?;
                        reply_prop = property;
                    }
                }
            }
        }
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property: reply_prop,
        };
        self.conn.send_event(false, e.requestor, EventMask::NO_EVENT, notify)?;
        Ok(())
    }
}
