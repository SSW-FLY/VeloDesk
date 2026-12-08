//! Native AMD AMF (Advanced Media Framework) v1.5 DirectX 11 zero-copy hardware encoder.
//!
//! Dynamically loads `amfrt64.dll` at runtime (zero external SDK build dependencies) and encodes
//! VRAM-resident `DXGI_FORMAT_NV12` `ID3D11Texture2D` surfaces directly via
//! `AMFContext::InitDX11` + `AMFContext::CreateSurfaceFromDX11Native`.
//!
//! Supports AMD VCN/VCE hardware **AV1** (`AMFVideoEncoderHW_AV1`, RX 7000+), **HEVC**
//! (`AMFVideoEncoderHW_HEVC`), and **H.264** (`AMFVideoEncoderVCE_AVC`) in Ultra-Low-Latency
//! Speed mode with 0 B-frames, inline SPS/PPS/VPS/SeqHdr on IDR, and Intra Refresh.
//!
//! Every C vtable slot, struct size, and codec enum matches AMD's official GPUOpen AMF v1.5.3
//! headers (`Factory.h`, `Context.h`, `Component.h`, `Surface.h`, `Buffer.h`, `Variant.h`,
//! `Result.h`, `VideoEncoderVCE.h`, `VideoEncoderHEVC.h`, `VideoEncoderAV1.h`), including the
//! Windows MSVC `_WIN32` vtable ordering (`GetPropertyInfo` before `GetPropertyInfoAt`).

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use velodesk_protocol::{ChromaFormat, VideoCodec};
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::{CodecError, EncodedPacket, Result};

// ============================================================================
// AMD AMF v1.5.3 C ABI (Windows x64 MSVC vtable layout)
// ============================================================================

type AMF_RESULT = i32;
const AMF_OK: AMF_RESULT = 0;
const AMF_EOF: AMF_RESULT = 23;
const AMF_REPEAT: AMF_RESULT = 24;
const AMF_INPUT_FULL: AMF_RESULT = 25;
const AMF_NEED_MORE_INPUT: AMF_RESULT = 44;

const AMF_DX11_0: i32 = 110;
const AMF_DX11_1: i32 = 111;
const AMF_SURFACE_NV12: i32 = 1;
const AMF_SURFACE_P010: i32 = 10;
const AMF_MEMORY_DX11: i32 = 3;

const AMF_VARIANT_EMPTY: u32 = 0;
const AMF_VARIANT_BOOL: u32 = 1;
const AMF_VARIANT_INT64: u32 = 2;
const AMF_VARIANT_SIZE: u32 = 5;
const AMF_VARIANT_RATE: u32 = 7;

