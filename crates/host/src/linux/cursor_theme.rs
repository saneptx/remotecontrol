//! 按图片认出没有名字的光标。
//!
//! GTK 等程序用 libXcursor 自己读主题图片、自己建光标，不给光标起名字，XFixes 读到的名字是空的。
//! 但图片和光标主题里的一模一样：把主题里各个标准光标的图片读出来做成“图片指纹 → 形状”表，查表即可。
//! 主题名和大小取自 X 资源（Xcursor.theme / Xcursor.size，GNOME 会设置），读图片用系统的 libXcursor。

use super::shape_from_name;
use rc_protocol::CursorShape;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, CString};
use std::hash::{Hash, Hasher};

/// 要认的光标名（同一形状有多个别名，主题里不一定每个都有）。
const NAMES: &[&str] = &[
    "default", "left_ptr", "arrow", "top_left_arrow",
    "text", "xterm", "ibeam", "vertical-text",
    "pointer", "hand", "hand1", "hand2", "pointing_hand",
    "wait", "watch", "progress", "left_ptr_watch", "half-busy",
    "crosshair", "cross", "tcross", "cell", "plus",
    "ns-resize", "n-resize", "s-resize", "row-resize", "sb_v_double_arrow", "v_double_arrow", "top_side", "bottom_side",
    "ew-resize", "e-resize", "w-resize", "col-resize", "sb_h_double_arrow", "h_double_arrow", "left_side", "right_side",
    "nwse-resize", "nw-resize", "se-resize", "top_left_corner", "bottom_right_corner", "bd_double_arrow", "size_fdiag",
    "nesw-resize", "ne-resize", "sw-resize", "top_right_corner", "bottom_left_corner", "fd_double_arrow", "size_bdiag",
    "move", "all-scroll", "fleur", "grabbing", "grab", "size_all", "dnd-move",
    "not-allowed", "no-drop", "crossed_circle", "forbidden",
    "help", "question_arrow", "whats_this", "left_ptr_help",
];

#[repr(C)]
struct XcursorImage {
    version: c_uint,
    size: c_uint,
    width: c_uint,
    height: c_uint,
    xhot: c_uint,
    yhot: c_uint,
    delay: c_uint,
    pixels: *const u32,
}

#[repr(C)]
struct XcursorImages {
    nimage: c_int,
    images: *const *const XcursorImage,
    name: *const c_char,
}

type LoadImages = unsafe extern "C" fn(*const c_char, *const c_char, c_int) -> *mut XcursorImages;
type DestroyImages = unsafe extern "C" fn(*mut XcursorImages);

/// 光标图片的指纹：尺寸、热点和像素。
pub fn fingerprint(w: u32, h: u32, xhot: u32, yhot: u32, pixels: &[u32]) -> u64 {
    let mut hasher = DefaultHasher::new();
    (w, h, xhot, yhot, pixels).hash(&mut hasher);
    hasher.finish()
}

pub struct ThemeCursors {
    lib: Option<libloading::Library>,
    theme: CString,
    /// 按光标大小分别建表（缩放比例变了，光标大小也跟着变）
    tables: HashMap<u32, HashMap<u64, CursorShape>>,
}

impl ThemeCursors {
    /// `resources` 是根窗口的 RESOURCE_MANAGER 属性（X 资源数据库的文本）。
    pub fn new(resources: &str) -> Self {
        let theme = resources
            .lines()
            .find_map(|l| l.strip_prefix("Xcursor.theme:"))
            .map(|t| t.trim().to_owned())
            .or_else(|| std::env::var("XCURSOR_THEME").ok())
            .unwrap_or_else(|| "default".into());
        let lib = unsafe { libloading::Library::new("libXcursor.so.1") }.ok();
        if lib.is_none() {
            eprintln!("找不到 libXcursor，程序自己设置的光标只能显示成箭头");
        }
        Self { lib, theme: CString::new(theme).unwrap_or_default(), tables: HashMap::new() }
    }

    /// 查这张光标图片是哪个标准形状；不认识的返回 None。
    pub fn lookup(&mut self, w: u32, h: u32, xhot: u32, yhot: u32, pixels: &[u32]) -> Option<CursorShape> {
        let size = w.max(h);
        if !self.tables.contains_key(&size) {
            let table = self.load(size);
            self.tables.insert(size, table);
        }
        self.tables[&size].get(&fingerprint(w, h, xhot, yhot, pixels)).copied()
    }

    fn load(&self, size: u32) -> HashMap<u64, CursorShape> {
        let mut table = HashMap::new();
        let Some(lib) = &self.lib else { return table };
        unsafe {
            let (Ok(load), Ok(destroy)) = (
                lib.get::<LoadImages>(b"XcursorLibraryLoadImages\0"),
                lib.get::<DestroyImages>(b"XcursorImagesDestroy\0"),
            ) else {
                return table;
            };
            for name in NAMES {
                let Ok(cname) = CString::new(*name) else { continue };
                let images = load(cname.as_ptr(), self.theme.as_ptr(), size as c_int);
                if images.is_null() {
                    continue;
                }
                let shape = shape_from_name(name);
                let list = &*images;
                for i in 0..list.nimage.max(0) as usize {
                    let im = &**list.images.add(i);
                    let pixels = std::slice::from_raw_parts(im.pixels, (im.width * im.height) as usize);
                    // 同一张图出现在多个名字下时，以先出现的（更常用的名字）为准
                    table.entry(fingerprint(im.width, im.height, im.xhot, im.yhot, pixels)).or_insert(shape);
                }
                destroy(images);
            }
        }
        table
    }
}
