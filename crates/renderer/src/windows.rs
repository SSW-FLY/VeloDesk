//! Native Windows D3D11 + DirectComposition Flip-Discard (MPO) zero-copy GPU renderer.
//!
//! - Shares a multithreaded `ID3D11Device` directly with `WindowsMfDecoder` (D3D11VA) so decoded
//!   NV12 textures are bound straight as `R8_UNORM` + `R8G8_UNORM` `ID3D11ShaderResourceView`s
//!   with **0 CPU copies**.
//! - Presents via `IDCompositionDevice` + `CreateSwapChainForComposition` (`DXGI_SWAP_EFFECT_FLIP_DISCARD`,
//!   `BufferCount = 3`, `SetMaximumFrameLatency(1)`, `topmost = false`) underneath the transparent
//!   WebView2 HUD so Windows DWM promotes the 4K@60/120fps video to Multi-Plane Overlay (MPO).
//! - Compiles embedded HLSL SM5.0 shader at runtime via `D3DCompile` (BT.709 Video Range +
//!   AMD FidelityFX CAS 5-tap contrast adaptive sharpening + aspect-preserving letterboxing).
//! - Provides 0ms native Win32 hardware cursor (`CreateIconIndirect` + `WM_SETCURSOR`) and
//!   sub-millisecond Raw Input (`WM_INPUT`) mouse/keyboard forwarding straight into Rust.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use velodesk_codec::{DecodedFrame, DecodedPixelFormat, DecodedSurface, DecoderDeviceTarget};
use velodesk_protocol::{CursorUpdate, InputEvent};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_SDK_VERSION, D3D11_SAMPLER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, ScreenToClient, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, GetClientRect, GetCursorPos, GetForegroundWindow, LoadCursorW,
    SetCursor, ShowCursor, HCURSOR, HICON, ICONINFO, IDC_ARROW, RI_KEY_BREAK, RI_KEY_E0,
    RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP,
    RI_MOUSE_WHEEL, WM_INPUT, WM_SETCURSOR,
};

use crate::{HudHitRect, InputCallback, RendererError, Result};

const SUBCLASS_ID: usize = 0x5644_4D33; // "VDM3"

const HLSL_SHADER: &str = r#"
cbuffer VdUniforms : register(b0) {
    float4 contentRect;
    float2 invVideoSize;
    float  casSharpness;
    uint   pixelFormat; // 0=NV12_Studio, 1=BGRA8, 2=P010_Studio, 3=NV12_Full, 4=P010_Full
    float2 videoSize;
    float2 contentPxSize;
};

Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
Texture2D<float4> texRgba : register(t2);
SamplerState linSampler : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    float2 p = float2((vid == 1) ? 3.0 : -1.0, (vid == 2) ? -3.0 : 1.0);
    VSOut o;
    o.pos = float4(p, 0.0, 1.0);
    o.uv = float2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return o;
}

float3 yuv_bt709_to_rgb(float y, float2 uv) {
    float r = y + 1.5748 * uv.y;
    float g = y - 0.18732427 * uv.x - 0.46812427 * uv.y;
    float b = y + 1.8556 * uv.x;
    return saturate(float3(r, g, b));
}

float3 sample_video(float2 vuv) {
    if (pixelFormat == 1u) {
        return texRgba.Sample(linSampler, vuv).rgb;
    }
    float rawY = texY.Sample(linSampler, vuv).r;
    float2 rawUV = texUV.Sample(linSampler, vuv).rg;
    float y;
    float2 uv;
    if (pixelFormat == 2u) {
        // 10-bit P010 Studio (64..940 Y, 64..960 UV shifted left 6 bits in R16/R16G16 UNORM)
        y = (rawY - 0.062500954) * 1.16893194;
        uv = (rawUV - float2(0.50000763, 0.50000763)) * 1.14283970;
    } else if (pixelFormat == 3u) {
        // 8-bit NV12 Full Range (0..255)
        y = rawY;
        uv = rawUV - float2(0.50196078, 0.50196078);
    } else if (pixelFormat == 4u) {
        // 10-bit P010 Full Range (0..1023 shifted left 6 bits -> max 65472/65535)
        y = rawY * 1.00096224;
        uv = (rawUV - float2(0.50000763, 0.50000763)) * 1.00096224;
    } else {
        // 8-bit NV12 Studio (16..235 Y, 16..240 UV)
        y = (rawY - 0.06274510) * 1.16438356;
        uv = (rawUV - float2(0.50196078, 0.50196078)) * 1.13839286;
    }
    return yuv_bt709_to_rgb(y, uv);
}

float3 sample_catmull_rom(float2 vuv) {
    float2 samplePos = vuv * videoSize;
    float2 texPos1 = floor(samplePos - 0.5) + 0.5;
    float2 f = samplePos - texPos1;
    float2 w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    float2 w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    float2 w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    float2 w3 = f * f * (-0.5 + 0.5 * f);
    float2 w12 = w1 + w2;
    float2 offset12 = w2 / max(w12, float2(1e-5, 1e-5));

    float2 tc0 = (texPos1 - 1.0) * invVideoSize;
    float2 tc3 = (texPos1 + 2.0) * invVideoSize;
    float2 tc12 = (texPos1 + offset12) * invVideoSize;

    float3 sum =
        sample_video(float2(tc12.x, tc0.y))  * (w12.x * w0.y) +
        sample_video(float2(tc0.x,  tc12.y)) * (w0.x  * w12.y) +
        sample_video(float2(tc12.x, tc12.y)) * (w12.x * w12.y) +
        sample_video(float2(tc3.x,  tc12.y)) * (w3.x  * w12.y) +
        sample_video(float2(tc12.x, tc3.y))  * (w12.x * w3.y);
    float wSum = w12.x * w0.y + w0.x * w12.y + w12.x * w12.y + w3.x * w12.y + w12.x * w3.y;
    return saturate(sum / max(wSum, 1e-5));
}

