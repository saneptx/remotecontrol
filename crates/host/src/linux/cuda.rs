//! CUDA 驱动 API 的最小绑定（运行时从 libcuda.so.1 加载）：建上下文、分配显存、主机内存登记与拷贝。
//! 只为 NVENC 服务：截屏的共享内存经 DMA 拷进显存，再交给编码器。

use anyhow::{bail, Context, Result};
use std::ffi::c_void;

pub type CuContext = *mut c_void;
pub type CuDevicePtr = u64;
type CuResult = i32;

#[repr(C)]
struct Memcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: *const c_void,
    src_device: CuDevicePtr,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: *mut c_void,
    dst_device: CuDevicePtr,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}
const MEMORYTYPE_HOST: u32 = 1;
const MEMORYTYPE_DEVICE: u32 = 2;

struct Api {
    init: unsafe extern "C" fn(u32) -> CuResult,
    device_get: unsafe extern "C" fn(*mut i32, i32) -> CuResult,
    ctx_create: unsafe extern "C" fn(*mut CuContext, u32, i32) -> CuResult,
    ctx_destroy: unsafe extern "C" fn(CuContext) -> CuResult,
    ctx_push: unsafe extern "C" fn(CuContext) -> CuResult,
    ctx_pop: unsafe extern "C" fn(*mut CuContext) -> CuResult,
    mem_alloc_pitch: unsafe extern "C" fn(*mut CuDevicePtr, *mut usize, usize, usize, u32) -> CuResult,
    mem_free: unsafe extern "C" fn(CuDevicePtr) -> CuResult,
    host_register: unsafe extern "C" fn(*mut c_void, usize, u32) -> CuResult,
    host_unregister: unsafe extern "C" fn(*mut c_void) -> CuResult,
    memcpy_2d: unsafe extern "C" fn(*const Memcpy2D) -> CuResult,
}

fn check(r: CuResult, what: &str) -> Result<()> {
    if r != 0 {
        bail!("CUDA {what} 失败（错误码 {r}）");
    }
    Ok(())
}

/// 一个 CUDA 上下文。所有调用都先把它设为当前上下文，可以在任意线程使用（但不要并发）。
pub struct Cuda {
    api: Api,
    pub ctx: CuContext,
    _lib: libloading::Library,
}

unsafe impl Send for Cuda {}

impl Cuda {
    pub fn new() -> Result<Self> {
        unsafe {
            let lib = libloading::Library::new("libcuda.so.1").context("加载 libcuda.so.1 失败（需要 NVIDIA 显卡及专有驱动）")?;
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes()).context(concat!("libcuda 缺少 ", $name))?
                };
            }
            let api = Api {
                init: sym!("cuInit"),
                device_get: sym!("cuDeviceGet"),
                ctx_create: sym!("cuCtxCreate_v2"),
                ctx_destroy: sym!("cuCtxDestroy_v2"),
                ctx_push: sym!("cuCtxPushCurrent_v2"),
                ctx_pop: sym!("cuCtxPopCurrent_v2"),
                mem_alloc_pitch: sym!("cuMemAllocPitch_v2"),
                mem_free: sym!("cuMemFree_v2"),
                host_register: sym!("cuMemHostRegister_v2"),
                host_unregister: sym!("cuMemHostUnregister"),
                memcpy_2d: sym!("cuMemcpy2D_v2"),
            };
            check((api.init)(0), "cuInit")?;
            let mut dev = 0;
            check((api.device_get)(&mut dev, 0), "cuDeviceGet")?;
            let mut ctx = std::ptr::null_mut();
            check((api.ctx_create)(&mut ctx, 0, dev), "cuCtxCreate")?;
            let mut popped = std::ptr::null_mut();
            (api.ctx_pop)(&mut popped);
            Ok(Self { api, ctx, _lib: lib })
        }
    }

    fn with<T>(&self, f: impl FnOnce(&Api) -> T) -> T {
        unsafe {
            (self.api.ctx_push)(self.ctx);
            let r = f(&self.api);
            let mut popped = std::ptr::null_mut();
            (self.api.ctx_pop)(&mut popped);
            r
        }
    }

    /// 分配一块二维显存，返回 (地址, 行距)。
    pub fn alloc_pitch(&self, width_bytes: usize, height: usize) -> Result<(CuDevicePtr, usize)> {
        self.with(|api| {
            let (mut ptr, mut pitch) = (0, 0);
            check(unsafe { (api.mem_alloc_pitch)(&mut ptr, &mut pitch, width_bytes, height, 16) }, "cuMemAllocPitch")?;
            Ok((ptr, pitch))
        })
    }

    pub fn free(&self, ptr: CuDevicePtr) {
        self.with(|api| unsafe { (api.mem_free)(ptr) });
    }

    /// 把主机内存锁页并登记给 CUDA（拷贝时走 DMA，不经过 CPU）。失败也能拷，只是慢一些。
    pub fn register_host(&self, ptr: *mut c_void, len: usize) -> bool {
        self.with(|api| unsafe { (api.host_register)(ptr, len, 0) } == 0)
    }

    pub fn unregister_host(&self, ptr: *mut c_void) {
        self.with(|api| unsafe { (api.host_unregister)(ptr) });
    }

    /// 主机 → 显存的二维拷贝（同步完成）。
    pub fn copy_to_device(&self, src: *const c_void, src_pitch: usize, dst: CuDevicePtr, dst_pitch: usize, width_bytes: usize, height: usize) -> Result<()> {
        let p = Memcpy2D {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: MEMORYTYPE_HOST,
            src_host: src,
            src_device: 0,
            src_array: std::ptr::null_mut(),
            src_pitch,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: MEMORYTYPE_DEVICE,
            dst_host: std::ptr::null_mut(),
            dst_device: dst,
            dst_array: std::ptr::null_mut(),
            dst_pitch,
            width_in_bytes: width_bytes,
            height,
        };
        self.with(|api| check(unsafe { (api.memcpy_2d)(&p) }, "cuMemcpy2D"))
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        unsafe { (self.api.ctx_destroy)(self.ctx) };
    }
}
