//! Native NVIDIA NVENC API 12.1 DirectX 11 zero-copy hardware encoder.
//!
//! Dynamically loads `nvEncodeAPI64.dll` at runtime (zero external SDK build dependencies) and
//! encodes VRAM-resident `DXGI_FORMAT_NV12` `ID3D11Texture2D` surfaces directly via
//! `NV_ENC_DEVICE_TYPE_DIRECTX` with Ultra-Low-Latency preset P1, 0 B-frames, inline SPS/PPS or
//! AV1 sequence headers, and Intra Refresh.
//!
//! All `#[repr(C)]` struct layouts match `nvEncodeAPI.h` (NVENC API 12.1) and are verified at
//! compile time on `x86_64` via `const` size/alignment assertions.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::mem::size_of;
use std::ptr;

use bytes::Bytes;
use velodesk_protocol::{ChromaFormat, VideoCodec};
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::{CodecError, EncodeRequest, EncodedPacket, Result};

// ============================================================================
// NVENC API 12.1 C ABI (verified against nvEncodeAPI.h n12.1.14.1 on Win64)
// ============================================================================

const NVENCAPI_MAJOR_VERSION: u32 = 12;
const NVENCAPI_MINOR_VERSION: u32 = 1;
const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
const VERSION_HIGH_BIT: u32 = 1 << 31;
const NVENC_INFINITE_GOPLENGTH: u32 = 0xFFFF_FFFF;
const MAX_NUM_CLOCK_TS: usize = 3;

