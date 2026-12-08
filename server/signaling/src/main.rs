use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use rand::{Rng, RngCore};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};
use velodesk_protocol::{DeviceId, DeviceIdentity, RelayToken, SignalingMessage};

#[derive(Parser, Debug, Clone)]
#[command(name = "velodesk-signaling", about = "VeloDesk 9-digit Device ID Signaling Server")]
struct Args {
    /// Listen address for WebSocket signaling (proxied behind Nginx WSS:443 in production).
    #[arg(long, env = "VELODESK_SIGNALING_BIND", default_value = "0.0.0.0:18443")]
    bind: SocketAddr,

    /// Public UDP address of the companion VeloDesk Relay node advertised to clients.
    #[arg(long, env = "VELODESK_RELAY_PUBLIC_ADDR", default_value = "101.132.112.12:3479")]
    relay_public_addr: SocketAddr,

    /// Shared 32-byte hex secret (or passphrase hashed via BLAKE3) shared with velodesk-relay.
    #[arg(long, env = "VELODESK_RELAY_SECRET", default_value = "change-me-in-production")]
    relay_secret: String,

    /// Per-session bandwidth cap enforced on relayed traffic (bits/sec, default 20 Mbps).
    #[arg(long, env = "VELODESK_RELAY_MAX_BPS", default_value_t = 20_000_000)]
    relay_max_bps: u32,

    /// Path to persistent DeviceId <-> Ed25519 public key registry file.
    #[arg(long, env = "VELODESK_REGISTRY_FILE", default_value = "velodesk_devices.json")]
    registry_file: PathBuf,
}

type PeerTx = mpsc::UnboundedSender<SignalingMessage>;

struct PendingSession {
    viewer_tx: PeerTx,
    host_pubkey_hex: String,
    punch_key_hex: String,
    relay_token_hex: String,
    created_at: Instant,
}

struct SharedState {
    /// Persistent mapping: DeviceId -> hex(Ed25519 pubkey)
    registry: RwLock<HashMap<DeviceId, String>>,
    /// Reverse lookup: hex(Ed25519 pubkey) -> DeviceId
    pubkey_to_id: RwLock<HashMap<String, DeviceId>>,
    /// Currently online hosts: DeviceId -> outbound channel
    online_hosts: RwLock<HashMap<DeviceId, PeerTx>>,
    /// In-flight session offers awaiting Host's SessionAnswer
    pending_sessions: RwLock<HashMap<u32, PendingSession>>,
    /// Per-IP rate limiter timestamps (anti-scanning protection)
    ip_hits: RwLock<HashMap<IpAddr, VecDeque<Instant>>>,
    next_session_id: AtomicU32,
    relay_secret: [u8; 32],
    relay_public_addr: SocketAddr,
    relay_max_bps: u32,
    registry_file: PathBuf,
}

