# VeloDesk 架构与自研协议设计文档

> **定位**：面向 macOS 与 Windows 的高性能、高画质、低延迟、跨公网远程桌面控制系统。
> **核心理念**：Rust 全栈零 GC 停顿 · 纯 UDP 优先抗弱网 · GPU 零拷贝硬编硬解 · 端到端零信任加密 · 后台系统服务支持锁屏登录。

---

## 1. 产品目标与核心边界

| 维度 | VeloDesk v1 设计目标 |
| :--- | :--- |
| **目标平台** | **macOS**（Apple Silicon & Intel 通用 `.pkg`）与 **Windows**（`Setup.exe`），底层预留 Trait 以便未来扩展 Linux |
| **交互方式** | 类 ToDesk：**9 位随机设备码 + 临时密码 / 固定安全密码** + 本地常用设备记录（无需强制账号体系） |
| **画质与流畅** | 1080p / 2K / 4K @ 60fps，端到端本机处理延迟 `< 20ms`，支持 H.265 / H.264 / AV1、动静分离精修帧、硬件光标分离 |
| **锁屏无人值守** | 开机后台系统服务（Windows Service `Winlogon` / macOS `LaunchDaemon` + `LoginWindow`），锁屏状态可直接连入并输入密码解锁 |
| **公网穿透策略** | **纯 IPv4 优先**（局域网直连 → IPv4 UDP P2P 打洞 → 阿里云 UDP/TLS-443 中转兜底），同时天然兼容 IPv6 候选地址 |
| **安全模型** | 端到端加密（Ed25519 身份防冒充 + X25519 临时会话密钥 + ChaCha20-Poly1305 AEAD），密码仅在被控端本地零明文核验，服务端不可见画面与密码 |

---

## 2. 系统总体架构

```text
                       ┌─────────────────────────────────────────────┐
                       │      阿里云公网基础设施 (101.132.112.12)       │
                       │  [Signaling 信令服务] WSS(443)               │
                       │   · 9位随机设备码注册 & Ed25519 公钥绑定       │
                       │   · 在线状态心跳 / 防扫号限流 / 候选地址交换    │
                       │   · 签发短期 HMAC 中转凭证                    │
                       │  [STUN + Relay 中转节点] UDP + TLS(443)      │
                       │   · STUN 探测外网 IP:Port                    │
                       │   · 密文盲转（零窥探）+ 单连接带宽上限保护      │
                       └──────────┬───────────────────────┬──────────┘
                                  │ (WSS 信令 / 兜底中转)  │
               ┌──────────────────┘                       └──────────────────┐
               ▼                                                             ▼
┌────────────────────────────────────────┐         ┌────────────────────────────────────────┐
│            被控端 (Host)                │         │           控制端 (Viewer)               │
│  [Supervisor 系统守护进程 (SYSTEM/root)]│  UDP    │  [原生桌面端 + Tauri 管理界面]          │
│   · 常驻信令长连接 & 会话状态机          │ 加密直连 │   · 9位设备码输入 / 常用设备列表         │
│   · 监听系统锁屏/登录/注销会话切换        │◀═══════▶│   · 硬件解码 (VideoToolbox / MF)        │
│   · 端到端加密 / 动态FEC / NACK / ABR   │  双向   │   · GPU 零缓冲直出 (Metal / D3D11)      │
│  [Session Worker 桌面子进程]            │ 极速流  │   · 本地硬件光标分离 (0ms 鼠标跟手)      │
│   · macOS: ScreenCaptureKit+VideoToolbox│         │   · Mac↔Win 快捷键智能映射 & 平滑滚轮    │
│   · Win:   DXGI + MediaFoundation      │         │   · 实时悬浮状态条 (P2P/中转/RTT/FPS)    │
│   · 脏区零静默 + VFR + 精修帧 + 键鼠注入  │         │                                        │
└────────────────────────────────────────┘         └────────────────────────────────────────┘
```

---

## 3. 自研 VeloProto 紧凑二进制 UDP 协议规范

### 3.1 设计原则
1. **MTU 零分片**：单个加密后的 UDP 报文严格控制在 `≤ 1200 字节`，避免公网路由器和 PPPoE 链路产生 IPv4 分片丢包。
2. **极简 16 字节定长包头**：彻底剔除 RTP/SRTP/SCTP/JSON 等臃肿封装。
3. **同端口复用**：同一个本地 `UdpSocket` 依次/并行承担 STUN 探测、P2P 打洞、加密媒体与控制传输、以及 15 秒 NAT 保活心跳。
4. **绝对零队头阻塞**：控制指令（P0）永远抢占视频分片（P1），后台大文件/剪贴板（P2）仅占用空闲带宽。

