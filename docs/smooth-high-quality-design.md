# VeloDesk 高画质与丝滑流畅优化设计文档

> **目标**：在不牺牲低延迟操控跟手度的前提下，系统性解决端到端管线中影响 **画面清晰度（文字锐利、色彩准确、暗部无色带）**、**丝滑流畅度（高刷不掉帧、滚屏不微抖、弱网不雪崩）** 与 **长期稳定性（断流自愈）** 的瓶颈。
> **原则**：严格保持 **Protocol v3 线协议兼容**，不破坏现有中转/信令部署；所有优化均附带可量化的实机/单元测试验收标准。

---

## 1. 端到端管线与核心瓶颈诊断

```mermaid
flowchart LR
    Cap["1. 采集 Capture\nmacOS SCK / Win DXGI"] --> Pre["2. 预处理与缩放\nSCK GPU / D3D11 VP"]
    Pre --> Enc["3. 硬件编码\nVT / NVENC / AMF"]
    Enc --> Net["4. 拥塞与发送\nABR + Pacer + UDP"]
    Net --> Dec["5. 硬件解码\nVT / D3D11VA"]
    Dec --> Ren["6. 渲染呈现\nMetal / D3D11 MPO"]

    Cap -. "macOS sync_channel(2) 满丢新帧\nSCStream 停流无回调恢复" .-> Cap
    Pre -. "FitViewport 未接线\n5K 窗口缩 1080p 白编 4x 像素" .-> Pre
    Enc -. "VT 常开速度优先 / NVENC 写死 P1\n静止精修帧易变 Skip 帧\nVT 缺 BT.709 VUI" .-> Enc
    Net -. "小脏区 <3% 硬锁 30fps\nABR 不用 recv_bps 静屏虚飙\nIDR Pacer 突发无上限" .-> Net
    Ren -. "P010 用 8-bit 常量轻微偏色\n8-bit 输出截断无抖动\n双线性缩放+CAS 细字锯齿" .-> Ren
```

| 维度 | 原有问题 | 代码根因 | 优化收益 |
| :--- | :--- | :--- | :--- |
| **操作跟手** | 局域网 120Hz 打字/滚侧边栏/小窗拖动体感只有 30fps | `crates/host-daemon/src/runner.rs` 对 `dirty_ratio < 0.03`（4K 下约 `500×500`）硬锁 30fps | 高带宽直连放开全帧率，微操/输入/小动效跑满 60–120fps |
| **滚屏防卡** | 静屏一会儿突然滚屏，瞬间掉帧糊屏 | `crates/transport/src/abr.rs` 不用 `recv_bps`，静屏每 50ms 涨 10% 虚飙至 100 Mbps | 吞吐锚定 + 区分随机/拥塞丢包，滚屏不再突发性打爆链路 |
| **点对点锐度** | 4K/5K 主机在 1080p/2K 窗口显示模糊且吃码率 | `FitViewport` 与 `ViewportUpdate` 已在协议中定义，但未接入主机采集/编码尺寸 | 1:1 视口分辨率直出，省 60–75% 编码像素并消除二次缩放模糊 |
| **同码率画质** | 代码/小字偏糊、静止精修效果不明显 | VT 常开 `PrioritizeEncodingSpeedOverQuality`；NVENC 写死 `P1` 1-pass 且无 AQ；精修帧仅靠提码率易编成 Skip 帧 | 释放编码画质档位 + Spatial AQ + 真低 QP 精修，停手秒变锐利 |
| **色彩与缩放** | 10-bit 轻微偏色/暗部色带、非 1:1 缩放文字锯齿 | Metal / HLSL 共用 8-bit 常量且用双线性滤波 + 8-bit 无抖动输出 | P010/Full Range 精确常量 + 三角抖动 + 自适应 Catmull-Rom 缩放 + VT BT.709 VUI |
| **连接自愈** | 主机断开/休眠/切 Wi-Fi 后查看端永久定格假连接 | 查看端无 `last_rx` 超时检测，Relay 断流不重绑，macOS `SCStream` `didStopWithError` 为空 | 异常停流/断网快速感知与自恢复 |

---

## 2. 分阶段详细设计

### Phase 1：流畅度闭环与防假死