impl SharedState {
    fn derive_secret(raw: &str) -> [u8; 32] {
        if let Ok(bytes) = hex::decode(raw) {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return out;
            }
        }
        *blake3::hash(raw.as_bytes()).as_bytes()
    }

    async fn check_rate_limit(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut guard = self.ip_hits.write().await;
        let q = guard.entry(ip).or_default();
        while let Some(&front) = q.front() {
            if now.duration_since(front) > Duration::from_secs(60) {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= 30 {
            return false;
        }
        q.push_back(now);
        true
    }

    async fn persist_registry(&self) {
        let snap: HashMap<String, String> = {
            let reg = self.registry.read().await;
            reg.iter()
                .map(|(id, pk)| (id.as_u32().to_string(), pk.clone()))
                .collect()
        };
        if let Ok(json) = serde_json::to_string_pretty(&snap) {
            let tmp = self.registry_file.with_extension("json.tmp");
            if tokio::fs::write(&tmp, json).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, &self.registry_file).await;
            }
        }
    }

    fn load_registry(path: &PathBuf) -> (HashMap<DeviceId, String>, HashMap<String, DeviceId>) {
        let mut reg = HashMap::new();
        let mut rev = HashMap::new();
        if let Ok(content) = std::fs::read_to_string(path) {
            if let Ok(raw) = serde_json::from_str::<HashMap<String, String>>(&content) {
                for (k, v) in raw {
                    if let Ok(id_num) = k.parse::<u32>() {
                        if let Ok(id) = DeviceId::new(id_num) {
                            rev.insert(v.clone(), id);
                            reg.insert(id, v);
                        }
                    }
                }
            }
        }
        (reg, rev)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let (reg, rev) = SharedState::load_registry(&args.registry_file);
    info!(
        loaded_devices = reg.len(),
        bind = %args.bind,
        relay = %args.relay_public_addr,
        "VeloDesk Signaling Server starting"
    );

    let state = Arc::new(SharedState {
        registry: RwLock::new(reg),
        pubkey_to_id: RwLock::new(rev),
        online_hosts: RwLock::new(HashMap::new()),
        pending_sessions: RwLock::new(HashMap::new()),
        ip_hits: RwLock::new(HashMap::new()),
        next_session_id: AtomicU32::new(rand::thread_rng().gen_range(1000..0x7FFF_FFFF)),
        relay_secret: SharedState::derive_secret(&args.relay_secret),
        relay_public_addr: args.relay_public_addr,
        relay_max_bps: args.relay_max_bps,
        registry_file: args.registry_file,
    });

    // Periodic cleanup of stale pending sessions (> 30s).
    let cleanup_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            let now = Instant::now();
            cleanup_state
                .pending_sessions
                .write()
                .await
                .retain(|_, s| now.duration_since(s.created_at) < Duration::from_secs(30));
        }
    });

    let listener = TcpListener::bind(args.bind).await?;
    loop {
        let (stream, peer_addr) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, peer_addr, st).await {
                warn!(%peer_addr, error = %e, "signaling client disconnected with error");
            }
        });
    }
}

