//! NVENC 超低延迟编码（Linux）：输入是 CUDA 显存里的 BGRA 画面，输出 Annex-B 码流。
//! 编码参数与 Windows 版（`win/nvenc.rs`）一致：P1 预设 + ULTRA_LOW_LATENCY、无 B 帧、无限 GOP、单帧 VBV 的 CBR。

use super::cuda::{CuDevicePtr, Cuda};
use crate::nvenc_sys::*;
use anyhow::{anyhow, bail, Context, Result};
use rc_protocol::Codec;
use std::ffi::c_void;
use std::ptr::null_mut;

type CreateInstance = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;
type GetMaxVersion = unsafe extern "C" fn(*mut u32) -> NVENCSTATUS;

pub struct Encoder {
    api: NV_ENCODE_API_FUNCTION_LIST,
    enc: *mut c_void,
    bitstream: *mut c_void,
    registered: *mut c_void,
    width: u32,
    height: u32,
    frame_idx: u64,
    /// 编码器的输入：一块 BGRA 显存
    pub input: CuDevicePtr,
    pub input_pitch: usize,
    cuda: std::sync::Arc<Cuda>,
    _lib: libloading::Library,
}

unsafe impl Send for Encoder {}

fn check(status: NVENCSTATUS, what: &str) -> Result<()> {
    if status == _NVENCSTATUS::NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(anyhow!("NVENC {what} 失败: {status:?}"))
    }
}