#### 1.1 高带宽解放小脏区 30fps 硬锁
- **修改文件**：`crates/host-daemon/src/runner.rs`
- **方案**：
  - 在 `EncodeControl` 中传入 `is_relay: bool`。
  - 仅在 **Relay 链路、低带宽档位（`target_bps < 10_000_000`）或极微变化（`dirty_ratio < 0.002`，例如纯光标闪烁）** 时降至 30fps 省流；高带宽 P2P/LAN 下（`target_bps >= 10_000_000 && !is_relay`）小脏区操作（打字、侧边栏、小窗拖拽、终端滚动）直接跑满 `ctrl.current_fps`（60/120fps）。

#### 1.2 ABR 吞吐锚定（防静屏虚飙）与随机/拥塞丢包区分
- **修改文件**：`crates/transport/src/abr.rs`
- **方案**：
  - **爬坡门控（Application-Limited Guard）**：利用 `fb.recv_bps` 限制无负载爬坡：
    - 若 `fb.recv_bps` 低于 `current_bps * 0.55`（应用层受限，例如静止/打字），禁止无上限继续爬坡，避免静屏把目标码率虚拉至 100 Mbps。
    - 仅当链路有实际流量接近目标码率（`fb.recv_bps >= current_bps * 0.55`）且无拥塞信号时执行 AIMD 爬坡，并限制 `next_bps <= (fb.recv_bps * 1.5).max(cfg.initial_bps)`。
  - **拥塞 vs 随机丢包区分**：
    - `delay_gradient_ms >= 15`（真实排队攀升）或 `loss_permille >= 80`（严重丢包）或 `(loss_permille >= 30 && delay_gradient_ms >= 6)`：视为真拥塞，触发 20% 降码率（300ms 冷却）。
    - `loss_permille` 在 `10..80` 且 `delay_gradient_ms < 6`（典型 Wi-Fi/公网非拥塞随机丢包）：拉高自适应 FEC（10%–20%）并冻结涨码率，避免偶发随机丢包把 4K 画质打成马赛克。

#### 1.3 macOS 采集侧改“最新帧信箱” + `SCStream` 异常停流自恢复
- **修改文件**：`crates/capture/objc/capture_mac.m`、`crates/capture/src/macos.rs`
- **方案**：
  - 修复 `VdPixelBufferCallback` 参数类型（`uint8_t fmt_code` 替代 `bool is_nv12`，避免 P010 被截断为 NV12）。
  - **最新帧信箱**：将 `MacScreenCapturer` 内部的 `mpsc::sync_channel(2)` 替换为 1 槽 `Mutex<CaptureMailbox> + Condvar`（覆盖丢弃旧帧并在锁外释放 `CVPixelBufferRef`），彻底消除采集侧排队拖尾。
  - **停流自恢复**：在 `capture_mac.m` 给 `VdStreamDelegate` 增加 `onStop` 回调，在 `stream:didStopWithError:` 触发时标记信箱 `stopped = true` 并唤醒 `Condvar`；`MacScreenCapturer::next_frame()` 返回 `Err(CaptureError::DesktopSwitched)`，自动触发主机重建采集器。

#### 1.4 Pacer 超大 IDR 相对速率封顶
- **修改文件**：`crates/transport/src/pacer.rs`
- **方案**：在 `Pacer::rate_for(target_bps, queued_bytes, frame_interval)` 中，对 `drain` 施加相对链路带宽上限 `max_drain = (target_bps as u64 * 4).max(40_000_000)`，高带宽 LAN 保持零延迟突发，弱网/中转下防止单帧大 IDR 打爆路由器浅队列。

#### 1.5 查看端断线检测、Relay 断流重绑与跨连接暴力破解防护
- **修改文件**：`crates/viewer-core/src/lib.rs`、`crates/host-daemon/src/runner.rs`
- **方案**：
  - 仅在 `session.on_datagram_in_place` 验签成功时刷新 `last_rx`。
  - 查看端超过 **10 秒** 未收到任何已认证包时将 `telemetry_tx` 的 `connected` 置为 `false`，超过 **30 秒** 干净退出会话循环。
  - 若 `is_relay == true` 且超过 **4 秒** 未收到已认证包，查看端与主机端各自重发已签名的 `RelayBindPacket`（每 2 秒最多一次），配合中转端 NAT Rebind 实现断流免重连自愈。
  - 将 `LocalAuthGuard` 失败计数提升到 Supervisor 共享状态，确保 5 次错误锁定跨连接生效。

