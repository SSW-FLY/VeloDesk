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
| **安全模型** | 端到端加密（Ed25519 身份防冒充 + X25519 临时会话密钥 + 协商的 AES-128-GCM / ChaCha20-Poly1305 AEAD），密码仅在被控端本地零明文核验，服务端不可见画面与密码 |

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
1. **MTU 零分片**：默认单个加密 UDP 报文 `≤ 1200 字节`；PMTUD 验证后局域网/P2P 可升到 1440 字节。
2. **20 字节定长包头**：不用 RTP/SRTP/SCTP/JSON 封装。
3. **同端口复用**：同一个 `UdpSocket` 承担 STUN、P2P 打洞、加密媒体与控制、NAT 保活。
4. **控制优先**：控制指令（P0）抢占视频分片（P1），剪贴板等（P2）只用空闲带宽；P1/P2 经令牌桶平滑发送，P0 不受节流。

### 3.2 20 字节固定包头（Big-Endian，协议 v3）

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|    MsgType    |     Flags     |          SessionID (Hi)       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         SessionID (Lo)        |            Seq (Hi)           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|            Seq (Lo)           |          FrameID (Hi)         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          FrameID (Lo)         |            FragIdx            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|            FragCnt            |          TimeDeltaMs          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|        Encrypted Payload (≤ 1164B at 1200B MTU) + 16B Tag      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **`MsgType (u8)`**：
  - `0x01` `HandshakeInit` / `0x02` `HandshakeResp` / `0x03` `AuthChallenge` / `0x04` `AuthProof` / `0x05` `AuthResult`
  - `0x10` `VideoData`（视频数据分片） / `0x11` `VideoFec`（条带化 Reed-Solomon 校验分片） / `0x12` `AudioOpus`
  - `0x20` `InputEvent` / `0x21` `CursorUpdate` / `0x22` `DisplayConfig`
  - `0x30` `Nack`（缺失分片索引；空列表 = 整帧重发） / `0x31` `Feedback` / `0x32` `KeyframeReq` / `0x33` `Keepalive` / `0x34` `MtuProbe`
  - `0x40` `Clipboard` / `0x41` `FileChunk` / `0x42` `ClipboardAck`
  - `0x50` `PunchPing` / `0x51` `PunchPong`
- **`Flags (u8)`**：`bit0 ENCRYPTED`（包头整体作为 AAD）、`bit1 KEYFRAME`、`bit2 REFINEMENT`（静止后的精修帧）、`bit3 LTR_MARK`、`bit4 COMPRESSED`、`bit5 SLICE_MODE`（子帧切片）、`bit6 LTR_RECOVERY`（仅参考已确认 LTR 的恢复帧）、`bit7 FULL_RANGE`（Full Range 0..255/0..1023 色彩范围标记）。
- **`SessionID (u32)`**：会话标识，中转节点仅据此（字节 2..6）盲转，不解密。
- **`Seq (u32)`**：每个方向独立、按发送顺序递增的传输序号（取 64 位计数的低 32 位，接收端按"最接近已见最高序号"还原）。每个数据报在出队发送时才分配序号并加密，重传也换新序号。用途：
  - AEAD nonce = `方向盐(4B) ‖ seq64(8B)`，同一密钥下 nonce 永不重复；
  - 防重放：单一 16384 包滑动窗口（环形位图，O(1)）；
  - 丢包率：接收端按序号跨度统计（FEC 修复掉的丢包同样计入）。
- **`FrameID (u32)`**：视频帧号（切片模式下每个切片一个）或控制消息序号。
- **`FragIdx (u16)` & `FragCnt (u16)`**：数据分片 `FragIdx ∈ [0, data_shards)`，`FragCnt = data_shards`；FEC 分片的 `FragIdx` 编码 `(条带号 6b, 校验数-1 5b, 校验序号 5b)`。
- **`TimeDeltaMs (u16)`**：发送时刻（毫秒低 16 位），用于单向时延梯度。

`Feedback` 每 50ms 双向发送，携带丢包率、时延梯度、已确认 LTR，以及 `send_ts / echo_ts / echo_delay` 时间戳回显：每端每 50ms 得到一次 RTT 样本（`rtt = now - echo_ts - echo_delay`）。

## 4. 流畅与抗丢包核心机制

1. **零静默 + 脏区 + VFR**：无屏幕变更时不发视频包；小面积编辑（打字）限 30fps，大面积运动跑满目标帧率；采集到的脏帧在帧间隔到点时立即编码。
2. **静止精修帧**：画面静止约 200ms 后发一帧高码率精修帧，然后静默。
3. **条带化自适应 FEC**：每 64 个数据分片一个条带，按真实丢包率（序号统计）选择 0% / 10% / 20% / 30% 冗余。
4. **按解码依赖有序交付**（接收端 `video_rx`）：
   - 后面的帧先收齐时会被扣住，等 FEC / NACK 补齐前面的帧再按顺序交给解码器，绝不交付缺参考的 P 帧；
   - 一个包都没收到的帧发"整帧 NACK"；分片在途时不急于 NACK（等新帧出现或 10ms 无新分片）；
   - 超过等待期限（≈5×RTT，100–260ms）仍缺失则判丢，丢弃依赖帧并请求恢复，请求丢失会重试直到恢复。
