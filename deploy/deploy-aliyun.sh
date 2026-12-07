#!/usr/bin/env bash
set -euo pipefail

# One-click deploy script for VeloDesk Signaling + Relay onto Aliyun (101.132.112.12).
# Hardened for low-RAM (1.6G) mainland China servers:
#   - Uses rsproxy.cn mirror for rustup & crates.io (fast downloads in China)
#   - Auto-creates 2G swapfile if swap is 0 (prevents release-build OOM)
#   - Builds with -j 1 + atomic binary swap + systemctl restart (safe for re-deploys)
#
# Required Aliyun Security Group ports (no conflict with existing frps):
#   - TCP 18443 (WebSocket Signaling, or 443 via Nginx WSS)
#   - TCP 18444 (TCP fallback relay)
#   - UDP 3478  (STUN IPv4 reflexive discovery)
#   - UDP 3479  (Authenticated blind UDP relay)

SERVER="${1:-root@101.132.112.12}"
SECRET="${VELODESK_RELAY_SECRET:-$(openssl rand -hex 32)}"

echo "==> Syncing source & deploy manifests to ${SERVER}:/opt/velodesk-src"
ssh "${SERVER}" "mkdir -p /opt/velodesk /opt/velodesk-src"
rsync -az --exclude target --exclude node_modules --exclude .git ./ "${SERVER}:/opt/velodesk-src/"

echo "==> Ensuring 2G swap, China Rust mirror & building release binaries on remote server"
ssh "${SERVER}" 'bash -se' <<'REMOTE_EOF'
set -euo pipefail

if [ "$(swapon --show | wc -l)" -eq 0 ]; then
  echo "==> Creating 2G /swapfile to prevent release build OOM"
  fallocate -l 2G /swapfile 2>/dev/null || dd if=/dev/zero of=/swapfile bs=1M count=2048 status=none
  chmod 600 /swapfile
  mkswap /swapfile >/dev/null
  swapon /swapfile
  grep -q "/swapfile" /etc/fstab || echo "/swapfile none swap sw 0 0" >> /etc/fstab
fi

export RUSTUP_DIST_SERVER="https://rsproxy.cn"
export RUSTUP_UPDATE_ROOT="https://rsproxy.cn/rustup"
if [ -f "$HOME/.cargo/env" ]; then
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "==> Installing Rust toolchain via rsproxy.cn mirror"
  curl --proto '=https' --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh \
    | sh -s -- -y --default-toolchain stable --profile minimal
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi

mkdir -p "$HOME/.cargo"
cat > "$HOME/.cargo/config.toml" <<'CARGO_CFG'
[source.crates-io]
replace-with = "rsproxy-sparse"
[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"
[net]
git-fetch-with-cli = true
CARGO_CFG

echo "==> Building velodesk-signaling and velodesk-relay (-j 1)"
cd /opt/velodesk-src
CARGO_BUILD_JOBS=1 cargo build --release -j 1 -p velodesk-signaling -p velodesk-relay

echo "==> Atomically installing release binaries"
install -m 755 target/release/velodesk-signaling /opt/velodesk/velodesk-signaling.new
install -m 755 target/release/velodesk-relay /opt/velodesk/velodesk-relay.new
mv -f /opt/velodesk/velodesk-signaling.new /opt/velodesk/velodesk-signaling
mv -f /opt/velodesk/velodesk-relay.new /opt/velodesk/velodesk-relay
REMOTE_EOF

echo "==> Writing /opt/velodesk/velodesk.env (preserving existing secret if present)"
ssh "${SERVER}" "if [ ! -f /opt/velodesk/velodesk.env ]; then
cat > /opt/velodesk/velodesk.env <<EOF
VELODESK_SIGNALING_BIND=0.0.0.0:18443
VELODESK_RELAY_PUBLIC_ADDR=101.132.112.12:3479
VELODESK_STUN_BIND=0.0.0.0:3478
VELODESK_UDP_RELAY_BIND=0.0.0.0:3479
VELODESK_TCP_RELAY_BIND=0.0.0.0:18444
VELODESK_RELAY_SECRET=${SECRET}
VELODESK_RELAY_MAX_BPS=20000000
VELODESK_REGISTRY_FILE=/opt/velodesk/velodesk_devices.json
RUST_LOG=info
EOF
chmod 600 /opt/velodesk/velodesk.env
fi"

echo "==> Installing and restarting systemd services"
scp deploy/systemd/velodesk-signaling.service deploy/systemd/velodesk-relay.service "${SERVER}:/etc/systemd/system/"
ssh "${SERVER}" "systemctl daemon-reload && systemctl enable velodesk-signaling velodesk-relay && systemctl restart velodesk-signaling velodesk-relay && systemctl --no-pager status velodesk-signaling velodesk-relay"