### 3.2 16 字节固定线头（Big-Endian）

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|    MsgType    |     Flags     |          SessionID (Hi)       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         SessionID (Lo)        |          FrameID (Hi)         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          FrameID (Lo)         |            FragIdx            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|            FragCnt            |         TimeDeltaMs           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          Encrypted Payload (≤ 1168B) + 16B Poly1305 Tag       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **`MsgType (u8)`**：
  - `0x01` `HandshakeInit` / `0x02` `HandshakeResp` / `0x03` `AuthChallenge` / `0x04` `AuthProof` / `0x05` `AuthResult`
  - `0x10` `VideoData`（视频数据分片）
  - `0x11` `VideoFec`（Reed-Solomon 冗余校验分片）
  - `0x12` `AudioOpus`（20ms Opus 音频帧）
  - `0x20` `InputEvent`（键鼠/滚轮/热键，P0 最高优先级）
  - `0x21` `CursorUpdate`（光标哈希 ID 或 Zstd 压缩位图，P0）
  - `0x22` `DisplayConfig`（分辨率 / DPI / 多屏切换，P0）
  - `0x30` `Nack`（缺失分片精准补发请求，P0）
  - `0x31` `Feedback`（RTT / 排队延迟趋势 / 丢包率 / 已确认 LTR 帧号，P0）
  - `0x32` `KeyframeReq`（基于 LTR 增量恢复或全量 IDR 请求，P0）
  - `0x33` `Keepalive`（15 秒 NAT 映射保活 + RTT 测距，P0）
  - `0x40` `Clipboard`（Zstd 压缩文本/图片，P2）
  - `0x41` `FileChunk`（断点续传文件块，P2）
  - `0x50` `PunchPing` / `0x51` `PunchPong`（P2P 打洞探测）
- **`Flags (u8)`**：
  - `bit 0` (`ENCRYPTED`)：负载经过 ChaCha20-Poly1305 加密，16 字节包头作为 AEAD 关联数据（AAD）防止篡改；
  - `bit 1` (`KEYFRAME`)：视频关键帧（IDR）；
  - `bit 2` (`REFINEMENT`)：静止 200ms 后的高清晰精修帧；
  - `bit 3` (`LTR_MARK`)：标记本帧为长期参考帧；
  - `bit 4` (`COMPRESSED`)：负载已用 Zstd 压缩（仅用于光标位图/剪贴板/文本类，绝不用于已编码视频）。
- **`SessionID (u32)`**：会话唯一标识（中转节点仅据此盲转，不解密）。
- **`FrameID (u32)`**：单调递增帧号或控制包序号（同时作为 AEAD Nonce 组成部分防止重放）。
- **`FragIdx (u16)` & `FragCnt (u16)`**：
  - 对视频数据分片：`FragIdx ∈ [0, data_shards)`，`FragCnt = data_shards`；
  - 对视频 FEC 分片：`FragIdx ∈ [data_shards, data_shards + parity_shards)`，`FragCnt = data_shards`（接收端据此精确知道原始分片总数 `K`）。
- **`TimeDeltaMs (u16)`**：相对会话起始的毫秒低 16 位（用于接收端计算单向延迟梯度与抖动）。

---

## 4. 六大流畅与省流核心引擎

1. **零静默 + 脏区 + VFR（动态帧率）**：无屏幕变更时 `0` 视频包发送；轻度打字平滑降至 15–30fps，滚动/拖拽毫秒级拉满 60fps。
2. **动静分离双画质**：运动期保 60fps 低延迟；画面静止 `200ms` 后自动触发一帧高码率/近无损 **精修帧（Refinement Frame）**，随后立刻进入 `0 kbps` 静默状态。
3. **自适应 Reed-Solomon FEC**：
   - 丢包 `0%` → `0%` 冗余（零带宽浪费）；
   - 丢包 `0.5%–3%` → `10%` 冗余（接收端当场恢复，0 重传等待）；
   - 丢包 `3%–8%` → `20%` 冗余；
   - 丢包 `> 8%` → `30%` 冗余 + 联动降码率。
4. **三级抗丢包 + LTR 长期参考帧**：
   - 一级：FEC 0 延迟当场恢复；
   - 二级：超出 FEC 能力时发 `NACK`，被控端从 200ms 环形发送缓存中毫秒级精准补发；
   - 三级：超过解码等待预算（`80ms`）果断弃帧并请求基于最近确认的 **`LTR` 长期参考帧** 生成小体积增量恢复帧（15–30KB，避免 300KB 大关键帧撑爆弱网）。
