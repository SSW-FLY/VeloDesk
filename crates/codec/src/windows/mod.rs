//! Native Windows zero-copy GPU video encoding & decoding pipeline.
//!
//! Automatically routes by active DXGI display adapter PCI vendor ID on the capturer's shared
//! multithreaded `ID3D11Device`:
//! - **NVIDIA (`0x10DE`)**: D3D11 VideoProcessor (BGRA→NV12) → **Native NVENC 12.1** (`nvEncodeAPI64.dll`) → D3D11-MF → CPU MF
//! - **AMD (`0x1002`)**: D3D11 VideoProcessor (BGRA→NV12) → **Native AMD AMF** (`amfrt64.dll`) → D3D11-MF → CPU MF
//! - **Intel / Others**: D3D11 VideoProcessor (BGRA→NV12) → **D3D11 Zero-Copy Media Foundation (QSV)** → CPU MF

pub mod amf;
pub mod d3d11_vp;
pub mod mf;
pub mod nvenc;

pub use mf::{
    bgra_to_nv12_scaled, nv12_to_bgra, WinDecodedD3d11Texture, WindowsMfDecoder, WindowsMfEncoder,
};

use velodesk_capture::windows::{WinD3d11Surface, VENDOR_ID_AMD, VENDOR_ID_NVIDIA};
use velodesk_capture::FrameSurface;
use velodesk_protocol::{ChromaFormat, VideoCodec};

use crate::{CodecError, EncodeRequest, EncodedPacket, EncoderConfig, Result, VideoEncoder};

use self::amf::AmfEncoder;
use self::d3d11_vp::D3D11VideoPreprocessor;
use self::nvenc::NvencEncoder;

enum Backend {
    Nvenc {
        enc: NvencEncoder,
        vp: D3D11VideoPreprocessor,
    },
    Amf {
        enc: AmfEncoder,
        vp: D3D11VideoPreprocessor,
    },
    MfD3d11 {
        enc: WindowsMfEncoder,
        vp: D3D11VideoPreprocessor,
    },
    MfCpu(WindowsMfEncoder),
}

/// Unified Windows zero-copy GPU hardware encoder with seamless runtime fallback.
pub struct WindowsGpuEncoder {
    cfg: EncoderConfig,
    backend: Backend,
    consecutive_hw_errors: u32,
}

unsafe impl Send for WindowsGpuEncoder {}

impl WindowsGpuEncoder {
    pub fn new(cfg: EncoderConfig, surface: Option<&WinD3d11Surface>) -> Result<Self> {
        let even_w = (cfg.width & !1).max(16);
        let even_h = (cfg.height & !1).max(16);
        let enc_cfg = EncoderConfig {
            width: even_w,
            height: even_h,
            ..cfg
        };

        if let Some(s) = surface {
            if let Some(backend) = Self::try_init_gpu_backend(enc_cfg, s) {
                return Ok(Self {
                    cfg: enc_cfg,
                    backend,
                    consecutive_hw_errors: 0,
                });
            }
            tracing::warn!(
                vendor_id = format!("0x{:04X}", s.vendor_id),
                codec = ?enc_cfg.codec,
                width = even_w,
                height = even_h,
                "all Windows D3D11 zero-copy GPU encoders unavailable; falling back to Media Foundation CPU/system pipeline"
            );
        }

        let cpu_mf = WindowsMfEncoder::new(cfg)?;
        Ok(Self {
            cfg: enc_cfg,
            backend: Backend::MfCpu(cpu_mf),
            consecutive_hw_errors: 0,
        })
    }

    fn codec_fallback_order(requested: VideoCodec) -> Vec<VideoCodec> {
        let mut order = Vec::with_capacity(3);
        order.push(requested);
        if requested != VideoCodec::H265 {
            order.push(VideoCodec::H265);
        }
        if requested != VideoCodec::H264 {
            order.push(VideoCodec::H264);
        }
        order
    }