---

### Phase 2：高画质编码、1:1 点对点分辨率与渲染升级

#### 2.1 打通 `FitViewport` 1:1 点对点视口协商（默认启用）
- **涉及文件**：`crates/viewer-core/src/lib.rs`、`crates/host-daemon/src/runner.rs`、`apps/desktop-ui/src/main.rs`、`apps/desktop-ui/frontend/app.js`
- **方案**：
  - `ViewerHandle` 新增 `update_viewport(width, height, scale_factor_x100, scaling_mode, max_fps)`，下发 `DisplayConfigMsg::ViewportUpdate`（零协议改动）。
  - 建连默认 `ScalingMode::FitViewport`，并在窗口 `resize`（300ms 防抖）时上报物理像素；HUD 提供 `画面: 适配` / `画面: 原生` 一键切换。
  - 主机在保持原生宽高比前提下，将编码目标尺寸限制在 `min(native, viewport)` 以内（绝不放大超过原生），再叠加 `drs_scale`，对齐 2 像素且不小于 `640×360`；macOS 由 ScreenCaptureKit GPU 直接缩放，Windows 由 `D3D11VideoPreprocessor` 在 VRAM 内缩放。

#### 2.2 渲染管线画质升级（精确 P010 / Full Range + 三角抖动 + 自适应 Catmull-Rom 缩放）
- **涉及文件**：`crates/renderer/objc/renderer_mac.m`、`crates/renderer/src/windows.rs`
- **三项核心改动**（Metal MSL 与 D3D11 HLSL 保持数学一致）：
  1. **分离 8-bit/10-bit 与 Studio/Full Range 采样公式**（`pixelFormat`：`0 = NV12 Studio`, `1 = BGRA8`, `2 = P010 Studio`, `3 = NV12 Full`, `4 = P010 Full`）：
     - 8-bit NV12 Studio：Y 偏置 `16/255`，缩放 `255/219`；UV 偏置 `128/255`，缩放 `255/224`。
     - 10-bit P010 Studio：Y 偏置 `(64<<6)/65535 = 0.06250095`，缩放 `65535/(876<<6) = 1.168932`；UV 偏置 `(512<<6)/65535 = 0.5000076`，缩放 `65535/(896<<6) = 1.142839`。
     - Full Range 8-bit：`Y = raw_y`，`UV = raw_uv - 128/255`，BT.709 矩阵。
     - Full Range 10-bit P010：`Y = raw_y * (65535.0 / 65472.0)`，`UV = (raw_uv - 32768.0/65535.0) * (65535.0 / 65472.0)`。
     - 补齐 Windows `DecodedPixelFormat::Bgra` SRV 缓存。
  2. **自适应 Catmull-Rom 高质量缩放**：在 `VdUniforms` 中传入实际内容区域像素尺寸；1:1 对齐时走单点直通采样；存在缩放（`abs(contentPx - videoSize) > 1.5`）时启用 5-tap 硬件双线性优化 Catmull-Rom 滤波，显著消除文字锯齿和模糊。
  3. **IGN 三角抖动（Triangular Dithering）**：输出 8-bit `BGRA8Unorm` 前叠加 `±0.5/255` 抖动，消除深色主题与渐变背景色带。

#### 2.3 硬件编码器画质档位释放与 BT.709 VUI 补齐
- **macOS VideoToolbox**（`crates/codec/objc/codec_mac.m`）：
  - 显式设置 `ColorPrimaries` / `TransferFunction` / `YCbCrMatrix = ITU_R_709_2`。
  - 动态设置 `PrioritizeEncodingSpeedOverQuality`：仅在 `loss_resilient` 或超高像素负载（`width * height * fps > 3840 * 2160 * 60`）时为 `true`，常规 1080p/2K/4K@60fps 为 `false`。
- **Windows NVIDIA NVENC**（`crates/codec/src/windows/nvenc.rs`）：
  - 引入 `NV_ENC_PRESET_P3_GUID`、`NV_ENC_MULTI_PASS_TWO_PASS_QUARTER_RESOLUTION (0x1)`、Spatial AQ（`NV_ENC_RC_PARAMS::bitfields` bit 3 `enableAQ` + bits 12..15 `aqStrength`）。
  - `<= 4K@60fps` 优先 `P3` + Quarter-Res 2-Pass + Spatial AQ，超高负载或不支持时优雅回退 `P1`/`P2` + 1-Pass。