const fn struct_version(rev: u32) -> u32 {
    NVENCAPI_VERSION | (rev << 16) | (0x7 << 28)
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct GUID {
    Data1: u32,
    Data2: u16,
    Data3: u16,
    Data4: [u8; 8],
}

const NV_ENC_CODEC_H264_GUID: GUID = GUID {
    Data1: 0x6bc82762,
    Data2: 0x4e63,
    Data3: 0x4ca4,
    Data4: [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf],
};
const NV_ENC_CODEC_HEVC_GUID: GUID = GUID {
    Data1: 0x790cdc88,
    Data2: 0x4522,
    Data3: 0x4d7b,
    Data4: [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03],
};
const NV_ENC_CODEC_AV1_GUID: GUID = GUID {
    Data1: 0x0a352289,
    Data2: 0x0aa7,
    Data3: 0x4759,
    Data4: [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54],
};
const NV_ENC_H264_PROFILE_HIGH_GUID: GUID = GUID {
    Data1: 0xe7cbc309,
    Data2: 0x4f7a,
    Data3: 0x4b89,
    Data4: [0xaf, 0x2a, 0xd5, 0x37, 0xc9, 0x2b, 0xe3, 0x10],
};
const NV_ENC_H264_PROFILE_HIGH_444_GUID: GUID = GUID {
    Data1: 0x7ac663cb,
    Data2: 0xa598,
    Data3: 0x4960,
    Data4: [0xb8, 0x44, 0x33, 0x9b, 0x26, 0x1a, 0x7d, 0x52],
};
const NV_ENC_HEVC_PROFILE_MAIN_GUID: GUID = GUID {
    Data1: 0xb514c39a,
    Data2: 0xb55b,
    Data3: 0x40fa,
    Data4: [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec],
};
const NV_ENC_HEVC_PROFILE_MAIN10_GUID: GUID = GUID {
    Data1: 0xfa4d2b6c,
    Data2: 0x3a5b,
    Data3: 0x411a,
    Data4: [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5],
};
const NV_ENC_HEVC_PROFILE_FREXT_GUID: GUID = GUID {
    Data1: 0x51ec32b5,
    Data2: 0x1b4c,
    Data3: 0x453c,
    Data4: [0x9c, 0xbd, 0xb6, 0x16, 0xbd, 0x62, 0x13, 0x41],
};
const NV_ENC_AV1_PROFILE_MAIN_GUID: GUID = GUID {
    Data1: 0x5f2a39f5,
    Data2: 0xf14e,
    Data3: 0x4f95,
    Data4: [0x9a, 0x9e, 0xb7, 0x6d, 0x56, 0x8f, 0xcf, 0x97],
};
const NV_ENC_PRESET_P1_GUID: GUID = GUID {
    Data1: 0xfc0a8d3e,
    Data2: 0x45f8,
    Data3: 0x4cf8,
    Data4: [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf],
};
const NV_ENC_PRESET_P2_GUID: GUID = GUID {
    Data1: 0xf581cfb8,
    Data2: 0x88d6,
    Data3: 0x4381,
    Data4: [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab],
};
const NV_ENC_PRESET_P3_GUID: GUID = GUID {
    Data1: 0x36850110,
    Data2: 0x3a07,
    Data3: 0x441f,
    Data4: [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6],
};

type NVENCSTATUS = u32;
const NV_ENC_SUCCESS: NVENCSTATUS = 0;

const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0x0;
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0x0;
const NV_ENC_INPUT_IMAGE: u32 = 0x0;
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x0000_0001;
const NV_ENC_BUFFER_FORMAT_YUV420_10BIT: u32 = 0x0001_0000;
const NV_ENC_BUFFER_FORMAT_ARGB: u32 = 0x0100_0000;
const NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME: u32 = 0x01;
const NV_ENC_PARAMS_RC_VBR: u32 = 0x1;
const NV_ENC_MULTI_PASS_DISABLED: u32 = 0x0;
const NV_ENC_TWO_PASS_QUARTER_RESOLUTION: u32 = 0x1;
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0x01;
const NV_ENC_PIC_TYPE_IDR: u32 = 0x03;
const NV_ENC_PIC_TYPE_I: u32 = 0x02;
const NV_ENC_PIC_TYPE_UNKNOWN: u32 = 0xFF;
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
const NV_ENC_PIC_FLAG_OUTPUT_SPSPPS: u32 = 0x4;
const NV_ENC_H264_ENTROPY_CODING_MODE_CABAC: u32 = 0x1;
const NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED: u32 = 5;
const NV_ENC_VUI_COLOR_PRIMARIES_BT709: u32 = 1;
const NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709: u32 = 1;
const NV_ENC_VUI_MATRIX_COEFFS_BT709: u32 = 1;
const NV_ENC_CAPS_SUPPORT_INTRA_REFRESH: u32 = 25;
const NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE: u32 = 20;
const NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION: u32 = 28;
const NV_ENC_CAPS_SUPPORT_YUV444_ENCODE: u32 = 33;
const NV_ENC_CAPS_SUPPORT_10BIT_ENCODE: u32 = 39;
const NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH: u32 = 50;

#[inline]
const fn set_bits(unit: u32, shift: u32, width: u32, val: u32) -> u32 {
    let mask = (u32::MAX >> (32 - width)) << shift;
    (unit & !mask) | ((val << shift) & mask)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CAPS_PARAM {
    version: u32,
    capsToQuery: u32,
    reserved: [u32; 62],
}
const NV_ENC_CAPS_PARAM_VER: u32 = struct_version(1);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    version: u32,
    size: u32,
    memoryHeap: u32,
    reserved: u32,
    bitstreamBuffer: *mut c_void,
    bitstreamBufferPtr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_QP {
    qpInterP: u32,
    qpInterB: u32,
    qpIntra: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_RC_PARAMS {
    version: u32,
    rateControlMode: u32,
    constQP: NV_ENC_QP,
    averageBitRate: u32,
    maxBitRate: u32,
    vbvBufferSize: u32,
    vbvInitialDelay: u32,
    bitfields: u32,
    minQP: NV_ENC_QP,
    maxQP: NV_ENC_QP,
    initialRCQP: NV_ENC_QP,
    temporallayerIdxMask: u32,
    temporalLayerQP: [u8; 8],
    targetQuality: u8,
    targetQualityLSB: u8,
    lookaheadDepth: u16,
    lowDelayKeyFrameScale: u8,
    yDcQPIndexOffset: i8,
    uDcQPIndexOffset: i8,
    vDcQPIndexOffset: i8,
    qpMapMode: u32,
    multiPass: u32,
    alphaLayerBitrateRatio: u32,
    cbQPIndexOffset: i8,
    crQPIndexOffset: i8,
    reserved2: u16,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CLOCK_TIMESTAMP_SET {
    bitfields: u32,
    timeOffset: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_TIME_CODE {
    displayPicStruct: u32,
    clockTimestamp: [NV_ENC_CLOCK_TIMESTAMP_SET; MAX_NUM_CLOCK_TS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    overscanInfoPresentFlag: u32,
    overscanInfo: u32,
    videoSignalTypePresentFlag: u32,
    videoFormat: u32,
    videoFullRangeFlag: u32,
    colourDescriptionPresentFlag: u32,
    colourPrimaries: u32,
    transferCharacteristics: u32,
    colourMatrix: u32,
    chromaSampleLocationFlag: u32,
    chromaSampleLocationTop: u32,
    chromaSampleLocationBot: u32,
    bitstreamRestrictionFlag: u32,
    timingInfoPresentFlag: u32,
    numUnitInTicks: u32,
    timeScale: u32,
    reserved: [u32; 12],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE {
    bitfields: u32,
    reserved1: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_H264 {
    bitfields: u32,
    level: u32,
    idrPeriod: u32,
    separateColourPlaneFlag: u32,
    disableDeblockingFilterIDC: u32,
    numTemporalLayers: u32,
    spsId: u32,
    ppsId: u32,
    adaptiveTransformMode: u32,
    fmoMode: u32,
    bdirectMode: u32,
    entropyCodingMode: u32,
    stereoMode: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFrames: u32,
    sliceMode: u32,
    sliceModeData: u32,
    h264VUIParameters: NV_ENC_CONFIG_H264_VUI_PARAMETERS,
    ltrNumFrames: u32,
    ltrTrustMode: u32,
    chromaFormatIDC: u32,
    maxTemporalLayers: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    reserved1: [u32; 267],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_HEVC {
    level: u32,
    tier: u32,
    minCUSize: u32,
    maxCUSize: u32,
    bitfields: u32,
    idrPeriod: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFramesInDPB: u32,
    ltrNumFrames: u32,
    vpsId: u32,
    spsId: u32,
    ppsId: u32,
    sliceMode: u32,
    sliceModeData: u32,
    maxTemporalLayersMinus1: u32,
    hevcVUIParameters: NV_ENC_CONFIG_H264_VUI_PARAMETERS,
    ltrTrustMode: u32,
    useBFramesAsRef: u32,
    numRefL0: u32,
    numRefL1: u32,
    reserved1: [u32; 214],
    reserved2: [*mut c_void; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG_AV1 {
    level: u32,
    tier: u32,
    minPartSize: u32,
    maxPartSize: u32,
    bitfields: u32,
    idrPeriod: u32,
    intraRefreshPeriod: u32,
    intraRefreshCnt: u32,
    maxNumRefFramesInDPB: u32,
    numTileColumns: u32,
    numTileRows: u32,
    tileWidths: *mut u32,
    tileHeights: *mut u32,
    maxTemporalLayersMinus1: u32,
    colorPrimaries: u32,
    transferCharacteristics: u32,
    matrixCoefficients: u32,
    colorRange: u32,
    chromaSamplePosition: u32,
    useBFramesAsRef: u32,
    filmGrainParams: *mut c_void,
    numFwdRefs: u32,
    numBwdRefs: u32,
    reserved1: [u32; 235],
    reserved2: [*mut c_void; 62],
}

#[repr(C)]
#[derive(Clone, Copy)]
union NV_ENC_CODEC_CONFIG {
    h264Config: NV_ENC_CONFIG_H264,
    hevcConfig: NV_ENC_CONFIG_HEVC,
    av1Config: NV_ENC_CONFIG_AV1,
    reserved: [u32; 320],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_CONFIG {
    version: u32,
    profileGUID: GUID,
    gopLength: u32,
    frameIntervalP: i32,
    monoChromeEncoding: u32,
    frameFieldMode: u32,
    mvPrecision: u32,
    rcParams: NV_ENC_RC_PARAMS,
    encodeCodecConfig: NV_ENC_CODEC_CONFIG,
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}
const NV_ENC_CONFIG_VER: u32 = struct_version(8) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_INITIALIZE_PARAMS {
    version: u32,
    encodeGUID: GUID,
    presetGUID: GUID,
    encodeWidth: u32,
    encodeHeight: u32,
    darWidth: u32,
    darHeight: u32,
    frameRateNum: u32,
    frameRateDen: u32,
    enableEncodeAsync: u32,
    enablePTD: u32,
    bitfields: u32,
    privDataSize: u32,
    privData: *mut c_void,
    encodeConfig: *mut NV_ENC_CONFIG,
    maxEncodeWidth: u32,
    maxEncodeHeight: u32,
    maxMEHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    tuningInfo: u32,
    bufferFormat: u32,
    numStateBuffers: u32,
    outputStatsLevel: u32,
    reserved: [u32; 285],
    reserved2: [*mut c_void; 64],
}
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = struct_version(6) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_RECONFIGURE_PARAMS {
    version: u32,
    reInitEncodeParams: NV_ENC_INITIALIZE_PARAMS,
    bitfields: u32,
}
const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = struct_version(1) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PRESET_CONFIG {
    version: u32,
    presetCfg: NV_ENC_CONFIG,
    reserved1: [u32; 255],
    reserved2: [*mut c_void; 64],
}
const NV_ENC_PRESET_CONFIG_VER: u32 = struct_version(4) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PIC_PARAMS_MVC {
    version: u32,
    viewID: u32,
    temporalID: u32,
    priorityID: u32,
    reserved1: [u32; 12],
    reserved2: [*mut c_void; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
union NV_ENC_PIC_PARAMS_H264_EXT {
    mvcPicParams: NV_ENC_PIC_PARAMS_MVC,
    reserved1: [u32; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PIC_PARAMS_H264 {
    displayPOCSyntax: u32,
    reserved3: u32,
    refPicFlag: u32,
    colourPlaneId: u32,
    forceIntraRefreshWithFrameCnt: u32,
    bitfields: u32,
    sliceTypeData: *mut u8,
    sliceTypeArrayCnt: u32,
    seiPayloadArrayCnt: u32,
    seiPayloadArray: *mut c_void,
    sliceMode: u32,
    sliceModeData: u32,
    ltrMarkFrameIdx: u32,
    ltrUseFrameBitmap: u32,
    ltrUsageMode: u32,
    forceIntraSliceCount: u32,
    forceIntraSliceIdx: *mut u32,
    h264ExtPicParams: NV_ENC_PIC_PARAMS_H264_EXT,
    timeCode: NV_ENC_TIME_CODE,
    reserved: [u32; 203],
    reserved2: [*mut c_void; 61],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PIC_PARAMS_HEVC {
    displayPOCSyntax: u32,
    refPicFlag: u32,
    temporalId: u32,
    forceIntraRefreshWithFrameCnt: u32,
    bitfields: u32,
    sliceTypeData: *mut u8,
    sliceTypeArrayCnt: u32,
    sliceMode: u32,
    sliceModeData: u32,
    ltrMarkFrameIdx: u32,
    ltrUseFrameBitmap: u32,
    ltrUsageMode: u32,
    seiPayloadArrayCnt: u32,
    reserved: u32,
    seiPayloadArray: *mut c_void,
    timeCode: NV_ENC_TIME_CODE,
    reserved2: [u32; 237],
    reserved3: [*mut c_void; 61],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PIC_PARAMS_AV1 {
    displayPOCSyntax: u32,
    refPicFlag: u32,
    temporalId: u32,
    forceIntraRefreshWithFrameCnt: u32,
    bitfields: u32,
    numTileColumns: u32,
    numTileRows: u32,
    tileWidths: *mut u32,
    tileHeights: *mut u32,
    obuPayloadArrayCnt: u32,
    reserved: u32,
    obuPayloadArray: *mut c_void,
    filmGrainParams: *mut c_void,
    reserved2: [u32; 247],
    reserved3: [*mut c_void; 61],
}

#[repr(C)]
#[derive(Clone, Copy)]
union NV_ENC_CODEC_PIC_PARAMS {
    h264PicParams: NV_ENC_PIC_PARAMS_H264,
    hevcPicParams: NV_ENC_PIC_PARAMS_HEVC,
    av1PicParams: NV_ENC_PIC_PARAMS_AV1,
    reserved: [u32; 256],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_PIC_PARAMS {
    version: u32,
    inputWidth: u32,
    inputHeight: u32,
    inputPitch: u32,
    encodePicFlags: u32,
    frameIdx: u32,
    inputTimeStamp: u64,
    inputDuration: u64,
    inputBuffer: *mut c_void,
    outputBitstream: *mut c_void,
    completionEvent: *mut c_void,
    bufferFmt: u32,
    pictureStruct: u32,
    pictureType: u32,
    codecPicParams: NV_ENC_CODEC_PIC_PARAMS,
    meHintCountsPerBlock: [NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE; 2],
    meExternalHints: *mut c_void,
    reserved1: [u32; 6],
    reserved2: [*mut c_void; 2],
    qpDeltaMap: *mut i8,
    qpDeltaMapSize: u32,
    reservedBitFields: u32,
    meHintRefPicDist: [u16; 2],
    alphaBuffer: *mut c_void,
    meExternalSbHints: *mut c_void,
    meSbHintsCount: u32,
    stateBufferIdx: u32,
    outputReconBuffer: *mut c_void,
    reserved3: [u32; 284],
    reserved4: [*mut c_void; 57],
}
const NV_ENC_PIC_PARAMS_VER: u32 = struct_version(6) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_LOCK_BITSTREAM {
    version: u32,
    bitfields: u32,
    outputBitstream: *mut c_void,
    sliceOffsets: *mut u32,
    frameIdx: u32,
    hwEncodeStatus: u32,
    numSlices: u32,
    bitstreamSizeInBytes: u32,
    outputTimeStamp: u64,
    outputDuration: u64,
    bitstreamBufferPtr: *mut c_void,
    pictureType: u32,
    pictureStruct: u32,
    frameAvgQP: u32,
    frameSatd: u32,
    ltrFrameIdx: u32,
    ltrFrameBitmap: u32,
    temporalId: u32,
    intraMBCount: u32,
    interMBCount: u32,
    averageMVX: i32,
    averageMVY: i32,
    alphaLayerSizeInBytes: u32,
    outputStatsPtrSize: u32,
    outputStatsPtr: *mut c_void,
    frameIdxDisplay: u32,
    reserved1: [u32; 220],
    reserved2: [*mut c_void; 63],
    reservedInternal: [u32; 8],
}
const NV_ENC_LOCK_BITSTREAM_VER: u32 = struct_version(1) | VERSION_HIGH_BIT;

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_MAP_INPUT_RESOURCE {
    version: u32,
    subResourceIndex: u32,
    inputResource: *mut c_void,
    registeredResource: *mut c_void,
    mappedResource: *mut c_void,
    mappedBufferFmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}
const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_REGISTER_RESOURCE {
    version: u32,
    resourceType: u32,
    width: u32,
    height: u32,
    pitch: u32,
    subResourceIndex: u32,
    resourceToRegister: *mut c_void,
    registeredResource: *mut c_void,
    bufferFormat: u32,
    bufferUsage: u32,
    pInputFencePoint: *mut c_void,
    chromaOffset: [u32; 2],
    reserved1: [u32; 245],
    reserved2: [*mut c_void; 61],
}
const NV_ENC_REGISTER_RESOURCE_VER: u32 = struct_version(4);

#[repr(C)]
#[derive(Clone, Copy)]
struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    version: u32,
    deviceType: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    apiVersion: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = struct_version(1);

#[repr(C)]
struct NV_ENCODE_API_FUNCTION_LIST {
    version: u32,
    reserved: u32,
    nvEncOpenEncodeSession: Option<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> NVENCSTATUS>,
    nvEncGetEncodeGUIDCount: Option<unsafe extern "system" fn(*mut c_void, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodeProfileGUIDCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodeProfileGUIDs: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodeGUIDs: Option<unsafe extern "system" fn(*mut c_void, *mut GUID, u32, *mut u32) -> NVENCSTATUS>,
    nvEncGetInputFormatCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> NVENCSTATUS>,
    nvEncGetInputFormats: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32, u32, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodeCaps: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut NV_ENC_CAPS_PARAM, *mut c_int) -> NVENCSTATUS>,
    nvEncGetEncodePresetCount: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodePresetGUIDs: Option<unsafe extern "system" fn(*mut c_void, GUID, *mut GUID, u32, *mut u32) -> NVENCSTATUS>,
    nvEncGetEncodePresetConfig: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, *mut NV_ENC_PRESET_CONFIG) -> NVENCSTATUS>,
    nvEncInitializeEncoder: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_INITIALIZE_PARAMS) -> NVENCSTATUS>,
    nvEncCreateInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncDestroyInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncCreateBitstreamBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_CREATE_BITSTREAM_BUFFER) -> NVENCSTATUS>,
    nvEncDestroyBitstreamBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncEncodePicture: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS>,
    nvEncLockBitstream: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_LOCK_BITSTREAM) -> NVENCSTATUS>,
    nvEncUnlockBitstream: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncLockInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncUnlockInputBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncGetEncodeStats: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncGetSequenceParams: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncRegisterAsyncEvent: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncUnregisterAsyncEvent: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncMapInputResource: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_MAP_INPUT_RESOURCE) -> NVENCSTATUS>,
    nvEncUnmapInputResource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncDestroyEncoder: Option<unsafe extern "system" fn(*mut c_void) -> NVENCSTATUS>,
    nvEncInvalidateRefFrames: Option<unsafe extern "system" fn(*mut c_void, u64) -> NVENCSTATUS>,
    nvEncOpenEncodeSessionEx: Option<unsafe extern "system" fn(*mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, *mut *mut c_void) -> NVENCSTATUS>,
    nvEncRegisterResource: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_REGISTER_RESOURCE) -> NVENCSTATUS>,
    nvEncUnregisterResource: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncReconfigureEncoder: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_RECONFIGURE_PARAMS) -> NVENCSTATUS>,
    reserved1: *mut c_void,
    nvEncCreateMVBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncDestroyMVBuffer: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncRunMotionEstimationOnly: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncGetLastErrorString: Option<unsafe extern "system" fn(*mut c_void) -> *const c_char>,
    nvEncSetIOCudaStreams: Option<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncGetEncodePresetConfigEx: Option<unsafe extern "system" fn(*mut c_void, GUID, GUID, u32, *mut NV_ENC_PRESET_CONFIG) -> NVENCSTATUS>,
    nvEncGetSequenceParamEx: Option<unsafe extern "system" fn(*mut c_void, *mut NV_ENC_INITIALIZE_PARAMS, *mut c_void) -> NVENCSTATUS>,
    nvEncRestoreEncoderState: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    nvEncLookaheadPicture: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> NVENCSTATUS>,
    reserved2: [*mut c_void; 275],
}
const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = struct_version(2);

type NvEncodeAPIGetMaxSupportedVersionFn = unsafe extern "system" fn(*mut u32) -> NVENCSTATUS;
type NvEncodeAPICreateInstanceFn =
    unsafe extern "system" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;

// Compile-time MSVC Win64 ABI proof against the official nvEncodeAPI.h (NVENC API 12.1):
// every struct size and every named field offset below was generated by compiling that header
// with clang for `x86_64-pc-windows-msvc` (`offsetof` / `sizeof`). A hand-written field that is
// misplaced breaks the build on the Windows target instead of corrupting memory at runtime.
#[cfg(target_arch = "x86_64")]
const _: () = {
    use std::mem::offset_of;
    // The `bitfields` words: C bitfield storage units located the same way (bit positions used by
    // `set_bits` were checked against the header: H.264 7/10/12, HEVC 6/7/8/9..10/11..13,
    // AV1 0/4/5/6/7..8/12..14/15..17, RC enableLookahead 5 / zeroReorderDelay 9).
    assert!(offset_of!(NV_ENC_CONFIG_H264, bitfields) == 0);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, bitfields) == 16);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, bitfields) == 16);
    assert!(offset_of!(NV_ENC_RC_PARAMS, bitfields) == 36);
    assert!(size_of::<GUID>() == 16);
    assert!(offset_of!(GUID, Data1) == 0);
    assert!(offset_of!(GUID, Data2) == 4);
    assert!(offset_of!(GUID, Data3) == 6);
    assert!(offset_of!(GUID, Data4) == 8);
    assert!(size_of::<NV_ENC_CAPS_PARAM>() == 256);
    assert!(offset_of!(NV_ENC_CAPS_PARAM, version) == 0);
    assert!(offset_of!(NV_ENC_CAPS_PARAM, capsToQuery) == 4);
    assert!(size_of::<NV_ENC_CREATE_BITSTREAM_BUFFER>() == 776);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, version) == 0);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, size) == 4);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, memoryHeap) == 8);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, bitstreamBuffer) == 16);
    assert!(offset_of!(NV_ENC_CREATE_BITSTREAM_BUFFER, bitstreamBufferPtr) == 24);
    assert!(size_of::<NV_ENC_QP>() == 12);
    assert!(offset_of!(NV_ENC_QP, qpInterP) == 0);
    assert!(offset_of!(NV_ENC_QP, qpInterB) == 4);
    assert!(offset_of!(NV_ENC_QP, qpIntra) == 8);
    assert!(size_of::<NV_ENC_RC_PARAMS>() == 128);
    assert!(offset_of!(NV_ENC_RC_PARAMS, version) == 0);
    assert!(offset_of!(NV_ENC_RC_PARAMS, rateControlMode) == 4);
    assert!(offset_of!(NV_ENC_RC_PARAMS, constQP) == 8);
    assert!(offset_of!(NV_ENC_RC_PARAMS, averageBitRate) == 20);
    assert!(offset_of!(NV_ENC_RC_PARAMS, maxBitRate) == 24);
    assert!(offset_of!(NV_ENC_RC_PARAMS, vbvBufferSize) == 28);
    assert!(offset_of!(NV_ENC_RC_PARAMS, vbvInitialDelay) == 32);
    assert!(offset_of!(NV_ENC_RC_PARAMS, minQP) == 40);
    assert!(offset_of!(NV_ENC_RC_PARAMS, maxQP) == 52);
    assert!(offset_of!(NV_ENC_RC_PARAMS, initialRCQP) == 64);
    assert!(offset_of!(NV_ENC_RC_PARAMS, temporallayerIdxMask) == 76);
    assert!(offset_of!(NV_ENC_RC_PARAMS, temporalLayerQP) == 80);
    assert!(offset_of!(NV_ENC_RC_PARAMS, targetQuality) == 88);
    assert!(offset_of!(NV_ENC_RC_PARAMS, targetQualityLSB) == 89);
    assert!(offset_of!(NV_ENC_RC_PARAMS, lookaheadDepth) == 90);
    assert!(offset_of!(NV_ENC_RC_PARAMS, lowDelayKeyFrameScale) == 92);
    assert!(offset_of!(NV_ENC_RC_PARAMS, yDcQPIndexOffset) == 93);
    assert!(offset_of!(NV_ENC_RC_PARAMS, uDcQPIndexOffset) == 94);
    assert!(offset_of!(NV_ENC_RC_PARAMS, vDcQPIndexOffset) == 95);
    assert!(offset_of!(NV_ENC_RC_PARAMS, qpMapMode) == 96);
    assert!(offset_of!(NV_ENC_RC_PARAMS, multiPass) == 100);
    assert!(offset_of!(NV_ENC_RC_PARAMS, alphaLayerBitrateRatio) == 104);
    assert!(offset_of!(NV_ENC_RC_PARAMS, cbQPIndexOffset) == 108);
    assert!(offset_of!(NV_ENC_RC_PARAMS, crQPIndexOffset) == 109);
    assert!(size_of::<NV_ENC_CLOCK_TIMESTAMP_SET>() == 8);
    assert!(offset_of!(NV_ENC_CLOCK_TIMESTAMP_SET, timeOffset) == 4);
    assert!(size_of::<NV_ENC_TIME_CODE>() == 28);
    assert!(offset_of!(NV_ENC_TIME_CODE, displayPicStruct) == 0);
    assert!(offset_of!(NV_ENC_TIME_CODE, clockTimestamp) == 4);
    assert!(size_of::<NV_ENC_CONFIG_H264_VUI_PARAMETERS>() == 112);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, overscanInfoPresentFlag) == 0);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, overscanInfo) == 4);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, videoSignalTypePresentFlag) == 8);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, videoFormat) == 12);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, videoFullRangeFlag) == 16);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, colourDescriptionPresentFlag) == 20);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, colourPrimaries) == 24);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, transferCharacteristics) == 28);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, colourMatrix) == 32);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, chromaSampleLocationFlag) == 36);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, chromaSampleLocationTop) == 40);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, chromaSampleLocationBot) == 44);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, bitstreamRestrictionFlag) == 48);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, timingInfoPresentFlag) == 52);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, numUnitInTicks) == 56);
    assert!(offset_of!(NV_ENC_CONFIG_H264_VUI_PARAMETERS, timeScale) == 60);
    assert!(size_of::<NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE>() == 16);
    assert!(size_of::<NV_ENC_CONFIG_H264>() == 1792);
    assert!(offset_of!(NV_ENC_CONFIG_H264, level) == 4);
    assert!(offset_of!(NV_ENC_CONFIG_H264, idrPeriod) == 8);
    assert!(offset_of!(NV_ENC_CONFIG_H264, separateColourPlaneFlag) == 12);
    assert!(offset_of!(NV_ENC_CONFIG_H264, disableDeblockingFilterIDC) == 16);
    assert!(offset_of!(NV_ENC_CONFIG_H264, numTemporalLayers) == 20);
    assert!(offset_of!(NV_ENC_CONFIG_H264, spsId) == 24);
    assert!(offset_of!(NV_ENC_CONFIG_H264, ppsId) == 28);
    assert!(offset_of!(NV_ENC_CONFIG_H264, adaptiveTransformMode) == 32);
    assert!(offset_of!(NV_ENC_CONFIG_H264, fmoMode) == 36);
    assert!(offset_of!(NV_ENC_CONFIG_H264, bdirectMode) == 40);
    assert!(offset_of!(NV_ENC_CONFIG_H264, entropyCodingMode) == 44);
    assert!(offset_of!(NV_ENC_CONFIG_H264, stereoMode) == 48);
    assert!(offset_of!(NV_ENC_CONFIG_H264, intraRefreshPeriod) == 52);
    assert!(offset_of!(NV_ENC_CONFIG_H264, intraRefreshCnt) == 56);
    assert!(offset_of!(NV_ENC_CONFIG_H264, maxNumRefFrames) == 60);
    assert!(offset_of!(NV_ENC_CONFIG_H264, sliceMode) == 64);
    assert!(offset_of!(NV_ENC_CONFIG_H264, sliceModeData) == 68);
    assert!(offset_of!(NV_ENC_CONFIG_H264, h264VUIParameters) == 72);
    assert!(offset_of!(NV_ENC_CONFIG_H264, ltrNumFrames) == 184);
    assert!(offset_of!(NV_ENC_CONFIG_H264, ltrTrustMode) == 188);
    assert!(offset_of!(NV_ENC_CONFIG_H264, chromaFormatIDC) == 192);
    assert!(offset_of!(NV_ENC_CONFIG_H264, maxTemporalLayers) == 196);
    assert!(offset_of!(NV_ENC_CONFIG_H264, useBFramesAsRef) == 200);
    assert!(offset_of!(NV_ENC_CONFIG_H264, numRefL0) == 204);
    assert!(offset_of!(NV_ENC_CONFIG_H264, numRefL1) == 208);
    assert!(size_of::<NV_ENC_CONFIG_HEVC>() == 1560);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, level) == 0);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, tier) == 4);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, minCUSize) == 8);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, maxCUSize) == 12);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, idrPeriod) == 20);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, intraRefreshPeriod) == 24);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, intraRefreshCnt) == 28);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, maxNumRefFramesInDPB) == 32);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, ltrNumFrames) == 36);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, vpsId) == 40);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, spsId) == 44);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, ppsId) == 48);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, sliceMode) == 52);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, sliceModeData) == 56);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, maxTemporalLayersMinus1) == 60);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, hevcVUIParameters) == 64);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, ltrTrustMode) == 176);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, useBFramesAsRef) == 180);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, numRefL0) == 184);
    assert!(offset_of!(NV_ENC_CONFIG_HEVC, numRefL1) == 188);
    assert!(size_of::<NV_ENC_CONFIG_AV1>() == 1552);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, level) == 0);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, tier) == 4);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, minPartSize) == 8);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, maxPartSize) == 12);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, idrPeriod) == 20);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, intraRefreshPeriod) == 24);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, intraRefreshCnt) == 28);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, maxNumRefFramesInDPB) == 32);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, numTileColumns) == 36);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, numTileRows) == 40);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, tileWidths) == 48);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, tileHeights) == 56);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, maxTemporalLayersMinus1) == 64);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, colorPrimaries) == 68);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, transferCharacteristics) == 72);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, matrixCoefficients) == 76);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, colorRange) == 80);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, chromaSamplePosition) == 84);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, useBFramesAsRef) == 88);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, filmGrainParams) == 96);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, numFwdRefs) == 104);
    assert!(offset_of!(NV_ENC_CONFIG_AV1, numBwdRefs) == 108);
    assert!(size_of::<NV_ENC_CODEC_CONFIG>() == 1792);
    assert!(offset_of!(NV_ENC_CODEC_CONFIG, h264Config) == 0);
    assert!(offset_of!(NV_ENC_CODEC_CONFIG, hevcConfig) == 0);
    assert!(offset_of!(NV_ENC_CODEC_CONFIG, av1Config) == 0);
    assert!(size_of::<NV_ENC_CONFIG>() == 3584);
    assert!(offset_of!(NV_ENC_CONFIG, version) == 0);
    assert!(offset_of!(NV_ENC_CONFIG, profileGUID) == 4);
    assert!(offset_of!(NV_ENC_CONFIG, gopLength) == 20);
    assert!(offset_of!(NV_ENC_CONFIG, frameIntervalP) == 24);
    assert!(offset_of!(NV_ENC_CONFIG, monoChromeEncoding) == 28);
    assert!(offset_of!(NV_ENC_CONFIG, frameFieldMode) == 32);
    assert!(offset_of!(NV_ENC_CONFIG, mvPrecision) == 36);
    assert!(offset_of!(NV_ENC_CONFIG, rcParams) == 40);
    assert!(offset_of!(NV_ENC_CONFIG, encodeCodecConfig) == 168);
    assert!(size_of::<NV_ENC_INITIALIZE_PARAMS>() == 1808);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, version) == 0);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeGUID) == 4);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, presetGUID) == 20);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeWidth) == 36);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeHeight) == 40);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, darWidth) == 44);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, darHeight) == 48);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, frameRateNum) == 52);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, frameRateDen) == 56);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, enableEncodeAsync) == 60);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, enablePTD) == 64);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, privDataSize) == 72);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, privData) == 80);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, encodeConfig) == 88);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, maxEncodeWidth) == 96);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, maxEncodeHeight) == 100);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, maxMEHintCountsPerBlock) == 104);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, tuningInfo) == 136);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, bufferFormat) == 140);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, numStateBuffers) == 144);
    assert!(offset_of!(NV_ENC_INITIALIZE_PARAMS, outputStatsLevel) == 148);
    assert!(size_of::<NV_ENC_RECONFIGURE_PARAMS>() == 1824);
    assert!(offset_of!(NV_ENC_RECONFIGURE_PARAMS, version) == 0);
    assert!(offset_of!(NV_ENC_RECONFIGURE_PARAMS, reInitEncodeParams) == 8);
    assert!(size_of::<NV_ENC_PRESET_CONFIG>() == 5128);
    assert!(offset_of!(NV_ENC_PRESET_CONFIG, version) == 0);
    assert!(offset_of!(NV_ENC_PRESET_CONFIG, presetCfg) == 8);
    assert!(size_of::<NV_ENC_PIC_PARAMS_MVC>() == 128);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_MVC, version) == 0);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_MVC, viewID) == 4);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_MVC, temporalID) == 8);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_MVC, priorityID) == 12);
    assert!(size_of::<NV_ENC_PIC_PARAMS_H264_EXT>() == 128);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264_EXT, mvcPicParams) == 0);
    assert!(size_of::<NV_ENC_PIC_PARAMS_H264>() == 1536);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, displayPOCSyntax) == 0);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, refPicFlag) == 8);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, colourPlaneId) == 12);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, forceIntraRefreshWithFrameCnt) == 16);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, sliceTypeData) == 24);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, sliceTypeArrayCnt) == 32);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, seiPayloadArrayCnt) == 36);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, seiPayloadArray) == 40);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, sliceMode) == 48);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, sliceModeData) == 52);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, ltrMarkFrameIdx) == 56);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, ltrUseFrameBitmap) == 60);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, ltrUsageMode) == 64);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, forceIntraSliceCount) == 68);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, forceIntraSliceIdx) == 72);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, h264ExtPicParams) == 80);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_H264, timeCode) == 208);
    assert!(size_of::<NV_ENC_PIC_PARAMS_HEVC>() == 1536);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, displayPOCSyntax) == 0);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, refPicFlag) == 4);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, temporalId) == 8);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, forceIntraRefreshWithFrameCnt) == 12);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, sliceTypeData) == 24);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, sliceTypeArrayCnt) == 32);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, sliceMode) == 36);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, sliceModeData) == 40);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, ltrMarkFrameIdx) == 44);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, ltrUseFrameBitmap) == 48);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, ltrUsageMode) == 52);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, seiPayloadArrayCnt) == 56);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, seiPayloadArray) == 64);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_HEVC, timeCode) == 72);
    assert!(size_of::<NV_ENC_PIC_PARAMS_AV1>() == 1552);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, displayPOCSyntax) == 0);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, refPicFlag) == 4);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, temporalId) == 8);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, forceIntraRefreshWithFrameCnt) == 12);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, numTileColumns) == 20);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, numTileRows) == 24);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, tileWidths) == 32);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, tileHeights) == 40);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, obuPayloadArrayCnt) == 48);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, obuPayloadArray) == 56);
    assert!(offset_of!(NV_ENC_PIC_PARAMS_AV1, filmGrainParams) == 64);
    assert!(size_of::<NV_ENC_CODEC_PIC_PARAMS>() == 1552);
    assert!(offset_of!(NV_ENC_CODEC_PIC_PARAMS, h264PicParams) == 0);
    assert!(offset_of!(NV_ENC_CODEC_PIC_PARAMS, hevcPicParams) == 0);
    assert!(offset_of!(NV_ENC_CODEC_PIC_PARAMS, av1PicParams) == 0);
    assert!(size_of::<NV_ENC_PIC_PARAMS>() == 3360);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, version) == 0);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputWidth) == 4);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputHeight) == 8);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputPitch) == 12);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, encodePicFlags) == 16);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, frameIdx) == 20);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputTimeStamp) == 24);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputDuration) == 32);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, inputBuffer) == 40);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, outputBitstream) == 48);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, completionEvent) == 56);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, bufferFmt) == 64);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, pictureStruct) == 68);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, pictureType) == 72);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, codecPicParams) == 80);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, meHintCountsPerBlock) == 1632);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, meExternalHints) == 1664);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, qpDeltaMap) == 1712);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, qpDeltaMapSize) == 1720);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, meHintRefPicDist) == 1728);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, alphaBuffer) == 1736);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, meExternalSbHints) == 1744);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, meSbHintsCount) == 1752);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, stateBufferIdx) == 1756);
    assert!(offset_of!(NV_ENC_PIC_PARAMS, outputReconBuffer) == 1760);
    assert!(size_of::<NV_ENC_LOCK_BITSTREAM>() == 1552);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, version) == 0);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputBitstream) == 8);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, sliceOffsets) == 16);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, frameIdx) == 24);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, hwEncodeStatus) == 28);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, numSlices) == 32);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstreamSizeInBytes) == 36);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputTimeStamp) == 40);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputDuration) == 48);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, bitstreamBufferPtr) == 56);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, pictureType) == 64);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, pictureStruct) == 68);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, frameAvgQP) == 72);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, frameSatd) == 76);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, ltrFrameIdx) == 80);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, ltrFrameBitmap) == 84);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, temporalId) == 88);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, intraMBCount) == 92);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, interMBCount) == 96);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, averageMVX) == 100);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, averageMVY) == 104);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, alphaLayerSizeInBytes) == 108);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputStatsPtrSize) == 112);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, outputStatsPtr) == 120);
    assert!(offset_of!(NV_ENC_LOCK_BITSTREAM, frameIdxDisplay) == 128);
    assert!(size_of::<NV_ENC_MAP_INPUT_RESOURCE>() == 1544);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, version) == 0);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, subResourceIndex) == 4);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, inputResource) == 8);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, registeredResource) == 16);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mappedResource) == 24);
    assert!(offset_of!(NV_ENC_MAP_INPUT_RESOURCE, mappedBufferFmt) == 32);
    assert!(size_of::<NV_ENC_REGISTER_RESOURCE>() == 1536);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, version) == 0);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, resourceType) == 4);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, width) == 8);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, height) == 12);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, pitch) == 16);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, subResourceIndex) == 20);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, resourceToRegister) == 24);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, registeredResource) == 32);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, bufferFormat) == 40);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, bufferUsage) == 44);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, pInputFencePoint) == 48);
    assert!(offset_of!(NV_ENC_REGISTER_RESOURCE, chromaOffset) == 56);
    assert!(size_of::<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>() == 1552);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, version) == 0);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, deviceType) == 4);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, device) == 8);
    assert!(offset_of!(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, apiVersion) == 24);
    assert!(size_of::<NV_ENCODE_API_FUNCTION_LIST>() == 2552);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, version) == 0);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncOpenEncodeSession) == 8);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeGUIDCount) == 16);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeProfileGUIDCount) == 24);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeProfileGUIDs) == 32);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeGUIDs) == 40);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetInputFormatCount) == 48);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetInputFormats) == 56);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeCaps) == 64);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodePresetCount) == 72);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodePresetGUIDs) == 80);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodePresetConfig) == 88);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncInitializeEncoder) == 96);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncCreateInputBuffer) == 104);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncDestroyInputBuffer) == 112);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncCreateBitstreamBuffer) == 120);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncDestroyBitstreamBuffer) == 128);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncEncodePicture) == 136);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncLockBitstream) == 144);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncUnlockBitstream) == 152);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncLockInputBuffer) == 160);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncUnlockInputBuffer) == 168);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodeStats) == 176);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetSequenceParams) == 184);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncRegisterAsyncEvent) == 192);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncUnregisterAsyncEvent) == 200);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncMapInputResource) == 208);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncUnmapInputResource) == 216);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncDestroyEncoder) == 224);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncInvalidateRefFrames) == 232);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncOpenEncodeSessionEx) == 240);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncRegisterResource) == 248);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncUnregisterResource) == 256);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncReconfigureEncoder) == 264);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncCreateMVBuffer) == 280);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncDestroyMVBuffer) == 288);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncRunMotionEstimationOnly) == 296);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetLastErrorString) == 304);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncSetIOCudaStreams) == 312);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetEncodePresetConfigEx) == 320);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncGetSequenceParamEx) == 328);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncRestoreEncoderState) == 336);
    assert!(offset_of!(NV_ENCODE_API_FUNCTION_LIST, nvEncLookaheadPicture) == 344);
};