impl Encoder {
    pub fn new(cuda: std::sync::Arc<Cuda>, width: u32, height: u32, fps: u32, bitrate_mbps: u32, codec: Codec) -> Result<Self> {
        unsafe {
            let lib = libloading::Library::new("libnvidia-encode.so.1").context("加载 libnvidia-encode.so.1 失败（需要 NVIDIA 显卡及专有驱动）")?;

            let mut max_ver = 0u32;
            let get_max: libloading::Symbol<GetMaxVersion> = lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0")?;
            check(get_max(&mut max_ver), "GetMaxSupportedVersion")?;
            let need = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
            if max_ver < need {
                bail!("显卡驱动过旧：需要 NVENC API {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION}，驱动仅支持 {}.{}，请升级驱动", max_ver >> 4, max_ver & 0xf);
            }

            let mut api = NV_ENCODE_API_FUNCTION_LIST { version: NV_ENCODE_API_FUNCTION_LIST_VER, ..Default::default() };
            let create: libloading::Symbol<CreateInstance> = lib.get(b"NvEncodeAPICreateInstance\0")?;
            check(create(&mut api), "CreateInstance")?;

            let (input, input_pitch) = cuda.alloc_pitch(width as usize * 4, height as usize)?;
            let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
                version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
                deviceType: _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_CUDA,
                device: cuda.ctx,
                apiVersion: NVENCAPI_VERSION,
                ..Default::default()
            };
            let mut enc = null_mut();
            if let Err(e) = check(api.nvEncOpenEncodeSessionEx.context("nvEncOpenEncodeSessionEx")?(&mut open, &mut enc), "OpenEncodeSession") {
                cuda.free(input);
                return Err(e);
            }

            // 之后任何一步失败都由 Drop 负责清理。
            let mut this = Self {
                api,
                enc,
                bitstream: null_mut(),
                registered: null_mut(),
                width,
                height,
                frame_idx: 0,
                input,
                input_pitch,
                cuda,
                _lib: lib,
            };
            this.init(fps, bitrate_mbps, codec)?;
            Ok(this)
        }
    }

    unsafe fn init(&mut self, fps: u32, bitrate_mbps: u32, codec: Codec) -> Result<()> {
        let api = &self.api;
        let (codec_guid, profile) = match codec {
            Codec::Hevc => (NV_ENC_CODEC_HEVC_GUID, NV_ENC_HEVC_PROFILE_MAIN_GUID),
            Codec::H264 => (NV_ENC_CODEC_H264_GUID, NV_ENC_H264_PROFILE_HIGH_GUID),
        };
        let preset = NV_ENC_PRESET_P1_GUID;
        let tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;

        // 以预设为基础再改。结构体很大（几 KB），放堆上。
        let mut preset_cfg: Box<NV_ENC_PRESET_CONFIG> = Box::default();
        preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
        preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
        check(
            api.nvEncGetEncodePresetConfigEx.context("nvEncGetEncodePresetConfigEx")?(self.enc, codec_guid, preset, tuning, &mut *preset_cfg),
            "GetEncodePresetConfigEx",
        )?;

        let mut config: Box<NV_ENC_CONFIG> = Box::new(preset_cfg.presetCfg);
        config.version = NV_ENC_CONFIG_VER;
        // 两个方向统一用 4:2:0：码率更低，Mac 的硬件编码器和各家硬件解码器都支持
        config.profileGUID = profile;
        config.gopLength = NVENC_INFINITE_GOPLENGTH;
        config.frameIntervalP = 1; // 无 B 帧

        let bitrate = bitrate_mbps.saturating_mul(1_000_000);
        let rc = &mut config.rcParams;
        rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
        rc.averageBitRate = bitrate;
        rc.maxBitRate = bitrate;
        rc.vbvBufferSize = bitrate / fps; // 一帧
        rc.vbvInitialDelay = rc.vbvBufferSize;

        // NVENC 内部把 BGRA 按 BT.601 limited 转成 YUV（4:2:0）；在 VUI 里如实声明，解码端才能精确还原。
        // 每个 IDR 都带参数集，控制端可随时加入。
        let vui = match codec {
            Codec::Hevc => {
                let hevc = &mut config.encodeCodecConfig.hevcConfig;
                hevc.set_chromaFormatIDC(1);
                hevc.set_repeatSPSPPS(1);
                hevc.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                &mut hevc.hevcVUIParameters
            }
            Codec::H264 => {
                let h264 = &mut config.encodeCodecConfig.h264Config;
                h264.chromaFormatIDC = 1;
                h264.set_repeatSPSPPS(1);
                h264.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                &mut h264.h264VUIParameters
            }
        };
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFormat = _NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        vui.videoFullRangeFlag = 0;
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        vui.transferCharacteristics = _NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
        vui.colourMatrix = _NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT470BG;

        let mut init: Box<NV_ENC_INITIALIZE_PARAMS> = Box::default();
        init.version = NV_ENC_INITIALIZE_PARAMS_VER;
        init.encodeGUID = codec_guid;
        init.presetGUID = preset;
        init.tuningInfo = tuning;
        init.encodeWidth = self.width;
        init.encodeHeight = self.height;
        init.darWidth = self.width;
        init.darHeight = self.height;
        init.maxEncodeWidth = self.width;
        init.maxEncodeHeight = self.height;
        init.frameRateNum = fps;
        init.frameRateDen = 1;
        init.enableEncodeAsync = 0; // 同步模式：EncodePicture 之后直接 LockBitstream 取结果
        init.enablePTD = 1;
        init.encodeConfig = &mut *config;
        check(
            api.nvEncInitializeEncoder.context("nvEncInitializeEncoder")?(self.enc, &mut *init),
            "InitializeEncoder（显卡可能不支持该编码格式；HEVC 需要 GTX 950 / 10 系及以上）",
        )?;

        let mut bs = NV_ENC_CREATE_BITSTREAM_BUFFER { version: NV_ENC_CREATE_BITSTREAM_BUFFER_VER, ..Default::default() };
        check(api.nvEncCreateBitstreamBuffer.context("nvEncCreateBitstreamBuffer")?(self.enc, &mut bs), "CreateBitstreamBuffer")?;
        self.bitstream = bs.bitstreamBuffer;

        let mut reg = NV_ENC_REGISTER_RESOURCE {
            version: NV_ENC_REGISTER_RESOURCE_VER,
            resourceType: _NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
            width: self.width,
            height: self.height,
            pitch: self.input_pitch as u32,
            subResourceIndex: 0,
            resourceToRegister: self.input as *mut c_void,
            bufferFormat: _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB, // 内存里是 B,G,R,A，与 X11 的 32 位像素一致
            bufferUsage: _NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
            ..Default::default()
        };
        check(api.nvEncRegisterResource.context("nvEncRegisterResource")?(self.enc, &mut reg), "RegisterResource")?;
        self.registered = reg.registeredResource;
        Ok(())
    }

    /// 编码输入显存的当前内容。返回 (Annex-B 数据, 是否关键帧)。
    pub fn encode(&mut self, force_idr: bool) -> Result<(Vec<u8>, bool)> {
        unsafe {
            let api = &self.api;
            let mut map = NV_ENC_MAP_INPUT_RESOURCE {
                version: NV_ENC_MAP_INPUT_RESOURCE_VER,
                registeredResource: self.registered,
                ..Default::default()
            };
            check(api.nvEncMapInputResource.context("nvEncMapInputResource")?(self.enc, &mut map), "MapInputResource")?;

            let mut pic: Box<NV_ENC_PIC_PARAMS> = Box::default();
            pic.version = NV_ENC_PIC_PARAMS_VER;
            pic.inputWidth = self.width;
            pic.inputHeight = self.height;
            pic.inputPitch = self.input_pitch as u32;
            pic.inputBuffer = map.mappedResource;
            pic.bufferFmt = map.mappedBufferFmt;
            pic.outputBitstream = self.bitstream;
            pic.pictureStruct = _NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
            pic.inputTimeStamp = self.frame_idx;
            if force_idr {
                pic.encodePicFlags =
                    _NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32 | _NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32;
            }
            self.frame_idx += 1;

            let encoded = check(api.nvEncEncodePicture.context("nvEncEncodePicture")?(self.enc, &mut *pic), "EncodePicture").and_then(|()| {
                let mut lock: Box<NV_ENC_LOCK_BITSTREAM> = Box::default();
                lock.version = NV_ENC_LOCK_BITSTREAM_VER;
                lock.outputBitstream = self.bitstream;
                check(api.nvEncLockBitstream.context("nvEncLockBitstream")?(self.enc, &mut *lock), "LockBitstream")?;
                let data = std::slice::from_raw_parts(lock.bitstreamBufferPtr as *const u8, lock.bitstreamSizeInBytes as usize).to_vec();
                let keyframe = lock.pictureType == _NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR;
                if let Some(unlock) = api.nvEncUnlockBitstream {
                    unlock(self.enc, self.bitstream);
                }
                Ok((data, keyframe))
            });

            if let Some(unmap) = api.nvEncUnmapInputResource {
                unmap(self.enc, map.mappedResource);
            }
            encoded
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if !self.registered.is_null() {
                if let Some(f) = self.api.nvEncUnregisterResource {
                    f(self.enc, self.registered);
                }
            }
            if !self.bitstream.is_null() {
                if let Some(f) = self.api.nvEncDestroyBitstreamBuffer {
                    f(self.enc, self.bitstream);
                }
            }
            if let Some(f) = self.api.nvEncDestroyEncoder {
                f(self.enc);
            }
        }
        self.cuda.free(self.input);
    }
}