- **Windows AMD AMF**（`crates/codec/src/windows/amf.rs`）：
  - `<= 2K@60fps` 使用 `Balanced` 预设（AVC=`0`, HEVC=`5`, AV1=`70`），更高负载保持 `Speed`。

#### 2.4 真正有效的“静止低 QP 精修帧”
- 在 `EncodeRequest` 中新增 `pub is_refinement: bool`。
- **VideoToolbox**：精修帧临时放宽 `DataRateLimits` 与提高 `Quality`/`AverageBitRate`（并通过实机 PSNR 对比验证对压缩文字的真实增益）。
- **NVENC**：精修帧通过 `nvEncReconfigureEncoder` 临时收紧 `enableMaxQP = 1, maxQP = {20, 20, 18}`，下一运动帧恢复常规 VBR。

---

### Phase 3：全链路极致体验

1. **全链路 Full Range (0–255) 色彩协商**：
   - `feature_flags::FULL_RANGE_COLOR = 1 << 6`，`PacketFlags::FULL_RANGE = 1 << 7`（帧级自描述，零包头膨胀）。
   - 双方支持时切换 macOS `SCStream`、Windows `D3D11VideoPreprocessor`、各硬件编码器 VUI 以及 Metal/HLSL Shader 到 0–255 Full Range。
2. **Mac ↔ Mac 硬件 HEVC 4:2:2 10-bit**：
   - 新增 `ChromaFormat::Yuv422P10 = 4` 与 `chroma_flags::YUV422_10 = 1 << 3`，Apple Silicon 双方协商支持时调用 `kVTProfileLevel_HEVC_Main42210_AutoLevel` 与 `R16/RG16` 零拷贝渲染，大幅消除红/蓝细字彩边。
3. **查看端可选“丝滑滚动（VSync 微对齐）”模式**：
   - `NativeRenderer::set_vsync_smooth(bool)` 控制 macOS `CAMetalLayer.displaySyncEnabled` 与 Windows `SwapChain.Present(sync_interval, 0)`，HUD 提供 `平滑: 极速` / `平滑: 丝滑` 一键切换。
4. **Windows NVENC Reference Frame Invalidation（RFI）**：
   - 查询 `NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION (28)`，在 `loss_resilient` 模式下将 DPB 设为 8 帧并接入 `nvEncInvalidateRefFrames`，使 Windows NVENC 被控端也在弱网丢帧时实现免 IDR 快速恢复。
5. **Windows D3D11 Device-Lost 自动重建 & macOS 硬件光标形状同步**：
   - Windows `present()` 捕获 `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` 自动重建 D3D11 设备、DirectComposition 交换链与着色器。
   - macOS 采集侧安全读取系统当前光标形状与热点并做哈希去重上报，实现跨平台 0ms 硬件光标同步。

---

## 3. 验证与验收标准

1. **全量编译与静态检查**：
   - `cargo test --workspace --no-fail-fast`（全部通过，含新增单元与 Apple Silicon 硬件实测）
   - `cargo clippy --workspace --all-targets -- -D warnings`（0 警告）
   - `cargo check --target x86_64-pc-windows-msvc` 与 `x86_64-unknown-linux-gnu`（0 错误，含 NVENC/AMF ABI 编译期断言）
   - `node --check apps/desktop-ui/frontend/app.js`
2. **真机量化验证（Apple Silicon）**：
   - 编码质量、Full Range、4:2:2 10-bit 端到端闭环验证与耗时达标。
   - Metal P010/Full Range 色彩零偏色测试与 4K→1080p Catmull-Rom 缩放性能测试（`< 1.5ms`）。
   - ABR / Pacer / `FitViewport` / `MacScreenCapturer` 信箱与停流恢复单测全部覆盖。

---

## 4. 已确认的设计决策

1. **实施范围**：**Phase 1 + Phase 2 + Phase 3 全部实施**。
2. **默认缩放模式**：建连后默认使用 **`FitViewport`**（1:1 适配查看端窗口物理像素，HUD 支持一键切回 `Native` 原生分辨率）。
3. **文档落盘**：本文档入库保存于 `docs/smooth-high-quality-design.md`。