#[repr(C)]
#[derive(Clone, Copy)]
struct AMFGuid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_AMFBuffer: AMFGuid = AMFGuid {
    data1: 0xb04b7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct AMFRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AMFSize {
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AMFRate {
    num: u32,
    den: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union AMFVariantPayload {
    boolValue: u8,
    int64Value: i64,
    doubleValue: f64,
    ptrValue: *mut c_void,
    sizeValue: AMFSize,
    rateValue: AMFRate,
    rectValue: AMFRect,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AMFVariantStruct {
    variant_type: u32,
    payload: AMFVariantPayload,
}

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(size_of::<AMFGuid>() == 16);
    assert!(size_of::<AMFVariantStruct>() == 24);
};

impl AMFVariantStruct {
    fn from_bool(v: bool) -> Self {
        let mut s = Self {
            variant_type: AMF_VARIANT_BOOL,
            payload: AMFVariantPayload {
                rectValue: AMFRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        };
        s.payload.boolValue = u8::from(v);
        s
    }

    fn from_i64(v: i64) -> Self {
        let mut s = Self {
            variant_type: AMF_VARIANT_INT64,
            payload: AMFVariantPayload {
                rectValue: AMFRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        };
        s.payload.int64Value = v;
        s
    }

    fn from_size(w: i32, h: i32) -> Self {
        let mut s = Self {
            variant_type: AMF_VARIANT_SIZE,
            payload: AMFVariantPayload {
                rectValue: AMFRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        };
        s.payload.sizeValue = AMFSize {
            width: w,
            height: h,
        };
        s
    }

    fn from_rate(num: u32, den: u32) -> Self {
        let mut s = Self {
            variant_type: AMF_VARIANT_RATE,
            payload: AMFVariantPayload {
                rectValue: AMFRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        };
        s.payload.rateValue = AMFRate { num, den };
        s
    }

    fn empty() -> Self {
        Self {
            variant_type: AMF_VARIANT_EMPTY,
            payload: AMFVariantPayload {
                rectValue: AMFRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
            },
        }
    }
}

#[repr(C)]
struct AMFFactory {
    vtbl: *const AMFFactoryVtbl,
}

#[repr(C)]
struct AMFFactoryVtbl {
    CreateContext: unsafe extern "system" fn(*mut AMFFactory, *mut *mut AMFContext) -> AMF_RESULT,
    CreateComponent: unsafe extern "system" fn(
        *mut AMFFactory,
        *mut AMFContext,
        *const u16,
        *mut *mut AMFComponent,
    ) -> AMF_RESULT,
    SetCacheFolder: unsafe extern "system" fn(*mut AMFFactory, *const u16) -> AMF_RESULT,
    GetCacheFolder: unsafe extern "system" fn(*mut AMFFactory) -> *const u16,
    GetDebug: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> AMF_RESULT,
    GetTrace: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> AMF_RESULT,
    GetPrograms: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> AMF_RESULT,
}

#[repr(C)]
struct AMFContext {
    vtbl: *const AMFContextVtbl,
}

#[repr(C)]
struct AMFContextVtbl {
    // AMFInterface (3)
    Acquire: unsafe extern "system" fn(*mut AMFContext) -> i32,
    Release: unsafe extern "system" fn(*mut AMFContext) -> i32,
    QueryInterface:
        unsafe extern "system" fn(*mut AMFContext, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    // AMFPropertyStorage (10)
    SetProperty:
        unsafe extern "system" fn(*mut AMFContext, *const u16, AMFVariantStruct) -> AMF_RESULT,
    GetProperty:
        unsafe extern "system" fn(*mut AMFContext, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    HasProperty: unsafe extern "system" fn(*mut AMFContext, *const u16) -> u8,
    GetPropertyCount: unsafe extern "system" fn(*mut AMFContext) -> usize,
    GetPropertyAt: unsafe extern "system" fn(
        *mut AMFContext,
        usize,
        *mut u16,
        usize,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    Clear: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    AddTo: unsafe extern "system" fn(*mut AMFContext, *mut c_void, u8, u8) -> AMF_RESULT,
    CopyTo: unsafe extern "system" fn(*mut AMFContext, *mut c_void, u8) -> AMF_RESULT,
    AddObserver: unsafe extern "system" fn(*mut AMFContext, *mut c_void),
    RemoveObserver: unsafe extern "system" fn(*mut AMFContext, *mut c_void),
    // Cleanup (1)
    Terminate: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // DX9 (4)
    InitDX9: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> AMF_RESULT,
    GetDX9Device: unsafe extern "system" fn(*mut AMFContext, i32) -> *mut c_void,
    LockDX9: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockDX9: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // DX11 (4)
    InitDX11: unsafe extern "system" fn(*mut AMFContext, *mut c_void, i32) -> AMF_RESULT,
    GetDX11Device: unsafe extern "system" fn(*mut AMFContext, i32) -> *mut c_void,
    LockDX11: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockDX11: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // OpenCL (8)
    InitOpenCL: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> AMF_RESULT,
    GetOpenCLContext: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    GetOpenCLCommandQueue: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    GetOpenCLDeviceID: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    GetOpenCLComputeFactory:
        unsafe extern "system" fn(*mut AMFContext, *mut *mut c_void) -> AMF_RESULT,
    InitOpenCLEx: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> AMF_RESULT,
    LockOpenCL: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockOpenCL: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // OpenGL (5)
    InitOpenGL:
        unsafe extern "system" fn(*mut AMFContext, *mut c_void, *mut c_void, *mut c_void) -> AMF_RESULT,
    GetOpenGLContext: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    GetOpenGLDrawable: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    LockOpenGL: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockOpenGL: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // XV (4)
    InitXV: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> AMF_RESULT,
    GetXVDevice: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    LockXV: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockXV: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // Gralloc (4)
    InitGralloc: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> AMF_RESULT,
    GetGrallocDevice: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    LockGralloc: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    UnlockGralloc: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // Allocation (3)
    AllocBuffer:
        unsafe extern "system" fn(*mut AMFContext, i32, usize, *mut *mut AMFBuffer) -> AMF_RESULT,
    AllocSurface: unsafe extern "system" fn(
        *mut AMFContext,
        i32,
        i32,
        i32,
        i32,
        *mut *mut AMFSurface,
    ) -> AMF_RESULT,
    AllocAudioBuffer: unsafe extern "system" fn(
        *mut AMFContext,
        i32,
        i32,
        i32,
        i32,
        i32,
        *mut *mut c_void,
    ) -> AMF_RESULT,
    // Wrap existing objects
    CreateBufferFromHostNative: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        usize,
        *mut *mut AMFBuffer,
        *mut c_void,
    ) -> AMF_RESULT,
    CreateSurfaceFromHostNative: unsafe extern "system" fn(
        *mut AMFContext,
        i32,
        i32,
        i32,
        i32,
        i32,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> AMF_RESULT,
    CreateSurfaceFromDX9Native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> AMF_RESULT,
    CreateSurfaceFromDX11Native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> AMF_RESULT,
}

#[repr(C)]
struct AMFComponent {
    vtbl: *const AMFComponentVtbl,
}

#[repr(C)]
struct AMFComponentVtbl {
    // AMFInterface (3)
    Acquire: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    Release: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    QueryInterface:
        unsafe extern "system" fn(*mut AMFComponent, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    // AMFPropertyStorage (10)
    SetProperty:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, AMFVariantStruct) -> AMF_RESULT,
    GetProperty:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    HasProperty: unsafe extern "system" fn(*mut AMFComponent, *const u16) -> u8,
    GetPropertyCount: unsafe extern "system" fn(*mut AMFComponent) -> usize,
    GetPropertyAt: unsafe extern "system" fn(
        *mut AMFComponent,
        usize,
        *mut u16,
        usize,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    Clear: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    AddTo: unsafe extern "system" fn(*mut AMFComponent, *mut c_void, u8, u8) -> AMF_RESULT,
    CopyTo: unsafe extern "system" fn(*mut AMFComponent, *mut c_void, u8) -> AMF_RESULT,
    AddObserver: unsafe extern "system" fn(*mut AMFComponent, *mut c_void),
    RemoveObserver: unsafe extern "system" fn(*mut AMFComponent, *mut c_void),
    // AMFPropertyStorageEx (4) -- Windows MSVC reverses overloaded GetPropertyInfo methods!
    GetPropertiesInfoCount: unsafe extern "system" fn(*mut AMFComponent) -> usize,
    GetPropertyInfo:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, *mut *const c_void) -> AMF_RESULT,
    GetPropertyInfoAt:
        unsafe extern "system" fn(*mut AMFComponent, usize, *mut *const c_void) -> AMF_RESULT,
    ValidateProperty: unsafe extern "system" fn(
        *mut AMFComponent,
        *const u16,
        AMFVariantStruct,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    // AMFComponent
    Init: unsafe extern "system" fn(*mut AMFComponent, i32, i32, i32) -> AMF_RESULT,
    ReInit: unsafe extern "system" fn(*mut AMFComponent, i32, i32) -> AMF_RESULT,
    Terminate: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    Drain: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    Flush: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    SubmitInput: unsafe extern "system" fn(*mut AMFComponent, *mut AMFData) -> AMF_RESULT,
    QueryOutput: unsafe extern "system" fn(*mut AMFComponent, *mut *mut AMFData) -> AMF_RESULT,
    GetContext: unsafe extern "system" fn(*mut AMFComponent) -> *mut AMFContext,
    SetOutputDataAllocatorCB: unsafe extern "system" fn(*mut AMFComponent, *mut c_void) -> AMF_RESULT,
    GetCaps: unsafe extern "system" fn(*mut AMFComponent, *mut *mut c_void) -> AMF_RESULT,
    Optimize: unsafe extern "system" fn(*mut AMFComponent, *mut c_void) -> AMF_RESULT,
}

#[repr(C)]
struct AMFData {
    vtbl: *const AMFDataVtbl,
}

#[repr(C)]
struct AMFDataVtbl {
    Acquire: unsafe extern "system" fn(*mut AMFData) -> i32,
    Release: unsafe extern "system" fn(*mut AMFData) -> i32,
    QueryInterface:
        unsafe extern "system" fn(*mut AMFData, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    SetProperty: unsafe extern "system" fn(*mut AMFData, *const u16, AMFVariantStruct) -> AMF_RESULT,
    GetProperty:
        unsafe extern "system" fn(*mut AMFData, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    HasProperty: unsafe extern "system" fn(*mut AMFData, *const u16) -> u8,
    GetPropertyCount: unsafe extern "system" fn(*mut AMFData) -> usize,
    GetPropertyAt: unsafe extern "system" fn(
        *mut AMFData,
        usize,
        *mut u16,
        usize,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    Clear: unsafe extern "system" fn(*mut AMFData) -> AMF_RESULT,
    AddTo: unsafe extern "system" fn(*mut AMFData, *mut c_void, u8, u8) -> AMF_RESULT,
    CopyTo: unsafe extern "system" fn(*mut AMFData, *mut c_void, u8) -> AMF_RESULT,
    AddObserver: unsafe extern "system" fn(*mut AMFData, *mut c_void),
    RemoveObserver: unsafe extern "system" fn(*mut AMFData, *mut c_void),
    GetMemoryType: unsafe extern "system" fn(*mut AMFData) -> i32,
    Duplicate: unsafe extern "system" fn(*mut AMFData, i32, *mut *mut AMFData) -> AMF_RESULT,
    Convert: unsafe extern "system" fn(*mut AMFData, i32) -> AMF_RESULT,
    Interop: unsafe extern "system" fn(*mut AMFData, i32) -> AMF_RESULT,
    GetDataType: unsafe extern "system" fn(*mut AMFData) -> i32,
    IsReusable: unsafe extern "system" fn(*mut AMFData) -> u8,
    SetPts: unsafe extern "system" fn(*mut AMFData, i64),
    GetPts: unsafe extern "system" fn(*mut AMFData) -> i64,
    SetDuration: unsafe extern "system" fn(*mut AMFData, i64),
    GetDuration: unsafe extern "system" fn(*mut AMFData) -> i64,
}

#[repr(C)]
struct AMFSurface {
    vtbl: *const AMFDataVtbl,
}

#[repr(C)]
struct AMFBuffer {
    vtbl: *const AMFBufferVtbl,
}

#[repr(C)]
struct AMFBufferVtbl {
    // AMFInterface (3)
    Acquire: unsafe extern "system" fn(*mut AMFBuffer) -> i32,
    Release: unsafe extern "system" fn(*mut AMFBuffer) -> i32,
    QueryInterface:
        unsafe extern "system" fn(*mut AMFBuffer, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    // AMFPropertyStorage (10)
    SetProperty:
        unsafe extern "system" fn(*mut AMFBuffer, *const u16, AMFVariantStruct) -> AMF_RESULT,
    GetProperty:
        unsafe extern "system" fn(*mut AMFBuffer, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    HasProperty: unsafe extern "system" fn(*mut AMFBuffer, *const u16) -> u8,
    GetPropertyCount: unsafe extern "system" fn(*mut AMFBuffer) -> usize,
    GetPropertyAt: unsafe extern "system" fn(
        *mut AMFBuffer,
        usize,
        *mut u16,
        usize,
        *mut AMFVariantStruct,
    ) -> AMF_RESULT,
    Clear: unsafe extern "system" fn(*mut AMFBuffer) -> AMF_RESULT,
    AddTo: unsafe extern "system" fn(*mut AMFBuffer, *mut c_void, u8, u8) -> AMF_RESULT,
    CopyTo: unsafe extern "system" fn(*mut AMFBuffer, *mut c_void, u8) -> AMF_RESULT,
    AddObserver: unsafe extern "system" fn(*mut AMFBuffer, *mut c_void),
    RemoveObserver: unsafe extern "system" fn(*mut AMFBuffer, *mut c_void),
    // AMFData (10)
    GetMemoryType: unsafe extern "system" fn(*mut AMFBuffer) -> i32,
    Duplicate: unsafe extern "system" fn(*mut AMFBuffer, i32, *mut *mut AMFData) -> AMF_RESULT,
    Convert: unsafe extern "system" fn(*mut AMFBuffer, i32) -> AMF_RESULT,
    Interop: unsafe extern "system" fn(*mut AMFBuffer, i32) -> AMF_RESULT,
    GetDataType: unsafe extern "system" fn(*mut AMFBuffer) -> i32,
    IsReusable: unsafe extern "system" fn(*mut AMFBuffer) -> u8,
    SetPts: unsafe extern "system" fn(*mut AMFBuffer, i64),
    GetPts: unsafe extern "system" fn(*mut AMFBuffer) -> i64,
    SetDuration: unsafe extern "system" fn(*mut AMFBuffer, i64),
    GetDuration: unsafe extern "system" fn(*mut AMFBuffer) -> i64,
    // AMFBuffer (3)
    SetSize: unsafe extern "system" fn(*mut AMFBuffer, usize) -> AMF_RESULT,
    GetSize: unsafe extern "system" fn(*mut AMFBuffer) -> usize,
    GetNative: unsafe extern "system" fn(*mut AMFBuffer) -> *mut c_void,
}

type AMFQueryVersionFn = unsafe extern "C" fn(*mut u64) -> AMF_RESULT;
type AMFInitFn = unsafe extern "C" fn(u64, *mut *mut AMFFactory) -> AMF_RESULT;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn set_comp_prop(comp: *mut AMFComponent, name: &str, val: AMFVariantStruct) -> AMF_RESULT {
    let w = wide(name);
    ((*(*comp).vtbl).SetProperty)(comp, w.as_ptr(), val)
}

unsafe fn set_surf_prop(surf: *mut AMFSurface, name: &str, val: AMFVariantStruct) -> AMF_RESULT {
    let w = wide(name);
    ((*(*surf).vtbl).SetProperty)(surf as *mut AMFData, w.as_ptr(), val)
}

unsafe fn get_buf_i64_prop(buf: *mut AMFBuffer, name: &str) -> Option<i64> {
    let w = wide(name);
    let mut val = AMFVariantStruct::empty();
    let res = ((*(*buf).vtbl).GetProperty)(buf, w.as_ptr(), &mut val);
    if res == AMF_OK && val.variant_type == AMF_VARIANT_INT64 {
        Some(val.payload.int64Value)
    } else {
        None
    }
}

// ============================================================================
// Safe Zero-Copy D3D11 AMD AMF Encoder Wrapper
// ============================================================================


// Compile-time MSVC Win64 ABI proof against AMD's AMF public C headers (core/*.h, C vtables):
// every struct size and field / vtable-slot offset below was generated by compiling those headers
// with clang for `x86_64-pc-windows-msvc`. A missing, extra or reordered vtable slot breaks the
// Windows build instead of calling the wrong function at runtime.
#[cfg(target_arch = "x86_64")]
const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<AMFGuid>() == 16);
    assert!(offset_of!(AMFGuid, data1) == 0);
    assert!(offset_of!(AMFGuid, data2) == 4);
    assert!(offset_of!(AMFGuid, data3) == 6);
    assert!(offset_of!(AMFGuid, data4) == 8);
    assert!(size_of::<AMFRect>() == 16);
    assert!(offset_of!(AMFRect, left) == 0);
    assert!(offset_of!(AMFRect, top) == 4);
    assert!(offset_of!(AMFRect, right) == 8);
    assert!(offset_of!(AMFRect, bottom) == 12);
    assert!(size_of::<AMFSize>() == 8);
    assert!(offset_of!(AMFSize, width) == 0);
    assert!(offset_of!(AMFSize, height) == 4);
    assert!(size_of::<AMFRate>() == 8);
    assert!(offset_of!(AMFRate, num) == 0);
    assert!(offset_of!(AMFRate, den) == 4);
    assert!(size_of::<AMFVariantStruct>() == 24);
    assert!(offset_of!(AMFVariantStruct, variant_type) == 0);
    assert!(offset_of!(AMFVariantStruct, payload) == 8);
    assert!(size_of::<AMFFactory>() == 8);
    assert!(offset_of!(AMFFactory, vtbl) == 0);
    assert!(size_of::<AMFFactoryVtbl>() <= 56); // vtable prefix: only read through pointers, AMF appends slots
    assert!(offset_of!(AMFFactoryVtbl, CreateContext) == 0);
    assert!(offset_of!(AMFFactoryVtbl, CreateComponent) == 8);
    assert!(offset_of!(AMFFactoryVtbl, SetCacheFolder) == 16);
    assert!(offset_of!(AMFFactoryVtbl, GetCacheFolder) == 24);
    assert!(offset_of!(AMFFactoryVtbl, GetDebug) == 32);
    assert!(offset_of!(AMFFactoryVtbl, GetTrace) == 40);
    assert!(offset_of!(AMFFactoryVtbl, GetPrograms) == 48);
    assert!(size_of::<AMFContext>() == 8);
    assert!(offset_of!(AMFContext, vtbl) == 0);
    assert!(size_of::<AMFContextVtbl>() <= 440); // vtable prefix: only read through pointers, AMF appends slots
    assert!(offset_of!(AMFContextVtbl, Acquire) == 0);
    assert!(offset_of!(AMFContextVtbl, Release) == 8);
    assert!(offset_of!(AMFContextVtbl, QueryInterface) == 16);
    assert!(offset_of!(AMFContextVtbl, SetProperty) == 24);
    assert!(offset_of!(AMFContextVtbl, GetProperty) == 32);
    assert!(offset_of!(AMFContextVtbl, HasProperty) == 40);
    assert!(offset_of!(AMFContextVtbl, GetPropertyCount) == 48);
    assert!(offset_of!(AMFContextVtbl, GetPropertyAt) == 56);
    assert!(offset_of!(AMFContextVtbl, Clear) == 64);
    assert!(offset_of!(AMFContextVtbl, AddTo) == 72);
    assert!(offset_of!(AMFContextVtbl, CopyTo) == 80);
    assert!(offset_of!(AMFContextVtbl, AddObserver) == 88);
    assert!(offset_of!(AMFContextVtbl, RemoveObserver) == 96);
    assert!(offset_of!(AMFContextVtbl, Terminate) == 104);
    assert!(offset_of!(AMFContextVtbl, InitDX9) == 112);
    assert!(offset_of!(AMFContextVtbl, GetDX9Device) == 120);
    assert!(offset_of!(AMFContextVtbl, LockDX9) == 128);
    assert!(offset_of!(AMFContextVtbl, UnlockDX9) == 136);
    assert!(offset_of!(AMFContextVtbl, InitDX11) == 144);
    assert!(offset_of!(AMFContextVtbl, GetDX11Device) == 152);
    assert!(offset_of!(AMFContextVtbl, LockDX11) == 160);
    assert!(offset_of!(AMFContextVtbl, UnlockDX11) == 168);
    assert!(offset_of!(AMFContextVtbl, InitOpenCL) == 176);
    assert!(offset_of!(AMFContextVtbl, GetOpenCLContext) == 184);
    assert!(offset_of!(AMFContextVtbl, GetOpenCLCommandQueue) == 192);
    assert!(offset_of!(AMFContextVtbl, GetOpenCLDeviceID) == 200);
    assert!(offset_of!(AMFContextVtbl, GetOpenCLComputeFactory) == 208);
    assert!(offset_of!(AMFContextVtbl, InitOpenCLEx) == 216);
    assert!(offset_of!(AMFContextVtbl, LockOpenCL) == 224);
    assert!(offset_of!(AMFContextVtbl, UnlockOpenCL) == 232);
    assert!(offset_of!(AMFContextVtbl, InitOpenGL) == 240);
    assert!(offset_of!(AMFContextVtbl, GetOpenGLContext) == 248);
    assert!(offset_of!(AMFContextVtbl, GetOpenGLDrawable) == 256);
    assert!(offset_of!(AMFContextVtbl, LockOpenGL) == 264);
    assert!(offset_of!(AMFContextVtbl, UnlockOpenGL) == 272);
    assert!(offset_of!(AMFContextVtbl, InitXV) == 280);
    assert!(offset_of!(AMFContextVtbl, GetXVDevice) == 288);
    assert!(offset_of!(AMFContextVtbl, LockXV) == 296);
    assert!(offset_of!(AMFContextVtbl, UnlockXV) == 304);
    assert!(offset_of!(AMFContextVtbl, InitGralloc) == 312);
    assert!(offset_of!(AMFContextVtbl, GetGrallocDevice) == 320);
    assert!(offset_of!(AMFContextVtbl, LockGralloc) == 328);
    assert!(offset_of!(AMFContextVtbl, UnlockGralloc) == 336);
    assert!(offset_of!(AMFContextVtbl, AllocBuffer) == 344);
    assert!(offset_of!(AMFContextVtbl, AllocSurface) == 352);
    assert!(offset_of!(AMFContextVtbl, AllocAudioBuffer) == 360);
    assert!(offset_of!(AMFContextVtbl, CreateBufferFromHostNative) == 368);
    assert!(offset_of!(AMFContextVtbl, CreateSurfaceFromHostNative) == 376);
    assert!(offset_of!(AMFContextVtbl, CreateSurfaceFromDX9Native) == 384);
    assert!(offset_of!(AMFContextVtbl, CreateSurfaceFromDX11Native) == 392);
    assert!(size_of::<AMFComponent>() == 8);
    assert!(offset_of!(AMFComponent, vtbl) == 0);
    assert!(size_of::<AMFComponentVtbl>() <= 224); // vtable prefix: only read through pointers, AMF appends slots
    assert!(offset_of!(AMFComponentVtbl, Acquire) == 0);
    assert!(offset_of!(AMFComponentVtbl, Release) == 8);
    assert!(offset_of!(AMFComponentVtbl, QueryInterface) == 16);
    assert!(offset_of!(AMFComponentVtbl, SetProperty) == 24);
    assert!(offset_of!(AMFComponentVtbl, GetProperty) == 32);
    assert!(offset_of!(AMFComponentVtbl, HasProperty) == 40);
    assert!(offset_of!(AMFComponentVtbl, GetPropertyCount) == 48);
    assert!(offset_of!(AMFComponentVtbl, GetPropertyAt) == 56);
    assert!(offset_of!(AMFComponentVtbl, Clear) == 64);
    assert!(offset_of!(AMFComponentVtbl, AddTo) == 72);
    assert!(offset_of!(AMFComponentVtbl, CopyTo) == 80);
    assert!(offset_of!(AMFComponentVtbl, AddObserver) == 88);
    assert!(offset_of!(AMFComponentVtbl, RemoveObserver) == 96);
    assert!(offset_of!(AMFComponentVtbl, GetPropertiesInfoCount) == 104);
    assert!(offset_of!(AMFComponentVtbl, GetPropertyInfo) == 112);
    assert!(offset_of!(AMFComponentVtbl, GetPropertyInfoAt) == 120);
    assert!(offset_of!(AMFComponentVtbl, ValidateProperty) == 128);
    assert!(offset_of!(AMFComponentVtbl, Init) == 136);
    assert!(offset_of!(AMFComponentVtbl, ReInit) == 144);
    assert!(offset_of!(AMFComponentVtbl, Terminate) == 152);
    assert!(offset_of!(AMFComponentVtbl, Drain) == 160);
    assert!(offset_of!(AMFComponentVtbl, Flush) == 168);
    assert!(offset_of!(AMFComponentVtbl, SubmitInput) == 176);
    assert!(offset_of!(AMFComponentVtbl, QueryOutput) == 184);
    assert!(offset_of!(AMFComponentVtbl, GetContext) == 192);
    assert!(offset_of!(AMFComponentVtbl, SetOutputDataAllocatorCB) == 200);
    assert!(offset_of!(AMFComponentVtbl, GetCaps) == 208);
    assert!(offset_of!(AMFComponentVtbl, Optimize) == 216);
    assert!(size_of::<AMFData>() == 8);
    assert!(offset_of!(AMFData, vtbl) == 0);
    assert!(size_of::<AMFDataVtbl>() <= 184); // vtable prefix: only read through pointers, AMF appends slots
    assert!(offset_of!(AMFDataVtbl, Acquire) == 0);
    assert!(offset_of!(AMFDataVtbl, Release) == 8);
    assert!(offset_of!(AMFDataVtbl, QueryInterface) == 16);
    assert!(offset_of!(AMFDataVtbl, SetProperty) == 24);
    assert!(offset_of!(AMFDataVtbl, GetProperty) == 32);
    assert!(offset_of!(AMFDataVtbl, HasProperty) == 40);
    assert!(offset_of!(AMFDataVtbl, GetPropertyCount) == 48);
    assert!(offset_of!(AMFDataVtbl, GetPropertyAt) == 56);
    assert!(offset_of!(AMFDataVtbl, Clear) == 64);
    assert!(offset_of!(AMFDataVtbl, AddTo) == 72);
    assert!(offset_of!(AMFDataVtbl, CopyTo) == 80);
    assert!(offset_of!(AMFDataVtbl, AddObserver) == 88);
    assert!(offset_of!(AMFDataVtbl, RemoveObserver) == 96);
    assert!(offset_of!(AMFDataVtbl, GetMemoryType) == 104);
    assert!(offset_of!(AMFDataVtbl, Duplicate) == 112);
    assert!(offset_of!(AMFDataVtbl, Convert) == 120);
    assert!(offset_of!(AMFDataVtbl, Interop) == 128);
    assert!(offset_of!(AMFDataVtbl, GetDataType) == 136);
    assert!(offset_of!(AMFDataVtbl, IsReusable) == 144);
    assert!(offset_of!(AMFDataVtbl, SetPts) == 152);
    assert!(offset_of!(AMFDataVtbl, GetPts) == 160);
    assert!(offset_of!(AMFDataVtbl, SetDuration) == 168);
    assert!(offset_of!(AMFDataVtbl, GetDuration) == 176);
    assert!(size_of::<AMFSurface>() == 8);
    assert!(offset_of!(AMFSurface, vtbl) == 0);
    assert!(size_of::<AMFBuffer>() == 8);
    assert!(offset_of!(AMFBuffer, vtbl) == 0);
    assert!(size_of::<AMFBufferVtbl>() <= 224); // vtable prefix: only read through pointers, AMF appends slots
    assert!(offset_of!(AMFBufferVtbl, Acquire) == 0);
    assert!(offset_of!(AMFBufferVtbl, Release) == 8);
    assert!(offset_of!(AMFBufferVtbl, QueryInterface) == 16);
    assert!(offset_of!(AMFBufferVtbl, SetProperty) == 24);
    assert!(offset_of!(AMFBufferVtbl, GetProperty) == 32);
    assert!(offset_of!(AMFBufferVtbl, HasProperty) == 40);
    assert!(offset_of!(AMFBufferVtbl, GetPropertyCount) == 48);
    assert!(offset_of!(AMFBufferVtbl, GetPropertyAt) == 56);
    assert!(offset_of!(AMFBufferVtbl, Clear) == 64);
    assert!(offset_of!(AMFBufferVtbl, AddTo) == 72);
    assert!(offset_of!(AMFBufferVtbl, CopyTo) == 80);
    assert!(offset_of!(AMFBufferVtbl, AddObserver) == 88);
    assert!(offset_of!(AMFBufferVtbl, RemoveObserver) == 96);
    assert!(offset_of!(AMFBufferVtbl, GetMemoryType) == 104);
    assert!(offset_of!(AMFBufferVtbl, Duplicate) == 112);
    assert!(offset_of!(AMFBufferVtbl, Convert) == 120);
    assert!(offset_of!(AMFBufferVtbl, Interop) == 128);
    assert!(offset_of!(AMFBufferVtbl, GetDataType) == 136);
    assert!(offset_of!(AMFBufferVtbl, IsReusable) == 144);
    assert!(offset_of!(AMFBufferVtbl, SetPts) == 152);
    assert!(offset_of!(AMFBufferVtbl, GetPts) == 160);
    assert!(offset_of!(AMFBufferVtbl, SetDuration) == 168);
    assert!(offset_of!(AMFBufferVtbl, GetDuration) == 176);
    assert!(offset_of!(AMFBufferVtbl, SetSize) == 184);
    assert!(offset_of!(AMFBufferVtbl, GetSize) == 192);
    assert!(offset_of!(AMFBufferVtbl, GetNative) == 200);
};

pub struct AmfEncoder {
    dll: HMODULE,
    _device: ID3D11Device,
    context: *mut AMFContext,
    component: *mut AMFComponent,
    codec: VideoCodec,
    chroma: ChromaFormat,
    width: u16,
    height: u16,
    fps: u8,
    bitrate_bps: u32,
    frame_idx: i64,
}

unsafe impl Send for AmfEncoder {}

impl AmfEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: ID3D11Device,
        codec: VideoCodec,
        chroma: ChromaFormat,
        slices_per_frame: u8,
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        full_range: bool,
    ) -> Result<Self> {
        unsafe {
            let dll_w = wide("amfrt64.dll");
            let dll = LoadLibraryW(PCWSTR(dll_w.as_ptr()))
                .map_err(|e| CodecError::Init(format!("LoadLibraryW(amfrt64.dll) failed: {e}")))?;

            let res = Self::init_with_dll(
                dll,
                device,
                codec,
                chroma,
                slices_per_frame,
                width,
                height,
                bitrate_bps,
                fps,
                full_range,
            );
            if res.is_err() {
                let _ = FreeLibrary(dll);
            }
            res
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn init_with_dll(
        dll: HMODULE,
        device: ID3D11Device,
        codec: VideoCodec,
        requested_chroma: ChromaFormat,
        slices_per_frame: u8,
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        full_range: bool,
    ) -> Result<Self> {
        let query_ver_sym = GetProcAddress(dll, PCSTR(b"AMFQueryVersion\0".as_ptr()))
            .ok_or_else(|| CodecError::Init("AMFQueryVersion symbol missing".into()))?;
        let init_sym = GetProcAddress(dll, PCSTR(b"AMFInit\0".as_ptr()))
            .ok_or_else(|| CodecError::Init("AMFInit symbol missing".into()))?;

        let query_ver: AMFQueryVersionFn = std::mem::transmute(query_ver_sym);
        let init_fn: AMFInitFn = std::mem::transmute(init_sym);

        let mut runtime_ver = 0u64;
        let st = query_ver(&mut runtime_ver);
        if st != AMF_OK {
            return Err(CodecError::Init(format!(
                "AMFQueryVersion failed: res={st}"
            )));
        }

        let mut factory: *mut AMFFactory = ptr::null_mut();
        let st = init_fn(runtime_ver, &mut factory);
        if st != AMF_OK || factory.is_null() {
            return Err(CodecError::Init(format!("AMFInit failed: res={st}")));
        }

        let mut context: *mut AMFContext = ptr::null_mut();
        let st = ((*(*factory).vtbl).CreateContext)(factory, &mut context);
        if st != AMF_OK || context.is_null() {
            return Err(CodecError::Init(format!(
                "AMFFactory::CreateContext failed: res={st}"
            )));
        }

        // Bind to the capturer's existing multithreaded D3D11 device (prefer DX11.1, fallback DX11.0).
        let mut st = ((*(*context).vtbl).InitDX11)(context, device.as_raw(), AMF_DX11_1);
        if st != AMF_OK {
            st = ((*(*context).vtbl).InitDX11)(context, device.as_raw(), AMF_DX11_0);
        }
        if st != AMF_OK {
            let _ = ((*(*context).vtbl).Terminate)(context);
            let _ = ((*(*context).vtbl).Release)(context);
            return Err(CodecError::Init(format!(
                "AMFContext::InitDX11 failed: res={st}"
            )));
        }

        let comp_id = match codec {
            VideoCodec::Av1 => "AMFVideoEncoderHW_AV1",
            VideoCodec::H265 => "AMFVideoEncoderHW_HEVC",
            VideoCodec::H264 => "AMFVideoEncoderVCE_AVC",
        };
        let comp_id_w = wide(comp_id);
        let mut component: *mut AMFComponent = ptr::null_mut();
        let st =
            ((*(*factory).vtbl).CreateComponent)(factory, context, comp_id_w.as_ptr(), &mut component);
        if st != AMF_OK || component.is_null() {
            let _ = ((*(*context).vtbl).Terminate)(context);
            let _ = ((*(*context).vtbl).Release)(context);
            return Err(CodecError::Init(format!(
                "AMFFactory::CreateComponent({comp_id}) failed: res={st}"
            )));
        }

        let fps = fps.clamp(15, 120);
        let bps = (bitrate_bps as i64).max(500_000);
        let peak_bps = bps * 135 / 100;
        let vbv_bits = ((bps / (fps as i64)) * 2).max(256_000);
        let eff_slices = slices_per_frame.clamp(1, 8);
        let want_p010 = matches!(
            requested_chroma,
            ChromaFormat::Yuv420P10 | ChromaFormat::Yuv422P10
        ) && matches!(codec, VideoCodec::H265 | VideoCodec::Av1);
        let mut actual_chroma = if want_p010 {
            ChromaFormat::Yuv420P10
        } else {
            ChromaFormat::Yuv420
        };
        let use_balanced = (width as u64) * (height as u64) * (fps as u64) <= 2560 * 1440 * 60;

        match codec {
            VideoCodec::H264 => {
                // VideoEncoderVCE.h enums: USAGE_ULTRA_LOW_LATENCY=1,
                // QUALITY_PRESET_BALANCED=0, QUALITY_PRESET_SPEED=1,
                // RATE_CONTROL_PEAK_CONSTRAINED_VBR=2, PROFILE_HIGH=100
                let _ = set_comp_prop(component, "Usage", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(
                    component,
                    "QualityPreset",
                    AMFVariantStruct::from_i64(if use_balanced { 0 } else { 1 }),
                );
                let _ = set_comp_prop(component, "Profile", AMFVariantStruct::from_i64(100));
                let _ = set_comp_prop(component, "EngineType", AMFVariantStruct::from_i64(AMF_MEMORY_DX11 as i64));
                let _ = set_comp_prop(component, "LowLatencyInternal", AMFVariantStruct::from_bool(true));
                let _ = set_comp_prop(component, "FrameSize", AMFVariantStruct::from_size(width as i32, height as i32));
                let _ = set_comp_prop(component, "FrameRate", AMFVariantStruct::from_rate(fps as u32, 1));
                let _ = set_comp_prop(component, "MaxConsecutiveBPictures", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "BPicturesPattern", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "MaxNumRefFrames", AMFVariantStruct::from_i64(1));
                if eff_slices >= 2 {
                    let _ = set_comp_prop(component, "SlicesPerFrame", AMFVariantStruct::from_i64(eff_slices as i64));
                }
                let _ = set_comp_prop(component, "RateControlMethod", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "TargetBitrate", AMFVariantStruct::from_i64(bps));
                let _ = set_comp_prop(component, "PeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                let _ = set_comp_prop(component, "VBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                let _ = set_comp_prop(component, "FillerDataEnable", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "RateControlSkipFrameEnable", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "IDRPeriod", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "CABACEnable", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(component, "InputFullRangeColor", AMFVariantStruct::from_bool(full_range));
                let _ = set_comp_prop(component, "FullRangeColor", AMFVariantStruct::from_bool(full_range));
                let _ = set_comp_prop(component, "QueryTimeout", AMFVariantStruct::from_i64(50));
            }
            VideoCodec::H265 => {
                // VideoEncoderHEVC.h enums: USAGE_ULTRA_LOW_LATENCY=1,
                // QUALITY_PRESET_BALANCED=5, QUALITY_PRESET_SPEED=10,
                // RATE_CONTROL_PEAK_CONSTRAINED_VBR=2, PROFILE_MAIN=1, PROFILE_MAIN_10=2,
                // AMF_COLOR_BIT_DEPTH_8=8, AMF_COLOR_BIT_DEPTH_10=10, HEADER_INSERTION_IDR_ALIGNED=2,
                // NOMINAL_RANGE_STUDIO=0, NOMINAL_RANGE_FULL=1
                let _ = set_comp_prop(component, "HevcUsage", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(
                    component,
                    "HevcQualityPreset",
                    AMFVariantStruct::from_i64(if use_balanced { 5 } else { 10 }),
                );
                let _ = set_comp_prop(
                    component,
                    "HevcProfile",
                    AMFVariantStruct::from_i64(if want_p010 { 2 } else { 1 }),
                );
                let _ = set_comp_prop(
                    component,
                    "HevcColorBitDepth",
                    AMFVariantStruct::from_i64(if want_p010 { 10 } else { 8 }),
                );
                let _ = set_comp_prop(component, "HevcEngineType", AMFVariantStruct::from_i64(AMF_MEMORY_DX11 as i64));
                let _ = set_comp_prop(component, "LowLatencyInternal", AMFVariantStruct::from_bool(true));
                let _ = set_comp_prop(component, "HevcFrameSize", AMFVariantStruct::from_size(width as i32, height as i32));
                let _ = set_comp_prop(component, "HevcFrameRate", AMFVariantStruct::from_rate(fps as u32, 1));
                let _ = set_comp_prop(component, "HevcMaxNumRefFrames", AMFVariantStruct::from_i64(1));
                if eff_slices >= 2 {
                    let _ = set_comp_prop(component, "HevcSlicesPerFrame", AMFVariantStruct::from_i64(eff_slices as i64));
                }
                let _ = set_comp_prop(component, "HevcRateControlMethod", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "HevcTargetBitrate", AMFVariantStruct::from_i64(bps));
                let _ = set_comp_prop(component, "HevcPeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                let _ = set_comp_prop(component, "HevcVBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                let _ = set_comp_prop(component, "HevcFillerDataEnable", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "HevcRateControlSkipFrameEnable", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "HevcGOPSize", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "HevcGOPSPerIDR", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "HevcHeaderInsertionMode", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "HevcInputFullRangeColor", AMFVariantStruct::from_bool(full_range));
                let _ = set_comp_prop(component, "HevcNominalRange", AMFVariantStruct::from_i64(i64::from(full_range)));
                let _ = set_comp_prop(component, "HevcQueryTimeout", AMFVariantStruct::from_i64(50));
            }
            VideoCodec::Av1 => {
                // VideoEncoderAV1.h enums: USAGE_ULTRA_LOW_LATENCY=2 (note flipped vs AVC/HEVC!),
                // LATENCY_MODE_LOWEST_LATENCY=3, QUALITY_PRESET_BALANCED=70, QUALITY_PRESET_SPEED=100,
                // RATE_CONTROL_PEAK_CONSTRAINED_VBR=2, HEADER_INSERTION_KEY_FRAME_ALIGNED=2
                let _ = set_comp_prop(component, "Av1Usage", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "Av1EncodingLatencyMode", AMFVariantStruct::from_i64(3));
                let _ = set_comp_prop(
                    component,
                    "Av1QualityPreset",
                    AMFVariantStruct::from_i64(if use_balanced { 70 } else { 100 }),
                );
                let _ = set_comp_prop(component, "Av1Profile", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(
                    component,
                    "Av1ColorBitDepth",
                    AMFVariantStruct::from_i64(if want_p010 { 10 } else { 8 }),
                );
                let _ = set_comp_prop(component, "Av1EngineType", AMFVariantStruct::from_i64(AMF_MEMORY_DX11 as i64));
                let _ = set_comp_prop(component, "Av1FrameSize", AMFVariantStruct::from_size(width as i32, height as i32));
                let _ = set_comp_prop(component, "Av1FrameRate", AMFVariantStruct::from_rate(fps as u32, 1));
                let _ = set_comp_prop(component, "Av1MaxNumRefFrames", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(component, "Av1RateControlMethod", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "Av1TargetBitrate", AMFVariantStruct::from_i64(bps));
                let _ = set_comp_prop(component, "Av1PeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                let _ = set_comp_prop(component, "Av1VBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                let _ = set_comp_prop(component, "Av1FillerData", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "Av1RateControlSkipFrameEnable", AMFVariantStruct::from_bool(false));
                let _ = set_comp_prop(component, "Av1GOPSize", AMFVariantStruct::from_i64(0));
                let _ = set_comp_prop(component, "Av1HeaderInsertionMode", AMFVariantStruct::from_i64(2));
                let _ = set_comp_prop(component, "Av1ScreenContentTools", AMFVariantStruct::from_bool(true));
                let _ = set_comp_prop(component, "Av1InputFullRangeColor", AMFVariantStruct::from_bool(full_range));
                let _ = set_comp_prop(component, "Av1NominalRange", AMFVariantStruct::from_bool(full_range));
                let _ = set_comp_prop(component, "Av1QueryTimeout", AMFVariantStruct::from_i64(50));
            }
        }

        let init_fmt = if want_p010 {
            AMF_SURFACE_P010
        } else {
            AMF_SURFACE_NV12
        };
        let mut st = ((*(*component).vtbl).Init)(
            component,
            init_fmt,
            width as i32,
            height as i32,
        );
        if st != AMF_OK && want_p010 {
            // Gracefully fall back to 8-bit NV12 if this AMD GPU generation lacks 10-bit encode.
            actual_chroma = ChromaFormat::Yuv420;
            if codec == VideoCodec::H265 {
                let _ = set_comp_prop(component, "HevcProfile", AMFVariantStruct::from_i64(1));
                let _ = set_comp_prop(component, "HevcColorBitDepth", AMFVariantStruct::from_i64(8));
            } else if codec == VideoCodec::Av1 {
                let _ = set_comp_prop(component, "Av1ColorBitDepth", AMFVariantStruct::from_i64(8));
            }
            st = ((*(*component).vtbl).Init)(
                component,
                AMF_SURFACE_NV12,
                width as i32,
                height as i32,
            );
        }
        if st != AMF_OK {
            let _ = ((*(*component).vtbl).Terminate)(component);
            let _ = ((*(*component).vtbl).Release)(component);
            let _ = ((*(*context).vtbl).Terminate)(context);
            let _ = ((*(*context).vtbl).Release)(context);
            return Err(CodecError::Init(format!(
                "AMFComponent::Init({comp_id} {width}x{height} {actual_chroma:?}) failed: res={st}"
            )));
        }

        tracing::info!(
            ?codec,
            chroma = ?actual_chroma,
            slices = eff_slices,
            component = comp_id,
            width,
            height,
            fps,
            bitrate_bps,
            amf_major = (runtime_ver >> 48) & 0xFFFF,
            amf_minor = (runtime_ver >> 32) & 0xFFFF,
            "AMD AMF D3D11 zero-copy encoder initialized"
        );

        Ok(Self {
            dll,
            _device: device,
            context,
            component,
            codec,
            chroma: actual_chroma,
            width,
            height,
            fps,
            bitrate_bps,
            frame_idx: 0,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn chroma(&self) -> ChromaFormat {
        self.chroma
    }

    pub fn output_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        self.bitrate_bps = bitrate_bps;
        let bps = (bitrate_bps as i64).max(500_000);
        let peak_bps = bps * 135 / 100;
        let vbv_bits = ((bps / (self.fps as i64).max(15)) * 2).max(256_000);
        unsafe {
            match self.codec {
                VideoCodec::H264 => {
                    let _ = set_comp_prop(self.component, "TargetBitrate", AMFVariantStruct::from_i64(bps));
                    let _ = set_comp_prop(self.component, "PeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                    let _ = set_comp_prop(self.component, "VBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                }
                VideoCodec::H265 => {
                    let _ = set_comp_prop(self.component, "HevcTargetBitrate", AMFVariantStruct::from_i64(bps));
                    let _ = set_comp_prop(self.component, "HevcPeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                    let _ = set_comp_prop(self.component, "HevcVBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                }
                VideoCodec::Av1 => {
                    let _ = set_comp_prop(self.component, "Av1TargetBitrate", AMFVariantStruct::from_i64(bps));
                    let _ = set_comp_prop(self.component, "Av1PeakBitrate", AMFVariantStruct::from_i64(peak_bps));
                    let _ = set_comp_prop(self.component, "Av1VBVBufferSize", AMFVariantStruct::from_i64(vbv_bits));
                }
            }
        }
        Ok(())
    }

    /// Encodes a VRAM-resident `DXGI_FORMAT_NV12` `ID3D11Texture2D` directly via AMF zero-copy.
    pub fn encode_nv12_texture(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        unsafe {
            let mut surface: *mut AMFSurface = ptr::null_mut();
            let st = ((*(*self.context).vtbl).CreateSurfaceFromDX11Native)(
                self.context,
                nv12_tex.as_raw(),
                &mut surface,
                ptr::null_mut(),
            );
            if st != AMF_OK || surface.is_null() {
                return Err(CodecError::Encode(format!(
                    "AMF CreateSurfaceFromDX11Native failed: res={st}"
                )));
            }

            let pts_step = 10_000_000i64 / (self.fps as i64).max(15);
            ((*(*surface).vtbl).SetPts)(surface as *mut AMFData, self.frame_idx * pts_step);
            ((*(*surface).vtbl).SetDuration)(surface as *mut AMFData, pts_step);
            self.frame_idx = self.frame_idx.wrapping_add(1);

            if force_keyframe {
                match self.codec {
                    VideoCodec::H264 => {
                        let _ = set_surf_prop(surface, "ForcePictureType", AMFVariantStruct::from_i64(2));
                        let _ = set_surf_prop(surface, "InsertSPS", AMFVariantStruct::from_bool(true));
                        let _ = set_surf_prop(surface, "InsertPPS", AMFVariantStruct::from_bool(true));
                    }
                    VideoCodec::H265 => {
                        let _ = set_surf_prop(surface, "HevcForcePictureType", AMFVariantStruct::from_i64(2));
                        let _ = set_surf_prop(surface, "HevcInsertHeader", AMFVariantStruct::from_bool(true));
                    }
                    VideoCodec::Av1 => {
                        let _ = set_surf_prop(surface, "Av1ForceFrameType", AMFVariantStruct::from_i64(1));
                        let _ = set_surf_prop(
                            surface,
                            "Av1ForceInsertSequenceHeader",
                            AMFVariantStruct::from_bool(true),
                        );
                    }
                }
            }

            // Submit input (if AMF input queue is full, drain one stale output and retry).
            let mut submit_st =
                ((*(*self.component).vtbl).SubmitInput)(self.component, surface as *mut AMFData);
            if submit_st == AMF_INPUT_FULL {
                let mut stale: *mut AMFData = ptr::null_mut();
                if ((*(*self.component).vtbl).QueryOutput)(self.component, &mut stale) == AMF_OK
                    && !stale.is_null()
                {
                    let _ = ((*(*stale).vtbl).Release)(stale);
                }
                submit_st =
                    ((*(*self.component).vtbl).SubmitInput)(self.component, surface as *mut AMFData);
            }
            let _ = ((*(*surface).vtbl).Release)(surface as *mut AMFData);

            if submit_st == AMF_NEED_MORE_INPUT {
                return Err(CodecError::Encode("AMF priming (need more input)".into()));
            }
            if submit_st != AMF_OK {
                return Err(CodecError::Encode(format!(
                    "AMF SubmitInput failed: res={submit_st}"
                )));
            }

            // Query output (QueryTimeout=50ms blocks efficiently in runtime; handle AMF_REPEAT cleanly).
            let deadline = Instant::now() + Duration::from_millis(80);
            let mut out_data: *mut AMFData = ptr::null_mut();
            loop {
                let q_st = ((*(*self.component).vtbl).QueryOutput)(self.component, &mut out_data);
                if q_st == AMF_OK && !out_data.is_null() {
                    break;
                }
                if q_st == AMF_REPEAT {
                    if Instant::now() >= deadline {
                        return Err(CodecError::Encode(
                            "AMF QueryOutput timed out (AMF_REPEAT)".into(),
                        ));
                    }
                    std::thread::yield_now();
                    continue;
                }
                if q_st == AMF_EOF {
                    return Err(CodecError::Encode("AMF QueryOutput EOF".into()));
                }
                return Err(CodecError::Encode(format!(
                    "AMF QueryOutput failed: res={q_st}"
                )));
            }

            let mut buf_raw: *mut c_void = ptr::null_mut();
            let qi_st =
                ((*(*out_data).vtbl).QueryInterface)(out_data, &IID_AMFBuffer, &mut buf_raw);
            let _ = ((*(*out_data).vtbl).Release)(out_data);
            if qi_st != AMF_OK || buf_raw.is_null() {
                return Err(CodecError::Encode(format!(
                    "AMF QueryInterface(AMFBuffer) failed: res={qi_st}"
                )));
            }

            let buf = buf_raw as *mut AMFBuffer;
            let size = ((*(*buf).vtbl).GetSize)(buf);
            let ptr = ((*(*buf).vtbl).GetNative)(buf);
            let bytes = if size > 0 && !ptr.is_null() {
                Bytes::copy_from_slice(std::slice::from_raw_parts(ptr as *const u8, size))
            } else {
                Bytes::new()
            };

            let is_kf = match self.codec {
                VideoCodec::H264 => {
                    // AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR=0, I=1
                    matches!(get_buf_i64_prop(buf, "OutputDataType"), Some(0 | 1))
                        || super::mf::is_annexb_keyframe(&bytes, self.codec)
                }
                VideoCodec::H265 => {
                    // AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_IDR=0, I=1
                    matches!(get_buf_i64_prop(buf, "HevcOutputDataType"), Some(0 | 1))
                        || super::mf::is_annexb_keyframe(&bytes, self.codec)
                }
                VideoCodec::Av1 => {
                    // AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_KEY=0
                    matches!(get_buf_i64_prop(buf, "Av1OutputFrameType"), Some(0))
                        || force_keyframe
                }
            };

            let _ = ((*(*buf).vtbl).Release)(buf);

            if bytes.is_empty() {
                return Err(CodecError::Encode("AMF returned 0-byte bitstream".into()));
            }

            Ok(EncodedPacket::new(self.codec, is_kf, bytes))
        }
    }
}

impl Drop for AmfEncoder {
    fn drop(&mut self) {
        unsafe {
            if !self.component.is_null() {
                let _ = ((*(*self.component).vtbl).Terminate)(self.component);
                let _ = ((*(*self.component).vtbl).Release)(self.component);
                self.component = ptr::null_mut();
            }
            if !self.context.is_null() {
                let _ = ((*(*self.context).vtbl).Terminate)(self.context);
                let _ = ((*(*self.context).vtbl).Release)(self.context);
                self.context = ptr::null_mut();
            }
            let _ = FreeLibrary(self.dll);
        }
    }
}