    fn try_init_gpu_backend(cfg: EncoderConfig, surface: &WinD3d11Surface) -> Option<Backend> {
        let codecs = Self::codec_fallback_order(cfg.codec);

        let build_vp = |chroma: ChromaFormat| -> Option<D3D11VideoPreprocessor> {
            let fmt = D3D11VideoPreprocessor::format_for_chroma(chroma);
            match D3D11VideoPreprocessor::new(
                surface.device.clone(),
                surface.context.clone(),
                surface.width as u32,
                surface.height as u32,
                cfg.width as u32,
                cfg.height as u32,
                cfg.fps as u32,
                fmt,
                cfg.full_range,
            ) {
                Ok(vp) => Some(vp),
                Err(e) => {
                    tracing::warn!(?chroma, error = %e, "D3D11VideoPreprocessor init failed");
                    None
                }
            }
        };

        // 1. Vendor-native zero-copy GPU encoder (NVENC on NVIDIA, AMF on AMD).
        match surface.vendor_id {
            VENDOR_ID_NVIDIA => {
                for &codec in &codecs {
                    match NvencEncoder::new(
                        surface.device.clone(),
                        codec,
                        cfg.chroma,
                        cfg.slices_per_frame,
                        cfg.width,
                        cfg.height,
                        cfg.bitrate_bps,
                        cfg.fps,
                        cfg.full_range,
                        cfg.loss_resilient,
                    ) {
                        Ok(enc) => {
                            if let Some(vp) = build_vp(enc.chroma()) {
                                return Some(Backend::Nvenc { vp, enc });
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                ?codec,
                                chroma = ?cfg.chroma,
                                width = cfg.width,
                                height = cfg.height,
                                error = %e,
                                "NVENC candidate failed; trying next"
                            );
                        }
                    }
                }
            }
            VENDOR_ID_AMD => {
                for &codec in &codecs {
                    match AmfEncoder::new(
                        surface.device.clone(),
                        codec,
                        cfg.chroma,
                        cfg.slices_per_frame,
                        cfg.width,
                        cfg.height,
                        cfg.bitrate_bps,
                        cfg.fps,
                        cfg.full_range,
                    ) {
                        Ok(enc) => {
                            if let Some(vp) = build_vp(enc.chroma()) {
                                return Some(Backend::Amf { vp, enc });
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                ?codec,
                                chroma = ?cfg.chroma,
                                width = cfg.width,
                                height = cfg.height,
                                error = %e,
                                "AMD AMF candidate failed; trying next"
                            );
                        }
                    }
                }
            }
            _ => {}
        }

        // 2. D3D11-bound Hardware Media Foundation (Intel QSV & universal DX11 GPU fallback, NV12).
        let vp = build_vp(ChromaFormat::Yuv420)?;
        match WindowsMfEncoder::new_d3d11_hw(cfg, &surface.device) {
            Ok(enc) => Some(Backend::MfD3d11 { vp, enc }),
            Err(e) => {
                tracing::warn!(
                    vendor_id = format!("0x{:04X}", surface.vendor_id),
                    error = %e,
                    "D3D11-bound Media Foundation encoder unavailable"
                );
                None
            }
        }
    }

    fn hot_swap_to_cpu_fallback(&mut self) -> Result<()> {
        tracing::warn!(
            codec = ?self.cfg.codec,
            width = self.cfg.width,
            height = self.cfg.height,
            "Windows zero-copy GPU encoder hit consecutive runtime errors; hot-swapping to Media Foundation fallback"
        );
        let fallback = WindowsMfEncoder::new(self.cfg)?;
        self.backend = Backend::MfCpu(fallback);
        self.consecutive_hw_errors = 0;
        Ok(())
    }
}

impl VideoEncoder for WindowsGpuEncoder {
    fn codec(&self) -> VideoCodec {
        match &self.backend {
            Backend::Nvenc { enc, .. } => enc.codec(),
            Backend::Amf { enc, .. } => enc.codec(),
            Backend::MfD3d11 { enc, .. } => enc.codec(),
            Backend::MfCpu(enc) => enc.codec(),
        }
    }

    fn chroma(&self) -> ChromaFormat {
        match &self.backend {
            Backend::Nvenc { enc, .. } => enc.chroma(),
            Backend::Amf { enc, .. } => enc.chroma(),
            Backend::MfD3d11 { .. } | Backend::MfCpu(_) => ChromaFormat::Yuv420,
        }
    }