5. **LTR 恢复（替代大 IDR）**：
   - 主机在丢包环境（走中继，或 10 秒内 ≥2 次恢复请求）把编码器切到抗丢包模式：VideoToolbox 低延迟码控 + LTR（每帧带确认令牌）；干净链路 60 秒后切回快速模式（低延迟码控在 M4 上让 HEVC 编码耗时约翻倍，故不常开）；
   - 查看端通过 Feedback 回报已交付的最新 LTR，主机据此向编码器确认；
   - 网络丢帧时请求里带上已确认 LTR，主机回一个只参考该 LTR 的 P 帧（`LTR_RECOVERY`），查看端从它恢复；实测解码结果与完整解码逐像素一致；
   - 解码器出错 / 解码队列溢出时，参考状态未知，只接受 IDR；Windows NVENC 路径支持 Reference Frame Invalidation (RFI) 无黑屏恢复，不支持 LTR/RFI 的编码器回退 IDR。
   - 详见流畅度与高画质深度优化设计文档：[`docs/smooth-high-quality-design.md`](docs/smooth-high-quality-design.md)。
6. **平滑发送与批量收发**：媒体按 `max(2.5×目标码率, 当前积压÷帧间隔)` 的令牌桶发送（积压增长时重新规划、直到清空），控制包不节流；Linux（GSO/GRO、recvmmsg）与 Windows（USO/URO）上批量收发，macOS 退化为逐包。
7. **码率控制**：VideoToolbox 在 `AverageBitRate` 之外加 1 秒窗口 1.5 倍的 `DataRateLimits`，抑制密集屏幕内容下 2–3 倍的码率超标。
8. **呈现只保留最新帧**：解码后的帧放入"信箱"，呈现线程总取最新一帧，慢时跳过旧帧而不是排队积累延迟。
9. **延迟可观测**：每帧携带主机侧"采集→发出"耗时，查看端累计"首包→收齐""排队""解码"，加 RTT/2 估算端到端，HUD 显示 p50 / p99 与分段。

## 5. 端到端零信任安全与「设备码 + 密码」机制

1. **设备身份（防冒充顶号）**：被控端首次安装生成本地持久化 **Ed25519 密钥对**，公钥注册到信令服务器并绑定随机生成的 **9 位设备码**（非递增防扫号）；每次上线须用私钥签名自证身份。
2. **会话密钥协商（前向安全）**：
   - 控制端与被控端各自生成一次性 **X25519 临时密钥对**；
   - 被控端用持久 **Ed25519 私钥** 对双方的 X25519 公钥与握手上下文签名，控制端使用从信令获取（或本地已信任）的被控端公钥验签，彻底阻断中间人攻击；
   - 双方通过 `BLAKE3` 密钥派生函数生成上下行独立的会话密钥与 nonce 盐，按协商使用 **AES-128-GCM**（硬件加速）或 **ChaCha20-Poly1305**；nonce 由传输序号构成，配合 16384 包滑动抗重放窗口。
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
│   ├── protocol/                 # [Step 1] 20B 二进制线头、消息编解码、Ed25519/X25519/AES-GCM/ChaCha20、条带化 RS-FEC
│   ├── transport/                # [Step 1] 有序交付/LTR 重同步、3级优先级+令牌桶平滑发送、批量收发、NACK 缓存、ABR、STUN/P2P
│   ├── capture/                  # [Step 3/4] macOS ScreenCaptureKit / Windows DXGI 统一抓屏 Trait
│   ├── codec/                    # [Step 3/4] macOS VideoToolbox / Windows Media Foundation 硬编硬解 Trait
│   ├── input/                    # [Step 3/4] macOS CGEvent / Windows SendInput + 硬件光标分离 + 快捷键映射
│   ├── host-daemon/              # [Step 3/4] Supervisor 守护进程 + Session Worker + 服务安装器
│   └── viewer-core/              # [Step 3/4] 硬解 + Metal / D3D11 零缓冲渲染核心
├── server/
│   ├── signaling/                # [Step 2] 9位设备码注册、WSS 443 信令、防扫号、HMAC 令牌签发
│   └── relay/                    # [Step 2] STUN + UDP / TLS-443 密文盲转（多核 SO_REUSEPORT、GSO 批量、活跃地址防劫持）+ 单连接限速
└── apps/
    └── desktop-ui/               # [Step 5] Tauri 类 ToDesk 界面 + GitHub Actions 自动构建 .pkg / Setup.exe
```

### 实施路线
- **Step 1（当前）**：Workspace 骨架 + `velodesk-protocol` + `velodesk-transport` + 模拟丢包/抖动压测验收。
- **Step 2**：实现 `signaling` + `relay` 并部署至阿里云 `101.132.112.12`（完全避开现有 `frps` 端口），实测公网 IPv4 打洞与中转切换。
- **Step 3**：实现 macOS 原生 GPU 零拷贝采集/硬编/硬解渲染闭环（目标 `< 25ms` 本机延迟、60fps）。
- **Step 4**：实现 Windows 原生适配层与双端锁屏系统服务，打通 Mac ↔ Windows 双向公网锁屏互控。
- **Step 5**：构建 Tauri 桌面端 UI 与 `.pkg` / `Setup.exe` 自动构建流水线。