async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<SharedState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<SignalingMessage>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg) {
                if ws_tx.send(Message::Text(json.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut pending_challenge: Option<(DeviceId, [u8; 32], [u8; 32])> = None;
    let mut registered_device: Option<DeviceId> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        let text = match frame {
            Message::Text(t) => t,
            Message::Ping(_) => continue,
            Message::Close(_) => break,
            _ => continue,
        };

        let msg: SignalingMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(SignalingMessage::Error {
                    code: 400,
                    message: format!("invalid json: {e}"),
                });
                continue;
            }
        };

        match msg {
            SignalingMessage::Register {
                device_id,
                public_key_hex,
            } => {
                let pub_bytes = match parse_hex_32(&public_key_hex) {
                    Some(b) => b,
                    None => {
                        let _ = tx.send(SignalingMessage::Error {
                            code: 400,
                            message: "public_key_hex must be 32-byte hex".into(),
                        });
                        continue;
                    }
                };

                // Allocate or verify requested DeviceId binding to Ed25519 pubkey.
                let assigned_id = {
                    let mut reg = state.registry.write().await;
                    let mut rev = state.pubkey_to_id.write().await;
                    if let Some(&existing_id) = rev.get(&public_key_hex) {
                        existing_id
                    } else if let Some(req_id) = device_id {
                        if let Some(owner_pk) = reg.get(&req_id) {
                            if owner_pk != &public_key_hex {
                                let _ = tx.send(SignalingMessage::Error {
                                    code: 403,
                                    message: "device_id belongs to a different Ed25519 identity".into(),
                                });
                                continue;
                            }
                            req_id
                        } else {
                            reg.insert(req_id, public_key_hex.clone());
                            rev.insert(public_key_hex.clone(), req_id);
                            req_id
                        }
                    } else {
                        let mut id = DeviceId::random();
                        while reg.contains_key(&id) {
                            id = DeviceId::random();
                        }
                        reg.insert(id, public_key_hex.clone());
                        rev.insert(public_key_hex.clone(), id);
                        id
                    }
                };
                state.persist_registry().await;

                let mut nonce = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut nonce);
                pending_challenge = Some((assigned_id, pub_bytes, nonce));
                let _ = tx.send(SignalingMessage::RegisterChallenge {
                    device_id: assigned_id,
                    nonce_hex: hex::encode(nonce),
                });
            }

            SignalingMessage::RegisterVerify {
                device_id,
                signature_hex,
            } => {
                let Some((expected_id, pub_bytes, nonce)) = pending_challenge.take() else {
                    let _ = tx.send(SignalingMessage::Error {
                        code: 400,
                        message: "no pending registration challenge".into(),
                    });
                    continue;
                };
                let Some(sig_bytes) = parse_hex_64(&signature_hex) else {
                    let _ = tx.send(SignalingMessage::Error {
                        code: 400,
                        message: "signature_hex must be 64-byte hex".into(),
                    });
                    continue;
                };
                if device_id != expected_id
                    || DeviceIdentity::verify(&pub_bytes, &nonce, &sig_bytes).is_err()
                {
                    let _ = tx.send(SignalingMessage::Error {
                        code: 403,
                        message: "Ed25519 challenge signature verification failed".into(),
                    });
                    continue;
                }

                state.online_hosts.write().await.insert(device_id, tx.clone());
                registered_device = Some(device_id);
                info!(device_id = %device_id, %peer_addr, "host registered online");
                let _ = tx.send(SignalingMessage::RegisterOk { device_id });
            }

            SignalingMessage::ConnectRequest {
                target_device_id,
                viewer_candidates,
            } => {
                if !state.check_rate_limit(peer_addr.ip()).await {
                    let _ = tx.send(SignalingMessage::Error {
                        code: 429,
                        message: "too many connection attempts; try again shortly".into(),
                    });
                    continue;
                }

                let host_tx = state.online_hosts.read().await.get(&target_device_id).cloned();
                let host_pk = state.registry.read().await.get(&target_device_id).cloned();
                let (Some(host_tx), Some(host_pubkey_hex)) = (host_tx, host_pk) else {
                    let _ = tx.send(SignalingMessage::Error {
                        code: 404,
                        message: "target device is offline or does not exist".into(),
                    });
                    continue;
                };

                let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed);
                let mut punch_key = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut punch_key);
                let punch_key_hex = hex::encode(punch_key);

                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let host_token = RelayToken::issue(
                    &state.relay_secret,
                    session_id,
                    now_unix + 600,
                    state.relay_max_bps,
                    true,
                );
                let viewer_token = RelayToken::issue(
                    &state.relay_secret,
                    session_id,
                    now_unix + 600,
                    state.relay_max_bps,
                    false,
                );
                let host_token_hex = hex::encode(host_token.to_bytes());
                let viewer_token_hex = hex::encode(viewer_token.to_bytes());

                state.pending_sessions.write().await.insert(
                    session_id,
                    PendingSession {
                        viewer_tx: tx.clone(),
                        host_pubkey_hex: host_pubkey_hex.clone(),
                        punch_key_hex: punch_key_hex.clone(),
                        relay_token_hex: viewer_token_hex,
                        created_at: Instant::now(),
                    },
                );

                // Forward viewer's candidates + punch key + short-lived host relay token to the Host.
                let _ = host_tx.send(SignalingMessage::SessionOffer {
                    session_id,
                    peer_public_key_hex: String::new(),
                    peer_candidates: viewer_candidates,
                    punch_key_hex,
                    relay_addr: state.relay_public_addr,
                    relay_token_hex: host_token_hex,
                });
                info!(session_id, target = %target_device_id, %peer_addr, "session offer dispatched to host");
            }

            SignalingMessage::SessionAnswer {
                session_id,
                host_candidates,
            } => {
                if let Some(pending) = state.pending_sessions.write().await.remove(&session_id) {
                    let _ = pending.viewer_tx.send(SignalingMessage::SessionOffer {
                        session_id,
                        peer_public_key_hex: pending.host_pubkey_hex,
                        peer_candidates: host_candidates,
                        punch_key_hex: pending.punch_key_hex,
                        relay_addr: state.relay_public_addr,
                        relay_token_hex: pending.relay_token_hex,
                    });
                    info!(session_id, "session answer relayed to viewer");
                }
            }

            other => {
                error!(?other, "unexpected message from client");
            }
        }
    }

    if let Some(dev_id) = registered_device {
        state.online_hosts.write().await.remove(&dev_id);
        info!(device_id = %dev_id, "host disconnected");
    }
    writer.abort();
    Ok(())
}

fn parse_hex_32(s: &str) -> Option<[u8; 32]> {
    let v = hex::decode(s).ok()?;
    v.try_into().ok()
}

fn parse_hex_64(s: &str) -> Option<[u8; 64]> {
    let v = hex::decode(s).ok()?;
    v.try_into().ok()
}