    fn output_size(&self) -> (u16, u16) {
        match &self.backend {
            Backend::Nvenc { enc, .. } => enc.output_size(),
            Backend::Amf { enc, .. } => enc.output_size(),
            Backend::MfD3d11 { enc, .. } => enc.output_size(),
            Backend::MfCpu(enc) => enc.output_size(),
        }
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<()> {
        self.cfg.bitrate_bps = bitrate_bps;
        match &mut self.backend {
            Backend::Nvenc { enc, .. } => enc.set_bitrate(bitrate_bps),
            Backend::Amf { enc, .. } => enc.set_bitrate(bitrate_bps),
            Backend::MfD3d11 { enc, .. } => enc.set_bitrate(bitrate_bps),
            Backend::MfCpu(enc) => enc.set_bitrate(bitrate_bps),
        }
    }

    fn supports_ltr(&self) -> bool {
        match &self.backend {
            Backend::Nvenc { enc, .. } => enc.supports_ltr(),
            _ => false,
        }
    }

    fn acknowledge_ltr(&mut self, token: u64) {
        if let Backend::Nvenc { enc, .. } = &mut self.backend {
            enc.acknowledge_ltr(token);
        }
    }

    fn encode_surface(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        self.encode_surface_with(
            surface,
            stride,
            EncodeRequest {
                force_keyframe,
                ltr_refresh: false,
                is_refinement: false,
            },
        )
    }

    fn encode_surface_with(
        &mut self,
        surface: &FrameSurface,
        stride: u32,
        req: EncodeRequest,
    ) -> Result<EncodedPacket> {
        let fallback_kf = req.force_keyframe || req.ltr_refresh;
        match surface {
            FrameSurface::WinD3d11(s) => {
                // If the capturer recreated its D3D11 device (e.g. lock screen / TDR / adapter reset),
                // re-bind the preprocessor and GPU encoder cleanly to the new device before touching VRAM!
                let device_mismatch = match &self.backend {
                    Backend::Nvenc { enc, vp } => !vp.matches(
                        &s.device,
                        s.width as u32,
                        s.height as u32,
                        self.cfg.width as u32,
                        self.cfg.height as u32,
                        D3D11VideoPreprocessor::format_for_chroma(enc.chroma()),
                        self.cfg.full_range,
                    ),
                    Backend::Amf { enc, vp } => !vp.matches(
                        &s.device,
                        s.width as u32,
                        s.height as u32,
                        self.cfg.width as u32,
                        self.cfg.height as u32,
                        D3D11VideoPreprocessor::format_for_chroma(enc.chroma()),
                        self.cfg.full_range,
                    ),
                    Backend::MfD3d11 { vp, .. } => !vp.matches(
                        &s.device,
                        s.width as u32,
                        s.height as u32,
                        self.cfg.width as u32,
                        self.cfg.height as u32,
                        D3D11VideoPreprocessor::format_for_chroma(ChromaFormat::Yuv420),
                        self.cfg.full_range,
                    ),
                    Backend::MfCpu(_) => false,
                };
                if device_mismatch {
                    tracing::info!(
                        src_w = s.width,
                        src_h = s.height,
                        "D3D11 device/surface changed; re-binding Windows zero-copy GPU encoder"
                    );
                    if let Some(new_backend) = Self::try_init_gpu_backend(self.cfg, s) {
                        self.backend = new_backend;
                        self.consecutive_hw_errors = 0;
                    } else {
                        let _ = self.hot_swap_to_cpu_fallback();
                    }
                }

                // Fast zero-copy VRAM path:
                // - NVENC 4:4:4 at 1:1 resolution feeds DXGI BGRA directly into NVENC (0 VP pass!).
                // - Otherwise D3D11 VideoProcessor outputs NV12, 10-bit P010, or scaled BGRA in <0.3ms.
                let gpu_res = match &mut self.backend {
                    Backend::Nvenc { enc, vp } => {
                        if enc.expects_direct_bgra()
                            && s.width == self.cfg.width
                            && s.height == self.cfg.height
                        {
                            Some(enc.encode_nv12_texture_with(&s.texture, req))
                        } else {
                            let converted = vp.convert_bgra_to_nv12(&s.texture)?;
                            Some(enc.encode_nv12_texture_with(&converted, req))
                        }
                    }
                    Backend::Amf { enc, vp } => {
                        let converted = vp.convert_bgra_to_nv12(&s.texture)?;
                        Some(enc.encode_nv12_texture(&converted, fallback_kf))
                    }
                    Backend::MfD3d11 { enc, vp } => {
                        let nv12 = vp.convert_bgra_to_nv12(&s.texture)?;
                        Some(enc.encode_nv12_texture(&nv12, fallback_kf))
                    }
                    Backend::MfCpu(_) => None,
                };

                if let Some(res) = gpu_res {
                    match res {
                        Ok(pkt) => {
                            self.consecutive_hw_errors = 0;
                            return Ok(pkt);
                        }
                        Err(e) => {
                            self.consecutive_hw_errors += 1;
                            if self.consecutive_hw_errors >= 4
                                && self.hot_swap_to_cpu_fallback().is_ok()
                            {
                                let bgra = s.readback_to_bgra().map_err(|re| {
                                    CodecError::Encode(format!("fallback readback: {re}"))
                                })?;
                                return self.encode_bgra(&bgra, (s.width as u32) * 4, true);
                            }
                            return Err(e);
                        }
                    }
                }

                // CPU MF fallback path: lazy Staging readback from VRAM.
                let bgra = s
                    .readback_to_bgra()
                    .map_err(|e| CodecError::Encode(format!("CPU fallback readback: {e}")))?;
                self.encode_bgra(&bgra, (s.width as u32) * 4, fallback_kf)
            }
            FrameSurface::CpuBgra(bgra) => self.encode_bgra(bgra, stride, fallback_kf),
        }
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: u32,
        force_keyframe: bool,
    ) -> Result<EncodedPacket> {
        if !matches!(self.backend, Backend::MfCpu(_)) {
            self.hot_swap_to_cpu_fallback()?;
        }
        match &mut self.backend {
            Backend::MfCpu(enc) => enc.encode_bgra(bgra, stride, force_keyframe),
            _ => Err(CodecError::Encode("failed to switch to CPU MF backend".into())),
        }
    }
}