5. **GCC 风格闭环拥塞控制（ABR）**：每 `50–100ms` 根据 `Delay Gradient`（排队延迟爬升趋势）与丢包率做 **慢升快降（AIMD）** 码率调节。
6. **控制高优 + 鼠标合并**：高频鼠标位移事件合并为 8 字节增量 `(dx, dy)`，配合 BLAKE3 光标位图哈希去重与本地硬件光标渲染，实现 `0ms` 体感鼠标延迟。

---

## 5. 端到端零信任安全与「设备码 + 密码」机制

1. **设备身份（防冒充顶号）**：被控端首次安装生成本地持久化 **Ed25519 密钥对**，公钥注册到信令服务器并绑定随机生成的 **9 位设备码**（非递增防扫号）；每次上线须用私钥签名自证身份。
2. **会话密钥协商（前向安全）**：
   - 控制端与被控端各自生成一次性 **X25519 临时密钥对**；
   - 被控端用持久 **Ed25519 私钥** 对双方的 X25519 公钥与握手上下文签名，控制端使用从信令获取（或本地已信任）的被控端公钥验签，彻底阻断中间人攻击；
   - 双方通过 `BLAKE3` 密钥派生函数生成上下行独立的 **ChaCha20-Poly1305** 256-bit 会话密钥，配合 64-bit 滑动抗重放窗口。
3. **零明文密码校验**：
   - 临时密码与固定安全密码均仅保存在被控端本地（固定密码加盐哈希存储）；
   - 在已加密通道内，被控端发送 32 字节随机挑战 `nonce`，控制端提交 `BLAKE3_keyed(session_transcript_key, password_verifier || nonce)` 证明持有密码；密码原文永不经服务端中转，连续失败 5 次自动拉黑源 IP 5 分钟。

---

## 6. 双端锁屏不断连架构（macOS & Windows）

被控端拆分为 **Supervisor（系统守护进程）+ Session Worker（桌面采集/注入子进程）**：
- **Supervisor**：以 Windows Service (`LocalSystem`) / macOS `LaunchDaemon` (`root`) 开机自启，永久持有信令连接与 UDP 加密会话，监听桌面会话切换。
- **Session Worker**：随当前活跃桌面（Windows `Winlogon` / `Default`；macOS `LoginWindow` / `Aqua`）动态拉起，负责 GPU 零拷贝抓屏、硬编与输入注入。
- 锁屏输密码进入桌面时，Supervisor 100ms 内平滑切换 Worker 并补发关键帧，**网络连接零中断**。

---

## 7. Rust Workspace 工程结构与 5 步实施路线

```text
remote-control/ (VeloDesk)
├── ARCHITECTURE.md               # 本文档
├── Cargo.toml                    # Rust Workspace 根配置
├── crates/
│   ├── protocol/                 # [Step 1] 16B 二进制线头、消息编解码、Ed25519/X25519/ChaCha20、自适应 RS-FEC
│   ├── transport/                # [Step 1] 3级优先级调度、鼠标合并、NACK 200ms 缓存、ABR+零静默状态机、IPv4 STUN/P2P 引擎
│   ├── capture/                  # [Step 3/4] macOS ScreenCaptureKit / Windows DXGI 统一抓屏 Trait
│   ├── codec/                    # [Step 3/4] macOS VideoToolbox / Windows Media Foundation 硬编硬解 Trait
│   ├── input/                    # [Step 3/4] macOS CGEvent / Windows SendInput + 硬件光标分离 + 快捷键映射
│   ├── host-daemon/              # [Step 3/4] Supervisor 守护进程 + Session Worker + 服务安装器
│   └── viewer-core/              # [Step 3/4] 硬解 + Metal / D3D11 零缓冲渲染核心
├── server/
│   ├── signaling/                # [Step 2] 9位设备码注册、WSS 443 信令、防扫号、HMAC 令牌签发
│   └── relay/                    # [Step 2] STUN + UDP / TLS-443 密文盲转 + 单连接限速防刷
└── apps/
    └── desktop-ui/               # [Step 5] Tauri 类 ToDesk 界面 + GitHub Actions 自动构建 .pkg / Setup.exe
```

### 实施路线
- **Step 1（当前）**：Workspace 骨架 + `velodesk-protocol` + `velodesk-transport` + 模拟丢包/抖动压测验收。
- **Step 2**：实现 `signaling` + `relay` 并部署至阿里云 `101.132.112.12`（完全避开现有 `frps` 端口），实测公网 IPv4 打洞与中转切换。
- **Step 3**：实现 macOS 原生 GPU 零拷贝采集/硬编/硬解渲染闭环（目标 `< 25ms` 本机延迟、60fps）。
- **Step 4**：实现 Windows 原生适配层与双端锁屏系统服务，打通 Mac ↔ Windows 双向公网锁屏互控。
- **Step 5**：构建 Tauri 桌面端 UI 与 `.pkg` / `Setup.exe` 自动构建流水线。