float3 apply_ign_dither(float3 rgb, float2 fragXY) {
    float ign = frac(52.9829189 * frac(dot(fragXY, float2(0.06711056, 0.00583715))));
    return saturate(rgb + float3((ign - 0.5) / 255.0, (ign - 0.5) / 255.0, (ign - 0.5) / 255.0));
}

float4 ps_main(VSOut i) : SV_Target {
    float2 vuv = (i.uv - contentRect.xy) / max(contentRect.zw, float2(1e-5, 1e-5));
    if (vuv.x < 0.0 || vuv.x > 1.0 || vuv.y < 0.0 || vuv.y > 1.0) {
        return float4(0.0, 0.0, 0.0, 1.0);
    }

    bool isScaled = (abs(contentPxSize.x - videoSize.x) > 1.5)
                 || (abs(contentPxSize.y - videoSize.y) > 1.5);
    float3 e = isScaled ? sample_catmull_rom(vuv) : sample_video(vuv);
    float3 outRgb = e;
    if (casSharpness > 0.01) {
        // AMD FidelityFX CAS (Contrast Adaptive Sharpening) 5-tap single-pass filter.
        float2 dx = float2(invVideoSize.x, 0.0);
        float2 dy = float2(0.0, invVideoSize.y);
        float3 b = sample_video(vuv - dy);
        float3 d = sample_video(vuv - dx);
        float3 f = sample_video(vuv + dx);
        float3 h = sample_video(vuv + dy);

        float3 mn = min(min(min(b, d), min(f, h)), e);
        float3 mx = max(max(max(b, d), max(f, h)), e);
        float3 amp = saturate(min(mn, 1.0 - mx) / max(mx, float3(1e-5, 1e-5, 1e-5)));
        float effSharp = isScaled ? (casSharpness * 0.65) : casSharpness;
        float peak = -1.0 / lerp(8.0, 5.0, saturate(effSharp));
        float3 w = sqrt(amp) * peak;

        outRgb = saturate((e + (b + d + f + h) * w) / (1.0 + 4.0 * w));
    }

    if (pixelFormat != 1u || isScaled || casSharpness > 0.01) {
        outRgb = apply_ign_dither(outRgb, i.pos.xy);
    }
    return float4(outRgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct VdUniforms {
    content_rect: [f32; 4],
    inv_video_size: [f32; 2],
    cas_sharpness: f32,
    pixel_format: u32,
    video_size: [f32; 2],
    content_px_size: [f32; 2],
}

fn compute_content_rect(vw: f32, vh: f32, ww: f32, wh: f32) -> [f32; 4] {
    if vw <= 0.0 || vh <= 0.0 || ww <= 0.0 || wh <= 0.0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let va = vw / vh;
    let wa = ww / wh;
    if va > wa {
        let sy = wa / va;
        [0.0, (1.0 - sy) * 0.5, 1.0, sy]
    } else {
        let sx = va / wa;
        [(1.0 - sx) * 0.5, 0.0, sx, 1.0]
    }
}

/// Maps Windows PS/2 Set 1 hardware scan code + E0 extended flag to USB HID Usage ID.
fn scancode_set1_to_hid(make: u16, e0: bool) -> u32 {
    if e0 {
        return match make {
            0x1C => 0x28, // Numpad Enter -> Enter
            0x1D => 0xE4, // Right Ctrl
            0x38 => 0xE6, // Right Alt
            0x47 => 0x4A, // Home
            0x48 => 0x52, // Up
            0x49 => 0x4B, // PageUp
            0x4B => 0x50, // Left
            0x4D => 0x4F, // Right
            0x4F => 0x4D, // End
            0x50 => 0x51, // Down
            0x51 => 0x4E, // PageDown
            0x52 => 0x49, // Insert
            0x53 => 0x4C, // Delete
            0x5B => 0xE3, // Left Win/Meta
            0x5C => 0xE7, // Right Win/Meta
            _ => 0,
        };
    }
    match make {
        0x01 => 0x29, // Esc
        0x02 => 0x1E, // 1
        0x03 => 0x1F, // 2
        0x04 => 0x20, // 3
        0x05 => 0x21, // 4
        0x06 => 0x22, // 5
        0x07 => 0x23, // 6
        0x08 => 0x24, // 7
        0x09 => 0x25, // 8
        0x0A => 0x26, // 9
        0x0B => 0x27, // 0
        0x0C => 0x2D, // Minus
        0x0D => 0x2E, // Equal
        0x0E => 0x2A, // Backspace
        0x0F => 0x2B, // Tab
        0x10 => 0x14, // Q
        0x11 => 0x1A, // W
        0x12 => 0x08, // E
        0x13 => 0x15, // R
        0x14 => 0x17, // T
        0x15 => 0x1C, // Y
        0x16 => 0x18, // U
        0x17 => 0x0C, // I
        0x18 => 0x12, // O
        0x19 => 0x13, // P
        0x1A => 0x2F, // [
        0x1B => 0x30, // ]
        0x1C => 0x28, // Enter
        0x1D => 0xE0, // Left Ctrl
        0x1E => 0x04, // A
        0x1F => 0x16, // S
        0x20 => 0x07, // D
        0x21 => 0x09, // F
        0x22 => 0x0A, // G
        0x23 => 0x0B, // H
        0x24 => 0x0D, // J
        0x25 => 0x0E, // K
        0x26 => 0x0F, // L
        0x27 => 0x33, // ;
        0x28 => 0x34, // '
        0x29 => 0x35, // `
        0x2A => 0xE1, // Left Shift
        0x2B => 0x31, // \
        0x2C => 0x1D, // Z
        0x2D => 0x1B, // X
        0x2E => 0x06, // C
        0x2F => 0x19, // V
        0x30 => 0x05, // B
        0x31 => 0x11, // N
        0x32 => 0x10, // M
        0x33 => 0x36, // ,
        0x34 => 0x37, // .
        0x35 => 0x38, // /
        0x36 => 0xE5, // Right Shift
        0x38 => 0xE2, // Left Alt
        0x39 => 0x2C, // Space
        0x3A => 0x39, // CapsLock
        0x3B => 0x3A, // F1
        0x3C => 0x3B, // F2
        0x3D => 0x3C, // F3
        0x3E => 0x3D, // F4
        0x3F => 0x3E, // F5
        0x40 => 0x3F, // F6
        0x41 => 0x40, // F7
        0x42 => 0x41, // F8
        0x43 => 0x42, // F9
        0x44 => 0x43, // F10
        0x57 => 0x44, // F11
        0x58 => 0x45, // F12
        _ => 0,
    }
}

unsafe fn current_win_mods() -> u8 {
    let down = |vk: i32| (GetAsyncKeyState(vk) as u16 & 0x8000) != 0;
    let mut m = 0u8;
    if down(0x10) { m |= 1; } // VK_SHIFT
    if down(0x11) { m |= 2; } // VK_CONTROL
    if down(0x12) { m |= 4; } // VK_MENU
    if down(0x5B) || down(0x5C) { m |= 8; } // VK_LWIN / VK_RWIN
    m
}

struct SharedState {
    active: AtomicBool,
    vsync_smooth: AtomicBool,
    cas_bits: AtomicU32,
    video_w: AtomicU32,
    video_h: AtomicU32,
    hud_rect: Mutex<HudHitRect>,
    input_cb: Mutex<Option<InputCallback>>,
    cursor_state: Mutex<WinCursorState>,
}

struct WinCursorState {
    cache: HashMap<u64, HCURSOR>,
    active_cursor: Option<HCURSOR>,
    hidden: bool,
}

unsafe impl Send for WinCursorState {}

impl Drop for WinCursorState {
    fn drop(&mut self) {
        unsafe {
            for (_, h) in self.cache.drain() {
                let _ = DestroyIcon(HICON(h.0));
            }
        }
    }
}

unsafe extern "system" fn subclass_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    ref_data: usize,
) -> LRESULT {
    if ref_data != 0 {
        let state = &*(ref_data as *const SharedState);
        if state.active.load(Ordering::Relaxed) {
            if msg == WM_SETCURSOR && (lparam.0 & 0xFFFF) == 1 {
                // HTCLIENT: apply remote OS hardware cursor at 0ms latency (unless over HUD).
                if let Ok(cs) = state.cursor_state.lock() {
                    if let Some(hc) = cs.active_cursor {
                        SetCursor(hc);
                        return LRESULT(1);
                    }
                }
            } else if msg == WM_INPUT && GetForegroundWindow() == hwnd {
                handle_raw_input(hwnd, HRAWINPUT(lparam.0 as *mut c_void), state);
            }
        }
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

unsafe fn handle_raw_input(hwnd: HWND, hraw: HRAWINPUT, state: &SharedState) {
    let cb_opt = state.input_cb.lock().ok().and_then(|g| g.clone());
    let Some(cb) = cb_opt else {
        return;
    };

    let mut raw: RAWINPUT = std::mem::zeroed();
    let mut size = size_of::<RAWINPUT>() as u32;
    let copied = GetRawInputData(
        hraw,
        RID_INPUT,
        Some(&mut raw as *mut RAWINPUT as *mut c_void),
        &mut size,
        size_of::<RAWINPUTHEADER>() as u32,
    );
    if copied == u32::MAX || copied < size_of::<RAWINPUTHEADER>() as u32 {
        return;
    }

    if raw.header.dwType == RIM_TYPEMOUSE.0 {
        let mouse = raw.data.mouse;
        let mut pt = POINT::default();
        let mut rc = RECT::default();
        if GetCursorPos(&mut pt).is_ok()
            && ScreenToClient(hwnd, &mut pt).as_bool()
            && GetClientRect(hwnd, &mut rc).is_ok()
        {
            let ww = (rc.right - rc.left).max(1) as f32;
            let wh = (rc.bottom - rc.top).max(1) as f32;
            let x = pt.x as f32;
            let y = pt.y as f32;

            // Skip forwarding clicks/moves when cursor is inside the floating HUD bar.
            let over_hud = state
                .hud_rect
                .lock()
                .map(|h| {
                    h.visible
                        && x >= h.x
                        && x <= h.x + h.width
                        && y >= h.y
                        && y <= h.y + h.height
                })
                .unwrap_or(false);
            if over_hud {
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(arrow);
                }
                return;
            }

            if x >= 0.0 && y >= 0.0 && x <= ww && y <= wh {
                if mouse.lLastX != 0 || mouse.lLastY != 0 {
                    let vw = state.video_w.load(Ordering::Relaxed) as f32;
                    let vh = state.video_h.load(Ordering::Relaxed) as f32;
                    let cr = compute_content_rect(vw, vh, ww, wh);
                    let vx = cr[0] * ww;
                    let vy = cr[1] * wh;
                    let vrw = (cr[2] * ww).max(1.0);
                    let vrh = (cr[3] * wh).max(1.0);
                    let nx = ((x - vx) / vrw).clamp(0.0, 1.0);
                    let ny = ((y - vy) / vrh).clamp(0.0, 1.0);
                    cb(InputEvent::MouseMoveAbs {
                        display_id: 0,
                        x_norm: (nx * 65535.0).round() as u16,
                        y_norm: (ny * 65535.0).round() as u16,
                    });
                }

                let bf = mouse.Anonymous.Anonymous.usButtonFlags as u32;
                if (bf & RI_MOUSE_LEFT_BUTTON_DOWN) != 0 {
                    cb(InputEvent::MouseButton { button: 1, pressed: true });
                }
                if (bf & RI_MOUSE_LEFT_BUTTON_UP) != 0 {
                    cb(InputEvent::MouseButton { button: 1, pressed: false });
                }
                if (bf & RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
                    cb(InputEvent::MouseButton { button: 2, pressed: true });
                }
                if (bf & RI_MOUSE_MIDDLE_BUTTON_UP) != 0 {
                    cb(InputEvent::MouseButton { button: 2, pressed: false });
                }
                if (bf & RI_MOUSE_RIGHT_BUTTON_DOWN) != 0 {
                    cb(InputEvent::MouseButton { button: 3, pressed: true });
                }
                if (bf & RI_MOUSE_RIGHT_BUTTON_UP) != 0 {
                    cb(InputEvent::MouseButton { button: 3, pressed: false });
                }
                if (bf & RI_MOUSE_WHEEL) != 0 {
                    let delta = mouse.Anonymous.Anonymous.usButtonData as i16;
                    cb(InputEvent::MouseWheel {
                        dx: 0,
                        dy: delta,
                        smooth: false,
                    });
                }
            }
        }
    } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        let kb = raw.data.keyboard;
        let e0 = (kb.Flags as u32 & RI_KEY_E0) != 0;
        let pressed = (kb.Flags as u32 & RI_KEY_BREAK) == 0;
        let hid = scancode_set1_to_hid(kb.MakeCode, e0);
        if hid != 0 {
            let mods = current_win_mods();
            cb(InputEvent::Key {
                scancode: hid,
                pressed,
                modifiers: mods,
            });
        }
    }
}

pub struct WindowsDCompRenderer {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    dcomp_visual: IDCompositionVisual,
    swapchain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    swap_w: u32,
    swap_h: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    /// Cached zero-copy NV12/P010 SRVs keyed by `(texture_ptr, DecodedPixelFormat)`.
    srv_cache: HashMap<(usize, u8), (ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    /// Cached zero-copy BGRA8 SRVs keyed by `texture_ptr`.
    bgra_srv_cache: HashMap<usize, (ID3D11Texture2D, ID3D11ShaderResourceView)>,
    /// Reusable CPU-fallback NV12/BGRA upload textures (only allocated if CPU decode fallback fires).
    cpu_tex_y: Option<(u16, u16, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    cpu_tex_uv: Option<(u16, u16, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    cpu_tex_bgra: Option<(u16, u16, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    shared: Arc<SharedState>,
    raw_input_registered: bool,
    subclass_installed: bool,
}

unsafe impl Send for WindowsDCompRenderer {}
unsafe impl Sync for WindowsDCompRenderer {}

struct D3D11GpuPipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dcomp_device: IDCompositionDevice,
    dcomp_target: IDCompositionTarget,
    dcomp_visual: IDCompositionVisual,
    swapchain: IDXGISwapChain1,
    rtv: ID3D11RenderTargetView,
    swap_w: u32,
    swap_h: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
}

impl WindowsDCompRenderer {
    unsafe fn init_gpu_pipeline(hwnd: HWND) -> Result<D3D11GpuPipeline> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| RendererError::Init(format!("D3D11CreateDevice failed: {e}")))?;

        let device = device.ok_or_else(|| RendererError::Init("null ID3D11Device".into()))?;
        let context =
            context.ok_or_else(|| RendererError::Init("null ID3D11DeviceContext".into()))?;

        if let Ok(mt) = device.cast::<ID3D10Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let dxgi_dev: IDXGIDevice = device
            .cast()
            .map_err(|e| RendererError::Init(format!("cast IDXGIDevice: {e}")))?;
        let adapter = dxgi_dev
            .GetAdapter()
            .map_err(|e| RendererError::Init(format!("GetAdapter: {e}")))?;
        let factory: IDXGIFactory2 = adapter
            .GetParent()
            .map_err(|e| RendererError::Init(format!("GetParent IDXGIFactory2: {e}")))?;

        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let init_w = (rc.right - rc.left).max(16) as u32;
        let init_h = (rc.bottom - rc.top).max(16) as u32;

        let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: init_w,
            Height: init_h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };

        let swapchain = factory
            .CreateSwapChainForComposition(&device, &sc_desc, None)
            .map_err(|e| {
                RendererError::Init(format!("CreateSwapChainForComposition failed: {e}"))
            })?;

        if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
            let _ = sc2.SetMaximumFrameLatency(1);
        }

        // Attach DirectComposition visual UNDERNEATH WebView2 (topmost = false)!
        let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&dxgi_dev)
            .map_err(|e| RendererError::Init(format!("DCompositionCreateDevice: {e}")))?;
        let dcomp_target = dcomp_device
            .CreateTargetForHwnd(hwnd, false)
            .map_err(|e| RendererError::Init(format!("CreateTargetForHwnd: {e}")))?;
        let dcomp_visual = dcomp_device
            .CreateVisual()
            .map_err(|e| RendererError::Init(format!("CreateVisual: {e}")))?;
        dcomp_target
            .SetRoot(&dcomp_visual)
            .map_err(|e| RendererError::Init(format!("SetRoot: {e}")))?;
        dcomp_device
            .Commit()
            .map_err(|e| RendererError::Init(format!("Commit: {e}")))?;

        let (vs, ps) = Self::compile_shaders(&device)?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler = None;
        device
            .CreateSamplerState(&samp_desc, Some(&mut sampler))
            .map_err(|e| RendererError::Init(format!("CreateSamplerState: {e}")))?;
        let sampler =
            sampler.ok_or_else(|| RendererError::Init("null ID3D11SamplerState".into()))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: ((size_of::<VdUniforms>() + 15) & !15) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cbuf = None;
        device
            .CreateBuffer(&cb_desc, None, Some(&mut cbuf))
            .map_err(|e| RendererError::Init(format!("CreateBuffer cbuf: {e}")))?;
        let cbuf = cbuf.ok_or_else(|| RendererError::Init("null cbuf".into()))?;

        let rtv = Self::create_backbuffer_rtv(&device, &swapchain)?;
        Ok(D3D11GpuPipeline {
            device,
            context,
            dcomp_device,
            dcomp_target,
            dcomp_visual,
            swapchain,
            rtv,
            swap_w: init_w,
            swap_h: init_h,
            vs,
            ps,
            sampler,
            cbuf,
        })
    }

    unsafe fn rebuild_gpu_pipeline(&mut self) -> Result<()> {
        tracing::warn!("D3D11 device lost/reset detected; rebuilding GPU + DirectComposition pipeline");
        self.srv_cache.clear();
        self.bgra_srv_cache.clear();
        self.cpu_tex_y = None;
        self.cpu_tex_uv = None;
        self.cpu_tex_bgra = None;
        self.rtv = None;

        let gpu = Self::init_gpu_pipeline(self.hwnd)?;
        self.device = gpu.device;
        self.context = gpu.context;
        self.dcomp_device = gpu.dcomp_device;
        self._dcomp_target = gpu.dcomp_target;
        self.dcomp_visual = gpu.dcomp_visual;
        self.swapchain = gpu.swapchain;
        self.rtv = Some(gpu.rtv);
        self.swap_w = gpu.swap_w;
        self.swap_h = gpu.swap_h;
        self.vs = gpu.vs;
        self.ps = gpu.ps;
        self.sampler = gpu.sampler;
        self.cbuf = gpu.cbuf;

        if self.shared.active.load(Ordering::Relaxed) {
            let _ = self.dcomp_visual.SetContent(&self.swapchain);
            let _ = self.dcomp_device.Commit();
        }
        Ok(())
    }

    pub fn attach(raw_hwnd: isize) -> Result<Self> {
        unsafe {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            if hwnd.0.is_null() {
                return Err(RendererError::Init("null HWND passed to WindowsDCompRenderer".into()));
            }
            let gpu = Self::init_gpu_pipeline(hwnd)?;
            let shared = Arc::new(SharedState {
                active: AtomicBool::new(false),
                vsync_smooth: AtomicBool::new(false),
                cas_bits: AtomicU32::new(0.45f32.to_bits()),
                video_w: AtomicU32::new(0),
                video_h: AtomicU32::new(0),
                hud_rect: Mutex::new(HudHitRect::default()),
                input_cb: Mutex::new(None),
                cursor_state: Mutex::new(WinCursorState {
                    cache: HashMap::with_capacity(32),
                    active_cursor: None,
                    hidden: false,
                }),
            });

            let subclass_ptr = Arc::as_ptr(&shared) as usize;
            let subclass_installed =
                SetWindowSubclass(hwnd, Some(subclass_wndproc), SUBCLASS_ID, subclass_ptr)
                    .as_bool();

            let raw_devices = [
                RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02, // Mouse
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
                RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x06, // Keyboard
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
            ];
            let raw_input_registered =
                RegisterRawInputDevices(&raw_devices, size_of::<RAWINPUTDEVICE>() as u32).is_ok();

            tracing::info!(
                init_w = gpu.swap_w,
                init_h = gpu.swap_h,
                subclass_installed,
                raw_input_registered,
                "Windows D3D11 DirectComposition Flip-Discard MPO + CAS renderer ready"
            );

            Ok(Self {
                hwnd,
                device: gpu.device,
                context: gpu.context,
                dcomp_device: gpu.dcomp_device,
                _dcomp_target: gpu.dcomp_target,
                dcomp_visual: gpu.dcomp_visual,
                swapchain: gpu.swapchain,
                rtv: Some(gpu.rtv),
                swap_w: gpu.swap_w,
                swap_h: gpu.swap_h,
                vs: gpu.vs,
                ps: gpu.ps,
                sampler: gpu.sampler,
                cbuf: gpu.cbuf,
                srv_cache: HashMap::with_capacity(6),
                bgra_srv_cache: HashMap::with_capacity(6),
                cpu_tex_y: None,
                cpu_tex_uv: None,
                cpu_tex_bgra: None,
                shared,
                raw_input_registered,
                subclass_installed,
            })
        }
    }

    unsafe fn compile_shaders(
        device: &ID3D11Device,
    ) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
        let src = HLSL_SHADER.as_bytes();
        let mut vs_blob = None;
        let mut err_blob = None;
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(b"vs_main\0".as_ptr()),
            PCSTR(b"vs_5_0\0".as_ptr()),
            0,
            0,
            &mut vs_blob,
            Some(&mut err_blob),
        )
        .map_err(|e| RendererError::Init(format!("D3DCompile vs_5_0 failed: {e}")))?;
        let vs_blob = vs_blob.ok_or_else(|| RendererError::Init("null vs_blob".into()))?;
        let vs_bytes = std::slice::from_raw_parts(
            vs_blob.GetBufferPointer() as *const u8,
            vs_blob.GetBufferSize(),
        );
        let mut vs = None;
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs))
            .map_err(|e| RendererError::Init(format!("CreateVertexShader: {e}")))?;
        let vs = vs.ok_or_else(|| RendererError::Init("null vertex shader".into()))?;

        let mut ps_blob = None;
        let mut ps_err = None;
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(b"ps_main\0".as_ptr()),
            PCSTR(b"ps_5_0\0".as_ptr()),
            0,
            0,
            &mut ps_blob,
            Some(&mut ps_err),
        )
        .map_err(|e| RendererError::Init(format!("D3DCompile ps_5_0 failed: {e}")))?;
        let ps_blob = ps_blob.ok_or_else(|| RendererError::Init("null ps_blob".into()))?;
        let ps_bytes = std::slice::from_raw_parts(
            ps_blob.GetBufferPointer() as *const u8,
            ps_blob.GetBufferSize(),
        );
        let mut ps = None;
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .map_err(|e| RendererError::Init(format!("CreatePixelShader: {e}")))?;
        let ps = ps.ok_or_else(|| RendererError::Init("null pixel shader".into()))?;

        Ok((vs, ps))
    }

    unsafe fn create_backbuffer_rtv(
        device: &ID3D11Device,
        swapchain: &IDXGISwapChain1,
    ) -> Result<ID3D11RenderTargetView> {
        let backbuf: ID3D11Texture2D = swapchain
            .GetBuffer(0)
            .map_err(|e| RendererError::Render(format!("SwapChain GetBuffer(0): {e}")))?;
        let mut rtv = None;
        device
            .CreateRenderTargetView(&backbuf, None, Some(&mut rtv))
            .map_err(|e| RendererError::Render(format!("CreateRenderTargetView: {e}")))?;
        rtv.ok_or_else(|| RendererError::Render("null RTV".into()))
    }

    unsafe fn sync_swapchain_size(&mut self) -> Result<()> {
        let mut rc = RECT::default();
        if GetClientRect(self.hwnd, &mut rc).is_err() {
            return Ok(());
        }
        let w = (rc.right - rc.left).max(16) as u32;
        let h = (rc.bottom - rc.top).max(16) as u32;
        if w == self.swap_w && h == self.swap_h && self.rtv.is_some() {
            return Ok(());
        }
        self.rtv = None;
        self.context.OMSetRenderTargets(None, None);
        self.swapchain
            .ResizeBuffers(
                0,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
            )
            .map_err(|e| RendererError::Render(format!("ResizeBuffers({w}x{h}): {e}")))?;
        self.rtv = Some(Self::create_backbuffer_rtv(&self.device, &self.swapchain)?);
        self.swap_w = w;
        self.swap_h = h;
        Ok(())
    }

    pub fn renderer_name(&self) -> &'static str {
        "D3D11 DirectComposition + CAS"
    }

    pub fn decoder_device_target(&self) -> DecoderDeviceTarget {
        DecoderDeviceTarget {
            d3d11_device: Some(self.device.clone()),
        }
    }

    pub fn set_active(&self, active: bool) {
        self.shared.active.store(active, Ordering::Relaxed);
        unsafe {
            if active {
                let _ = self.dcomp_visual.SetContent(&self.swapchain);
            } else {
                let _ = self.dcomp_visual.SetContent(None);
                self.reset_cursor();
            }
            let _ = self.dcomp_device.Commit();
        }
    }

    pub fn set_cas_sharpness(&self, sharpness: f32) {
        self.shared
            .cas_bits
            .store(sharpness.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_vsync_smooth(&self, smooth: bool) {
        self.shared.vsync_smooth.store(smooth, Ordering::Relaxed);
    }

    pub fn set_hud_rect(&self, rect: HudHitRect) {
        if let Ok(mut g) = self.shared.hud_rect.lock() {
            *g = rect;
        }
    }

    pub fn set_input_callback(&self, cb: Option<InputCallback>) {
        if let Ok(mut g) = self.shared.input_cb.lock() {
            *g = cb;
        }
    }

    pub fn present(&mut self, frame: &DecodedFrame) -> Result<()> {
        unsafe {
            self.sync_swapchain_size()?;
            let Some(rtv) = self.rtv.clone() else {
                return Err(RendererError::Render("missing backbuffer RTV".into()));
            };

            self.shared
                .video_w
                .store(frame.width as u32, Ordering::Relaxed);
            self.shared
                .video_h
                .store(frame.height as u32, Ordering::Relaxed);

            let (pixel_format, srv_y, srv_uv, srv_rgba) = match &frame.surface {
                DecodedSurface::WinD3d11(tex_wrap) => {
                    if tex_wrap.device.as_raw() != self.device.as_raw() {
                        return Err(RendererError::Render(
                            "decoded texture belongs to stale D3D11 device".into(),
                        ));
                    }
                    if frame.format == DecodedPixelFormat::Bgra {
                        let key = tex_wrap.texture.as_raw() as usize;
                        if self.bgra_srv_cache.len() >= 12 && !self.bgra_srv_cache.contains_key(&key) {
                            self.bgra_srv_cache.clear();
                        }
                        let srgba = if let Some((_, cached)) = self.bgra_srv_cache.get(&key) {
                            cached.clone()
                        } else {
                            let bgra_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                    },
                                },
                            };
                            let mut srgba = None;
                            self.device
                                .CreateShaderResourceView(
                                    &tex_wrap.texture,
                                    Some(&bgra_desc),
                                    Some(&mut srgba),
                                )
                                .map_err(|e| RendererError::Render(format!("BGRA SRV: {e}")))?;
                            let srgba =
                                srgba.ok_or_else(|| RendererError::Render("null BGRA SRV".into()))?;
                            self.bgra_srv_cache
                                .insert(key, (tex_wrap.texture.clone(), srgba.clone()));
                            srgba
                        };
                        (1u32, None, None, Some(srgba))
                    } else {
                        let key = (tex_wrap.texture.as_raw() as usize, frame.format as u8);
                        if self.srv_cache.len() >= 12 && !self.srv_cache.contains_key(&key) {
                            self.srv_cache.clear();
                        }
                        let (sy, suv) = if let Some((_, sy, suv)) = self.srv_cache.get(&key) {
                            (sy.clone(), suv.clone())
                        } else {
                            let (y_fmt, uv_fmt) = if frame.format == DecodedPixelFormat::P010 {
                                (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
                            } else {
                                (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
                            };
                            let y_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                                Format: y_fmt,
                                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                    },
                                },
                            };
                            let uv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                                Format: uv_fmt,
                                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_SRV {
                                        MostDetailedMip: 0,
                                        MipLevels: 1,
                                    },
                                },
                            };
                            let mut sy = None;
                            let mut suv = None;
                            self.device
                                .CreateShaderResourceView(&tex_wrap.texture, Some(&y_desc), Some(&mut sy))
                                .map_err(|e| RendererError::Render(format!("Y SRV: {e}")))?;
                            self.device
                                .CreateShaderResourceView(&tex_wrap.texture, Some(&uv_desc), Some(&mut suv))
                                .map_err(|e| RendererError::Render(format!("UV SRV: {e}")))?;
                            let sy = sy.ok_or_else(|| RendererError::Render("null Y SRV".into()))?;
                            let suv = suv.ok_or_else(|| RendererError::Render("null UV SRV".into()))?;
                            self.srv_cache
                                .insert(key, (tex_wrap.texture.clone(), sy.clone(), suv.clone()));
                            (sy, suv)
                        };
                        let fmt_code = match (frame.format, frame.full_range) {
                            (DecodedPixelFormat::P010, true) => 4u32,
                            (DecodedPixelFormat::P010, false) => 2u32,
                            (_, true) => 3u32,
                            (_, false) => 0u32,
                        };
                        (fmt_code, Some(sy), Some(suv), None)
                    }
                }
                DecodedSurface::Cpu(bytes) => {
                    if frame.format == DecodedPixelFormat::Nv12 {
                        let (sy, suv) = self.upload_cpu_nv12(bytes, frame.width, frame.height)?;
                        let fmt_code = if frame.full_range { 3u32 } else { 0u32 };
                        (fmt_code, Some(sy), Some(suv), None)
                    } else {
                        let srgba = self.upload_cpu_bgra(bytes, frame.width, frame.height)?;
                        (1u32, None, None, Some(srgba))
                    }
                }
            };

            let sharpness = f32::from_bits(self.shared.cas_bits.load(Ordering::Relaxed));
            let content_rect = compute_content_rect(
                frame.width as f32,
                frame.height as f32,
                self.swap_w as f32,
                self.swap_h as f32,
            );
            let uniforms = VdUniforms {
                content_rect,
                inv_video_size: [
                    1.0 / (frame.width as f32).max(1.0),
                    1.0 / (frame.height as f32).max(1.0),
                ],
                cas_sharpness: sharpness,
                pixel_format,
                video_size: [(frame.width as f32).max(1.0), (frame.height as f32).max(1.0)],
                content_px_size: [
                    content_rect[2] * (self.swap_w as f32),
                    content_rect[3] * (self.swap_h as f32),
                ],
            };

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| RendererError::Render(format!("Map cbuf: {e}")))?;
            std::ptr::copy_nonoverlapping(
                &uniforms as *const VdUniforms as *const u8,
                mapped.pData as *mut u8,
                size_of::<VdUniforms>(),
            );
            self.context.Unmap(&self.cbuf, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.swap_w as f32,
                Height: self.swap_h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[vp]));
            self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[srv_y, srv_uv, srv_rgba]));

            self.context.Draw(3, 0);

            // Unbind SRVs immediately so D3D11VA textures remain uncontended.
            self.context.PSSetShaderResources(0, Some(&[None, None, None]));

            // Present with SyncInterval = 0 (ultra-low-latency) or 1 (smooth VSync cadence).
            let sync_interval = u32::from(self.shared.vsync_smooth.load(Ordering::Relaxed));
            let present_hr = self.swapchain.Present(sync_interval, DXGI_PRESENT(0));
            if present_hr == DXGI_ERROR_DEVICE_REMOVED || present_hr == DXGI_ERROR_DEVICE_RESET {
                self.rebuild_gpu_pipeline()?;
                return Err(RendererError::Render(
                    "D3D11 device removed/reset; rebuilt pipeline".into(),
                ));
            }
            present_hr
                .ok()
                .map_err(|e| RendererError::Render(format!("SwapChain Present: {e}")))?;
            Ok(())
        }
    }

    unsafe fn upload_cpu_nv12(
        &mut self,
        nv12: &[u8],
        w: u16,
        h: u16,
    ) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> {
        let y_len = (w as usize) * (h as usize);
        let uv_w = (w / 2).max(1);
        let uv_h = (h / 2).max(1);
        if nv12.len() < y_len + (uv_w as usize) * (uv_h as usize) * 2 {
            return Err(RendererError::Render("CPU NV12 buffer too short".into()));
        }

        if !matches!(self.cpu_tex_y, Some((tw, th, _, _)) if tw == w && th == h) {
            let desc_y = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut ty = None;
            self.device
                .CreateTexture2D(&desc_y, None, Some(&mut ty))
                .map_err(|e| RendererError::Render(format!("CreateTexture2D cpu Y: {e}")))?;
            let ty = ty.ok_or_else(|| RendererError::Render("null cpu Y tex".into()))?;
            let mut sy = None;
            self.device
                .CreateShaderResourceView(&ty, None, Some(&mut sy))
                .map_err(|e| RendererError::Render(format!("SRV cpu Y: {e}")))?;
            let sy = sy.ok_or_else(|| RendererError::Render("null cpu Y srv".into()))?;
            self.cpu_tex_y = Some((w, h, ty, sy));

            let desc_uv = D3D11_TEXTURE2D_DESC {
                Width: uv_w as u32,
                Height: uv_h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tuv = None;
            self.device
                .CreateTexture2D(&desc_uv, None, Some(&mut tuv))
                .map_err(|e| RendererError::Render(format!("CreateTexture2D cpu UV: {e}")))?;
            let tuv = tuv.ok_or_else(|| RendererError::Render("null cpu UV tex".into()))?;
            let mut suv = None;
            self.device
                .CreateShaderResourceView(&tuv, None, Some(&mut suv))
                .map_err(|e| RendererError::Render(format!("SRV cpu UV: {e}")))?;
            let suv = suv.ok_or_else(|| RendererError::Render("null cpu UV srv".into()))?;
            self.cpu_tex_uv = Some((uv_w, uv_h, tuv, suv));
        }

        let (_, _, ref ty, ref sy) = self.cpu_tex_y.as_ref().unwrap();
        let (_, _, ref tuv, ref suv) = self.cpu_tex_uv.as_ref().unwrap();
        self.context
            .UpdateSubresource(ty, 0, None, nv12.as_ptr() as *const c_void, w as u32, 0);
        self.context.UpdateSubresource(
            tuv,
            0,
            None,
            nv12[y_len..].as_ptr() as *const c_void,
            (uv_w as u32) * 2,
            0,
        );
        Ok((sy.clone(), suv.clone()))
    }

    unsafe fn upload_cpu_bgra(
        &mut self,
        bgra: &[u8],
        w: u16,
        h: u16,
    ) -> Result<ID3D11ShaderResourceView> {
        if bgra.len() < (w as usize) * (h as usize) * 4 {
            return Err(RendererError::Render("CPU BGRA buffer too short".into()));
        }
        if !matches!(self.cpu_tex_bgra, Some((tw, th, _, _)) if tw == w && th == h) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut t))
                .map_err(|e| RendererError::Render(format!("CreateTexture2D cpu BGRA: {e}")))?;
            let t = t.ok_or_else(|| RendererError::Render("null cpu BGRA tex".into()))?;
            let mut s = None;
            self.device
                .CreateShaderResourceView(&t, None, Some(&mut s))
                .map_err(|e| RendererError::Render(format!("SRV cpu BGRA: {e}")))?;
            let s = s.ok_or_else(|| RendererError::Render("null cpu BGRA srv".into()))?;
            self.cpu_tex_bgra = Some((w, h, t, s));
        }
        let (_, _, ref t, ref s) = self.cpu_tex_bgra.as_ref().unwrap();
        self.context
            .UpdateSubresource(t, 0, None, bgra.as_ptr() as *const c_void, (w as u32) * 4, 0);
        Ok(s.clone())
    }

    pub fn apply_cursor(&self, cursor: &CursorUpdate) {
        let Ok(mut cs) = self.shared.cursor_state.lock() else {
            return;
        };
        unsafe {
            if !cursor.visible {
                if !cs.hidden {
                    ShowCursor(false);
                    cs.hidden = true;
                }
                return;
            }
            if cs.hidden {
                ShowCursor(true);
                cs.hidden = false;
            }

            let hcur = if let Some(&cached) = cs.cache.get(&cursor.hash) {
                Some(cached)
            } else if let (Some(img), Ok(Some(rgba))) = (&cursor.image, cursor.decompress_rgba()) {
                Self::create_hcursor_from_rgba(
                    &rgba,
                    img.width,
                    img.height,
                    img.hotspot_x,
                    img.hotspot_y,
                )
                .map(|hc| {
                    if cs.cache.len() >= 48 {
                        for (_, old) in cs.cache.drain() {
                            let _ = DestroyIcon(HICON(old.0));
                        }
                    }
                    cs.cache.insert(cursor.hash, hc);
                    hc
                })
            } else {
                None
            };

            if let Some(hc) = hcur {
                cs.active_cursor = Some(hc);
                SetCursor(hc);
            }
        }
    }

    unsafe fn create_hcursor_from_rgba(
        rgba: &[u8],
        w: u16,
        h: u16,
        hx: u16,
        hy: u16,
    ) -> Option<HCURSOR> {
        let w = w as usize;
        let h = h as usize;
        if w == 0 || h == 0 || rgba.len() < w * h * 4 {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // Top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let hdc = GetDC(HWND::default());
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP =
            CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        ReleaseDC(HWND::default(), hdc);
        if bits.is_null() {
            let _ = DeleteObject(color_bmp);
            return None;
        }
        // Convert RGBA -> BGRA into top-down DIB.
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, w * h * 4);
        for i in 0..(w * h) {
            let o = i * 4;
            dst[o] = rgba[o + 2];     // B
            dst[o + 1] = rgba[o + 1]; // G
            dst[o + 2] = rgba[o];     // R
            dst[o + 3] = rgba[o + 3]; // A
        }
        let mask_bmp = CreateBitmap(w as i32, h as i32, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: false.into(),
            xHotspot: hx as u32,
            yHotspot: hy as u32,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let hicon = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        hicon.map(|hi| HCURSOR(hi.0))
    }

    pub fn reset_cursor(&self) {
        if let Ok(mut cs) = self.shared.cursor_state.lock() {
            unsafe {
                if cs.hidden {
                    ShowCursor(true);
                    cs.hidden = false;
                }
                cs.active_cursor = None;
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(arrow);
                }
            }
        }
    }
}

impl Drop for WindowsDCompRenderer {
    fn drop(&mut self) {
        self.shared.active.store(false, Ordering::Relaxed);
        unsafe {
            if self.raw_input_registered {
                let remove = [
                    RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    },
                    RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x06,
                        dwFlags: RIDEV_REMOVE,
                        hwndTarget: HWND::default(),
                    },
                ];
                let _ = RegisterRawInputDevices(&remove, size_of::<RAWINPUTDEVICE>() as u32);
            }
            if self.subclass_installed {
                let _ = RemoveWindowSubclass(self.hwnd, Some(subclass_wndproc), SUBCLASS_ID);
            }
            let _ = self.dcomp_visual.SetContent(None);
            let _ = self.dcomp_device.Commit();
        }
    }
}