// ============================================================================
// Safe Zero-Copy D3D11 NVENC Encoder Wrapper
// ============================================================================

pub struct NvencEncoder {
    dll: HMODULE,
    _device: ID3D11Device,
    api: Box<NV_ENCODE_API_FUNCTION_LIST>,
    encoder: *mut c_void,
    bitstream_buf: *mut c_void,
    init_params: Box<NV_ENC_INITIALIZE_PARAMS>,
    config: Box<NV_ENC_CONFIG>,
    codec: VideoCodec,
    chroma: ChromaFormat,
    input_buffer_format: u32,
    width: u16,
    height: u16,
    fps: u8,
    bitrate_bps: u32,
    supports_dyn_bitrate: bool,
    use_quality_rc: bool,
    refinement_qp_active: bool,
    rfi_enabled: bool,
    dpb_depth: u64,
    last_submitted_ts: Option<u64>,
    last_acked_ts: Option<u64>,
    frame_idx: u32,
    /// Cached `nvEncRegisterResource` handles per pooled VRAM texture pointer.
    registered: HashMap<usize, (ID3D11Texture2D, *mut c_void)>,
}

unsafe impl Send for NvencEncoder {}

impl NvencEncoder {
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
        loss_resilient: bool,
    ) -> Result<Self> {
        unsafe {
            let dll_name: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
            let dll = LoadLibraryW(PCWSTR(dll_name.as_ptr())).map_err(|e| {
                CodecError::Init(format!("LoadLibraryW(nvEncodeAPI64.dll) failed: {e}"))
            })?;

            // Guard cleanup helper if anything below fails before Self is constructed.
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
                loss_resilient,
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
        chroma: ChromaFormat,
        slices_per_frame: u8,
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        full_range: bool,
        loss_resilient: bool,
    ) -> Result<Self> {
        let get_max_ver_sym = GetProcAddress(
            dll,
            PCSTR(b"NvEncodeAPIGetMaxSupportedVersion\0".as_ptr()),
        )
        .ok_or_else(|| {
            CodecError::Init("NvEncodeAPIGetMaxSupportedVersion symbol missing".into())
        })?;
        let get_max_ver: NvEncodeAPIGetMaxSupportedVersionFn =
            std::mem::transmute(get_max_ver_sym);
        let mut max_ver = 0u32;
        let st = get_max_ver(&mut max_ver);
        if st != NV_ENC_SUCCESS {
            return Err(CodecError::Init(format!(
                "NvEncodeAPIGetMaxSupportedVersion failed: status={st}"
            )));
        }
        let req_ver = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
        if max_ver < req_ver {
            return Err(CodecError::Init(format!(
                "NVIDIA driver NVENC max version {}.{} < required 12.1",
                max_ver >> 4,
                max_ver & 0xF
            )));
        }

        let create_inst_sym =
            GetProcAddress(dll, PCSTR(b"NvEncodeAPICreateInstance\0".as_ptr())).ok_or_else(
                || CodecError::Init("NvEncodeAPICreateInstance symbol missing".into()),
            )?;
        let create_inst: NvEncodeAPICreateInstanceFn = std::mem::transmute(create_inst_sym);

        let mut api: Box<NV_ENCODE_API_FUNCTION_LIST> = Box::new(std::mem::zeroed());
        api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        let st = create_inst(api.as_mut());
        if st != NV_ENC_SUCCESS {
            return Err(CodecError::Init(format!(
                "NvEncodeAPICreateInstance failed: status={st}"
            )));
        }

        let open_ex = api
            .nvEncOpenEncodeSessionEx
            .ok_or_else(|| CodecError::Init("nvEncOpenEncodeSessionEx missing".into()))?;
        let mut open_params: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = std::mem::zeroed();
        open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        open_params.device = device.as_raw();
        open_params.apiVersion = NVENCAPI_VERSION;

        let mut encoder: *mut c_void = ptr::null_mut();
        let st = open_ex(&mut open_params, &mut encoder);
        if st != NV_ENC_SUCCESS || encoder.is_null() {
            return Err(CodecError::Init(format!(
                "nvEncOpenEncodeSessionEx(D3D11) failed: status={st}"
            )));
        }

        // Everything from here on destroys `encoder` on failure.
        match Self::configure_session(
            dll,
            device,
            api,
            encoder,
            codec,
            chroma,
            slices_per_frame,
            width,
            height,
            bitrate_bps,
            fps,
            full_range,
            loss_resilient,
        ) {
            Ok(enc) => Ok(enc),
            Err((err, api_back)) => {
                if let Some(destroy) = api_back.nvEncDestroyEncoder {
                    let _ = destroy(encoder);
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn configure_session(
        dll: HMODULE,
        device: ID3D11Device,
        api: Box<NV_ENCODE_API_FUNCTION_LIST>,
        encoder: *mut c_void,
        codec: VideoCodec,
        requested_chroma: ChromaFormat,
        slices_per_frame: u8,
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u8,
        full_range: bool,
        loss_resilient: bool,
    ) -> std::result::Result<Self, (CodecError, Box<NV_ENCODE_API_FUNCTION_LIST>)> {
        let codec_guid = match codec {
            VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
            VideoCodec::H265 => NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        };

        // 1. Verify the NVIDIA GPU supports this codec GUID (e.g. AV1 requires Ada Lovelace RTX 40+).
        let mut guid_count = 0u32;
        let get_cnt = api.nvEncGetEncodeGUIDCount;
        let get_guids = api.nvEncGetEncodeGUIDs;
        if let (Some(f_cnt), Some(f_guids)) = (get_cnt, get_guids) {
            if f_cnt(encoder, &mut guid_count) == NV_ENC_SUCCESS && guid_count > 0 {
                let mut guids = vec![
                    GUID {
                        Data1: 0,
                        Data2: 0,
                        Data3: 0,
                        Data4: [0; 8],
                    };
                    guid_count as usize
                ];
                let mut written = 0u32;
                if f_guids(encoder, guids.as_mut_ptr(), guid_count, &mut written) == NV_ENC_SUCCESS {
                    let supported = guids[..written as usize].contains(&codec_guid);
                    if !supported {
                        return Err((
                            CodecError::Init(format!("NVENC GPU does not support {codec:?}")),
                            api,
                        ));
                    }
                }
            }
        }

        // 2. Query capabilities (Intra Refresh + Dynamic Bitrate Change).
        let query_cap = |cap_id: u32| -> i32 {
            let Some(f_caps) = api.nvEncGetEncodeCaps else {
                return 0;
            };
            let mut param: NV_ENC_CAPS_PARAM = std::mem::zeroed();
            param.version = NV_ENC_CAPS_PARAM_VER;
            param.capsToQuery = cap_id;
            let mut val: c_int = 0;
            if f_caps(encoder, codec_guid, &mut param, &mut val) == NV_ENC_SUCCESS {
                val
            } else {
                0
            }
        };
        let supports_intra_refresh = query_cap(NV_ENC_CAPS_SUPPORT_INTRA_REFRESH) > 0;
        let single_slice_ir_only = query_cap(NV_ENC_CAPS_SINGLE_SLICE_INTRA_REFRESH) > 0;
        let supports_dyn_bitrate = query_cap(NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE) > 0;
        let supports_yuv444 = query_cap(NV_ENC_CAPS_SUPPORT_YUV444_ENCODE) > 0;
        let supports_10bit = query_cap(NV_ENC_CAPS_SUPPORT_10BIT_ENCODE) > 0;
        let rfi_enabled = loss_resilient
            && codec != VideoCodec::Av1
            && query_cap(NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION) > 0
            && api.nvEncInvalidateRefFrames.is_some();

        // Negotiate effective chroma & D3D11 input format against real NVIDIA GPU capabilities.
        let (actual_chroma, input_buffer_format) = match (requested_chroma, codec) {
            (ChromaFormat::Yuv444, VideoCodec::H265 | VideoCodec::H264) if supports_yuv444 => {
                (ChromaFormat::Yuv444, NV_ENC_BUFFER_FORMAT_ARGB)
            }
            (ChromaFormat::Yuv420P10 | ChromaFormat::Yuv422P10, VideoCodec::H265 | VideoCodec::Av1)
                if supports_10bit =>
            {
                (ChromaFormat::Yuv420P10, NV_ENC_BUFFER_FORMAT_YUV420_10BIT)
            }
            _ => (ChromaFormat::Yuv420, NV_ENC_BUFFER_FORMAT_NV12),
        };
        let eff_slices = if codec == VideoCodec::Av1 {
            1
        } else {
            slices_per_frame.clamp(1, 8)
        };
        // Prefer RFI DPB invalidation over rolling Intra Refresh when loss-resilient mode is active.
        let allow_ir =
            !rfi_enabled && supports_intra_refresh && (eff_slices <= 1 || !single_slice_ir_only);

        // 3. Load NVIDIA Ultra-Low-Latency preset config:
        //    <= 4K@60fps prefers P3 + Quarter-Res 2-Pass + Spatial AQ for crisp desktop text;
        //    > 4K@60fps (e.g. 4K@120fps) stays on P1 1-pass to guarantee frame-budget headroom.
        let Some(get_preset_ex) = api.nvEncGetEncodePresetConfigEx else {
            return Err((CodecError::Init("nvEncGetEncodePresetConfigEx missing".into()), api));
        };
        let fps = fps.clamp(15, 120);
        let pixel_rate = (width as u64) * (height as u64) * (fps as u64);
        let prefer_quality = pixel_rate <= 3840 * 2160 * 60;
        let preset_candidates: &[GUID] = if prefer_quality {
            &[NV_ENC_PRESET_P3_GUID, NV_ENC_PRESET_P2_GUID, NV_ENC_PRESET_P1_GUID]
        } else {
            &[NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID]
        };
        let mut preset_guid = NV_ENC_PRESET_P1_GUID;
        let mut preset_cfg: Box<NV_ENC_PRESET_CONFIG> = Box::new(std::mem::zeroed());
        let mut last_st = 0u32;
        let mut preset_loaded = false;
        for &cand in preset_candidates {
            preset_cfg = Box::new(std::mem::zeroed());
            preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
            preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
            let st = get_preset_ex(
                encoder,
                codec_guid,
                cand,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                preset_cfg.as_mut(),
            );
            if st == NV_ENC_SUCCESS {
                preset_guid = cand;
                preset_loaded = true;
                break;
            }
            last_st = st;
        }
        if !preset_loaded {
            return Err((
                CodecError::Init(format!(
                    "nvEncGetEncodePresetConfigEx failed: status={last_st}"
                )),
                api,
            ));
        }

        // 4. Customize NV_ENC_CONFIG for zero-reorder remote desktop streaming.
        let mut use_quality_rc = prefer_quality;
        let mut config: Box<NV_ENC_CONFIG> = Box::new(preset_cfg.presetCfg);
        config.version = NV_ENC_CONFIG_VER;
        config.profileGUID = match (codec, actual_chroma) {
            (VideoCodec::Av1, _) => NV_ENC_AV1_PROFILE_MAIN_GUID,
            (VideoCodec::H265, ChromaFormat::Yuv444) => NV_ENC_HEVC_PROFILE_FREXT_GUID,
            (VideoCodec::H265, ChromaFormat::Yuv420P10 | ChromaFormat::Yuv422P10) => {
                NV_ENC_HEVC_PROFILE_MAIN10_GUID
            }
            (VideoCodec::H265, ChromaFormat::Yuv420) => NV_ENC_HEVC_PROFILE_MAIN_GUID,
            (VideoCodec::H264, ChromaFormat::Yuv444) => NV_ENC_H264_PROFILE_HIGH_444_GUID,
            (VideoCodec::H264, _) => NV_ENC_H264_PROFILE_HIGH_GUID,
        };
        config.gopLength = NVENC_INFINITE_GOPLENGTH;
        config.frameIntervalP = 1; // 0 B-frames -> zero reorder latency!
        config.frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;

        Self::apply_rc_params(&mut config.rcParams, bitrate_bps, fps, use_quality_rc, false);

        let dpb_depth: u64 = 8;
        let ir_period = (fps as u32 * 2).max(60);
        match codec {
            VideoCodec::H264 => {
                let h = &mut config.encodeCodecConfig.h264Config;
                h.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                h.chromaFormatIDC = if actual_chroma == ChromaFormat::Yuv444 { 3 } else { 1 };
                h.entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
                if rfi_enabled {
                    h.maxNumRefFrames = dpb_depth as u32;
                }
                if eff_slices >= 2 {
                    h.sliceMode = 3; // Number of slices per frame
                    h.sliceModeData = eff_slices as u32;
                }
                // bit 12: repeatSPSPPS, bit 10: enableIntraRefresh, bit 7: disableSPSPPS=0
                h.bitfields = set_bits(h.bitfields, 7, 1, 0);
                h.bitfields = set_bits(h.bitfields, 12, 1, 1);
                if allow_ir {
                    h.bitfields = set_bits(h.bitfields, 10, 1, 1);
                    h.intraRefreshPeriod = ir_period;
                    h.intraRefreshCnt = 15;
                }
                h.h264VUIParameters.videoSignalTypePresentFlag = 1;
                h.h264VUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
                h.h264VUIParameters.videoFullRangeFlag = u32::from(full_range);
                h.h264VUIParameters.colourDescriptionPresentFlag = 1;
                h.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                h.h264VUIParameters.transferCharacteristics =
                    NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                h.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
            }
            VideoCodec::H265 => {
                let h = &mut config.encodeCodecConfig.hevcConfig;
                h.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                if rfi_enabled {
                    h.maxNumRefFramesInDPB = dpb_depth as u32;
                }
                if eff_slices >= 2 {
                    h.sliceMode = 3; // Number of slices per frame
                    h.sliceModeData = eff_slices as u32;
                }
                // NV_ENC_CONFIG_HEVC bitfields:
                // bit 6: disableSPSPPS=0, bit 7: repeatSPSPPS=1, bit 8: enableIntraRefresh,
                // bits 9..10: chromaFormatIDC (1=4:2:0, 3=4:4:4), bits 11..13: pixelBitDepthMinus8 (0=8b, 2=10b)
                let chroma_idc = if actual_chroma == ChromaFormat::Yuv444 { 3 } else { 1 };
                let depth_m8 = if actual_chroma == ChromaFormat::Yuv420P10 { 2 } else { 0 };
                h.bitfields = set_bits(h.bitfields, 6, 1, 0);
                h.bitfields = set_bits(h.bitfields, 7, 1, 1);
                h.bitfields = set_bits(h.bitfields, 9, 2, chroma_idc);
                h.bitfields = set_bits(h.bitfields, 11, 3, depth_m8);
                if allow_ir {
                    h.bitfields = set_bits(h.bitfields, 8, 1, 1);
                    h.intraRefreshPeriod = ir_period;
                    h.intraRefreshCnt = 15;
                }
                h.hevcVUIParameters.videoSignalTypePresentFlag = 1;
                h.hevcVUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
                h.hevcVUIParameters.videoFullRangeFlag = u32::from(full_range);
                h.hevcVUIParameters.colourDescriptionPresentFlag = 1;
                h.hevcVUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                h.hevcVUIParameters.transferCharacteristics =
                    NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                h.hevcVUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
            }
            VideoCodec::Av1 => {
                let a = &mut config.encodeCodecConfig.av1Config;
                a.idrPeriod = NVENC_INFINITE_GOPLENGTH;
                // NV_ENC_CONFIG_AV1 bitfields:
                // bit 0: outputAnnexBFormat=0 (standard OBU), bit 4: disableSeqHdr=0,
                // bit 5: repeatSeqHdr=1, bit 6: enableIntraRefresh,
                // bits 7..8: chromaFormatIDC=1, bits 12..14: inputPixelBitDepthMinus8,
                // bits 15..17: pixelBitDepthMinus8
                let depth_m8 = if actual_chroma == ChromaFormat::Yuv420P10 { 2 } else { 0 };
                a.bitfields = set_bits(a.bitfields, 0, 1, 0);
                a.bitfields = set_bits(a.bitfields, 4, 1, 0);
                a.bitfields = set_bits(a.bitfields, 5, 1, 1);
                a.bitfields = set_bits(a.bitfields, 7, 2, 1);
                a.bitfields = set_bits(a.bitfields, 12, 3, depth_m8);
                a.bitfields = set_bits(a.bitfields, 15, 3, depth_m8);
                if allow_ir {
                    a.bitfields = set_bits(a.bitfields, 6, 1, 1);
                    a.intraRefreshPeriod = ir_period;
                    a.intraRefreshCnt = 15;
                }
                a.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                a.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                a.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS_BT709;
                a.colorRange = u32::from(full_range);
            }
        }

        let mut init_params: Box<NV_ENC_INITIALIZE_PARAMS> = Box::new(std::mem::zeroed());
        init_params.version = NV_ENC_INITIALIZE_PARAMS_VER;
        init_params.encodeGUID = codec_guid;
        init_params.presetGUID = preset_guid;
        init_params.encodeWidth = width as u32;
        init_params.encodeHeight = height as u32;
        init_params.darWidth = width as u32;
        init_params.darHeight = height as u32;
        init_params.frameRateNum = fps as u32;
        init_params.frameRateDen = 1;
        init_params.enableEncodeAsync = 0;
        init_params.enablePTD = 1;
        init_params.encodeConfig = config.as_mut();
        init_params.maxEncodeWidth = width as u32;
        init_params.maxEncodeHeight = height as u32;
        init_params.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        init_params.bufferFormat = input_buffer_format;

        let Some(init_fn) = api.nvEncInitializeEncoder else {
            return Err((CodecError::Init("nvEncInitializeEncoder missing".into()), api));
        };
        let mut st = init_fn(encoder, init_params.as_mut());
        if st != NV_ENC_SUCCESS && use_quality_rc {
            // Older GPUs/drivers may reject 2-pass quarter-res + Spatial AQ in ULL; fall back cleanly to P1 1-pass.
            use_quality_rc = false;
            init_params.presetGUID = NV_ENC_PRESET_P1_GUID;
            Self::apply_rc_params(&mut config.rcParams, bitrate_bps, fps, false, false);
            init_params.encodeConfig = config.as_mut();
            st = init_fn(encoder, init_params.as_mut());
        }
        if st != NV_ENC_SUCCESS {
            let detail = Self::last_error_string(&api, encoder);
            return Err((
                CodecError::Init(format!(
                    "nvEncInitializeEncoder({codec:?} {width}x{height}@{fps}) failed: status={st} ({detail})"
                )),
                api,
            ));
        }

        // 5. Allocate reusable output bitstream buffer.
        let Some(create_bs) = api.nvEncCreateBitstreamBuffer else {
            return Err((CodecError::Init("nvEncCreateBitstreamBuffer missing".into()), api));
        };
        let mut bs_params: NV_ENC_CREATE_BITSTREAM_BUFFER = std::mem::zeroed();
        bs_params.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        let st = create_bs(encoder, &mut bs_params);
        if st != NV_ENC_SUCCESS || bs_params.bitstreamBuffer.is_null() {
            return Err((
                CodecError::Init(format!("nvEncCreateBitstreamBuffer failed: status={st}")),
                api,
            ));
        }

        tracing::info!(
            ?codec,
            chroma = ?actual_chroma,
            full_range,
            quality_rc = use_quality_rc,
            rfi_enabled,
            slices = eff_slices,
            width,
            height,
            fps,
            bitrate_bps,
            intra_refresh = allow_ir,
            dyn_bitrate = supports_dyn_bitrate,
            "NVIDIA NVENC 12.1 D3D11 zero-copy encoder initialized"
        );

        Ok(Self {
            dll,
            _device: device,
            api,
            encoder,
            bitstream_buf: bs_params.bitstreamBuffer,
            init_params,
            config,
            codec,
            chroma: actual_chroma,
            input_buffer_format,
            width,
            height,
            fps,
            bitrate_bps,
            supports_dyn_bitrate,
            use_quality_rc,
            refinement_qp_active: false,
            rfi_enabled,
            dpb_depth,
            last_submitted_ts: None,
            last_acked_ts: None,
            frame_idx: 0,
            registered: HashMap::with_capacity(6),
        })
    }

    fn apply_rc_params(
        rc: &mut NV_ENC_RC_PARAMS,
        bitrate_bps: u32,
        fps: u8,
        use_quality_rc: bool,
        tight_max_qp: bool,
    ) {
        let bps = bitrate_bps.max(500_000);
        let max_bps = ((bps as u64) * 135 / 100).min(u32::MAX as u64) as u32;
        let vbv = ((bps / (fps as u32).max(15)) * 2).max(256_000);
        rc.rateControlMode = NV_ENC_PARAMS_RC_VBR;
        rc.averageBitRate = bps;
        rc.maxBitRate = max_bps;
        rc.vbvBufferSize = vbv;
        rc.vbvInitialDelay = vbv;
        rc.multiPass = if use_quality_rc {
            NV_ENC_TWO_PASS_QUARTER_RESOLUTION
        } else {
            NV_ENC_MULTI_PASS_DISABLED
        };
        rc.lookaheadDepth = 0;
        rc.lowDelayKeyFrameScale = 2;
        // NV_ENC_RC_PARAMS bitfields (verified against nvEncodeAPI.h 12.1):
        // bit 1: enableMaxQP, bit 3: enableAQ (Spatial), bit 5: enableLookahead=0,
        // bit 9: zeroReorderDelay=1, bits 12..15: aqStrength (1..15).
        rc.bitfields = set_bits(rc.bitfields, 1, 1, u32::from(tight_max_qp));
        rc.bitfields = set_bits(rc.bitfields, 3, 1, u32::from(use_quality_rc));
        rc.bitfields = set_bits(rc.bitfields, 5, 1, 0);
        rc.bitfields = set_bits(rc.bitfields, 9, 1, 1);
        rc.bitfields = set_bits(rc.bitfields, 12, 4, if use_quality_rc { 8 } else { 0 });
        if tight_max_qp {
            rc.maxQP = NV_ENC_QP {
                qpInterP: 20,
                qpInterB: 22,
                qpIntra: 18,
            };
        }
    }

    unsafe fn last_error_string(api: &NV_ENCODE_API_FUNCTION_LIST, encoder: *mut c_void) -> String {
        if let Some(f) = api.nvEncGetLastErrorString {
            let p = f(encoder);
            if !p.is_null() {
                if let Ok(s) = CStr::from_ptr(p).to_str() {
                    return s.to_string();
                }
            }
        }
        String::new()
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn chroma(&self) -> ChromaFormat {
        self.chroma
    }

    pub fn expects_direct_bgra(&self) -> bool {
        self.input_buffer_format == NV_ENC_BUFFER_FORMAT_ARGB
    }

    pub fn output_size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn supports_ltr(&self) -> bool {
        self.rfi_enabled
    }

    pub fn acknowledge_ltr(&mut self, token: u64) {
        if self.rfi_enabled {
            self.last_acked_ts = Some(token);
        }
    }

    unsafe fn reconfigure_rc(&mut self, tight_max_qp: bool) {
        if !self.supports_dyn_bitrate {
            return;
        }
        let Some(reconf_fn) = self.api.nvEncReconfigureEncoder else {
            return;
        };
        Self::apply_rc_params(
            &mut self.config.rcParams,
            self.bitrate_bps,
            self.fps,
            self.use_quality_rc,
            tight_max_qp,
        );
        self.init_params.encodeConfig = self.config.as_mut();
        let mut reconf: NV_ENC_RECONFIGURE_PARAMS = std::mem::zeroed();
        reconf.version = NV_ENC_RECONFIGURE_PARAMS_VER;
        reconf.reInitEncodeParams = *self.init_params;
        let st = reconf_fn(self.encoder, &mut reconf);
        if st != NV_ENC_SUCCESS {
            tracing::debug!(
                status = st,
                bitrate_bps = self.bitrate_bps,
                tight_max_qp,
                "nvEncReconfigureEncoder returned non-zero"
            );
        }
    }

    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        self.bitrate_bps = bitrate_bps;
        self.refinement_qp_active = false;
        unsafe {
            self.reconfigure_rc(false);
        }
        Ok(())
    }

    /// Encodes a VRAM-resident `DXGI_FORMAT_NV12` `ID3D11Texture2D` directly with zero CPU copies.
    pub fn encode_nv12_texture(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        self.encode_nv12_texture_with(
            nv12_tex,
            EncodeRequest {
                force_keyframe,
                ltr_refresh: false,
                is_refinement: false,
            },
        )
    }

    /// Encodes a VRAM-resident surface with per-frame refinement QP tightening and RFI loss recovery.
    pub fn encode_nv12_texture_with(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        req: EncodeRequest,
    ) -> Result<EncodedPacket> {
        unsafe {
            // Static desktop refinement: temporarily clamp maxQP={20,22,18} so text edges sharpen
            // crisply on the single idle refinement frame, then restore unconstrained VBR on motion.
            let want_tight_qp = req.is_refinement && !req.force_keyframe && !req.ltr_refresh;
            if want_tight_qp != self.refinement_qp_active && self.supports_dyn_bitrate {
                self.reconfigure_rc(want_tight_qp);
                self.refinement_qp_active = want_tight_qp;
            }

            // Reference Frame Invalidation (RFI): when the viewer asks for an LTR refresh after
            // losing frames, invalidate all frames after the viewer's confirmed timestamp if that
            // reference is still inside our DPB window; otherwise fall back cleanly to an IDR.
            let mut force_keyframe = req.force_keyframe;
            let mut used_rfi = false;
            if req.ltr_refresh && !force_keyframe {
                if self.rfi_enabled {
                    if let (Some(acked), Some(last), Some(inv_fn)) = (
                        self.last_acked_ts,
                        self.last_submitted_ts,
                        self.api.nvEncInvalidateRefFrames,
                    ) {
                        if last >= acked && last.saturating_sub(acked) < self.dpb_depth {
                            let mut all_ok = true;
                            for bad_ts in (acked + 1)..=last {
                                if inv_fn(self.encoder, bad_ts) != NV_ENC_SUCCESS {
                                    all_ok = false;
                                    break;
                                }
                            }
                            if all_ok {
                                used_rfi = true;
                            } else {
                                force_keyframe = true;
                            }
                        } else {
                            force_keyframe = true;
                        }
                    } else {
                        force_keyframe = true;
                    }
                } else {
                    force_keyframe = true;
                }
            }

            let key = nv12_tex.as_raw() as usize;
            let reg_handle = if let Some(&(_, handle)) = self.registered.get(&key) {
                handle
            } else {
                // Keep registered table bounded to pool size.
                if self.registered.len() >= 12 {
                    self.unregister_all();
                }
                let reg_fn = self
                    .api
                    .nvEncRegisterResource
                    .ok_or_else(|| CodecError::Encode("nvEncRegisterResource missing".into()))?;
                let mut reg: NV_ENC_REGISTER_RESOURCE = std::mem::zeroed();
                reg.version = NV_ENC_REGISTER_RESOURCE_VER;
                reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
                reg.width = self.width as u32;
                reg.height = self.height as u32;
                reg.pitch = 0; // Ignored for DirectX textures
                reg.subResourceIndex = 0;
                reg.resourceToRegister = nv12_tex.as_raw();
                reg.bufferFormat = self.input_buffer_format;
                reg.bufferUsage = NV_ENC_INPUT_IMAGE;
                let st = reg_fn(self.encoder, &mut reg);
                if st != NV_ENC_SUCCESS || reg.registeredResource.is_null() {
                    return Err(CodecError::Encode(format!(
                        "nvEncRegisterResource(DX11 NV12) failed: status={st}"
                    )));
                }
                self.registered
                    .insert(key, (nv12_tex.clone(), reg.registeredResource));
                reg.registeredResource
            };

            let map_fn = self
                .api
                .nvEncMapInputResource
                .ok_or_else(|| CodecError::Encode("nvEncMapInputResource missing".into()))?;
            let unmap_fn = self
                .api
                .nvEncUnmapInputResource
                .ok_or_else(|| CodecError::Encode("nvEncUnmapInputResource missing".into()))?;
            let enc_fn = self
                .api
                .nvEncEncodePicture
                .ok_or_else(|| CodecError::Encode("nvEncEncodePicture missing".into()))?;
            let lock_fn = self
                .api
                .nvEncLockBitstream
                .ok_or_else(|| CodecError::Encode("nvEncLockBitstream missing".into()))?;
            let unlock_fn = self
                .api
                .nvEncUnlockBitstream
                .ok_or_else(|| CodecError::Encode("nvEncUnlockBitstream missing".into()))?;

            let mut map: NV_ENC_MAP_INPUT_RESOURCE = std::mem::zeroed();
            map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
            map.registeredResource = reg_handle;
            let st = map_fn(self.encoder, &mut map);
            if st != NV_ENC_SUCCESS || map.mappedResource.is_null() {
                return Err(CodecError::Encode(format!(
                    "nvEncMapInputResource failed: status={st}"
                )));
            }
            let mapped_ptr = map.mappedResource;

            let mut pic: NV_ENC_PIC_PARAMS = std::mem::zeroed();
            pic.version = NV_ENC_PIC_PARAMS_VER;
            pic.inputWidth = self.width as u32;
            pic.inputHeight = self.height as u32;
            pic.inputPitch = self.width as u32;
            pic.inputBuffer = mapped_ptr;
            pic.outputBitstream = self.bitstream_buf;
            pic.bufferFmt = map.mappedBufferFmt;
            pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
            pic.pictureType = if force_keyframe {
                NV_ENC_PIC_TYPE_IDR
            } else {
                NV_ENC_PIC_TYPE_UNKNOWN
            };
            pic.encodePicFlags = if force_keyframe {
                NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
            } else {
                0
            };
            let ts = self.frame_idx as u64;
            pic.frameIdx = self.frame_idx;
            pic.inputTimeStamp = ts;
            pic.inputDuration = 1;
            self.frame_idx = self.frame_idx.wrapping_add(1);

            let enc_st = enc_fn(self.encoder, &mut pic);
            if enc_st != NV_ENC_SUCCESS {
                let _ = unmap_fn(self.encoder, mapped_ptr);
                let detail = Self::last_error_string(&self.api, self.encoder);
                return Err(CodecError::Encode(format!(
                    "nvEncEncodePicture failed: status={enc_st} ({detail})"
                )));
            }

            let mut lock: NV_ENC_LOCK_BITSTREAM = std::mem::zeroed();
            lock.version = NV_ENC_LOCK_BITSTREAM_VER;
            lock.outputBitstream = self.bitstream_buf;
            let lock_st = lock_fn(self.encoder, &mut lock);
            if lock_st != NV_ENC_SUCCESS {
                let _ = unmap_fn(self.encoder, mapped_ptr);
                return Err(CodecError::Encode(format!(
                    "nvEncLockBitstream failed: status={lock_st}"
                )));
            }

            let size = lock.bitstreamSizeInBytes as usize;
            let bytes = if size > 0 && !lock.bitstreamBufferPtr.is_null() {
                Bytes::copy_from_slice(std::slice::from_raw_parts(
                    lock.bitstreamBufferPtr as *const u8,
                    size,
                ))
            } else {
                Bytes::new()
            };
            let is_kf = lock.pictureType == NV_ENC_PIC_TYPE_IDR
                || lock.pictureType == NV_ENC_PIC_TYPE_I;

            let _ = unlock_fn(self.encoder, self.bitstream_buf);
            let _ = unmap_fn(self.encoder, mapped_ptr);

            if bytes.is_empty() {
                return Err(CodecError::Encode("NVENC returned 0-byte bitstream".into()));
            }

            self.last_submitted_ts = Some(ts);
            if is_kf {
                self.last_acked_ts = None;
            }
            let mut pkt = EncodedPacket::new(self.codec, is_kf, bytes);
            if self.rfi_enabled {
                pkt.ltr_token = Some(ts);
                pkt.ltr_refresh = used_rfi && !is_kf;
            }
            Ok(pkt)
        }
    }

    unsafe fn unregister_all(&mut self) {
        if let Some(unreg_fn) = self.api.nvEncUnregisterResource {
            for (_, (_, handle)) in self.registered.drain() {
                let _ = unreg_fn(self.encoder, handle);
            }
        } else {
            self.registered.clear();
        }
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        unsafe {
            self.unregister_all();
            if !self.bitstream_buf.is_null() {
                if let Some(destroy_bs) = self.api.nvEncDestroyBitstreamBuffer {
                    let _ = destroy_bs(self.encoder, self.bitstream_buf);
                }
                self.bitstream_buf = ptr::null_mut();
            }
            if !self.encoder.is_null() {
                if let Some(destroy_enc) = self.api.nvEncDestroyEncoder {
                    let _ = destroy_enc(self.encoder);
                }
                self.encoder = ptr::null_mut();
            }
            let _ = FreeLibrary(self.dll);
        }
    }
}
