#!/usr/bin/env bash
set -euo pipefail

# One-click deploy script for VeloDesk Signaling + Relay onto Aliyun (101.132.112.12).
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

echo "==> Building release binaries on remote Ubuntu server (x86_64)"
ssh "${SERVER}" "bash -lc '
  if ! command -v cargo >/dev/null 2>&1; then
    curl https://sh.rustup.rs -sSf | sh -s -- -y
    source \$HOME/.cargo/env
  fi
  cd /opt/velodesk-src
  cargo build --release -p velodesk-signaling -p velodesk-relay
  cp target/release/velodesk-signaling target/release/velodesk-relay /opt/velodesk/
'"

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

echo "==> Installing and starting systemd services"
scp deploy/systemd/velodesk-signaling.service deploy/systemd/velodesk-relay.service "${SERVER}:/etc/systemd/system/"
ssh "${SERVER}" "systemctl daemon-reload && systemctl enable --now velodesk-signaling velodesk-relay && systemctl --no-pager status velodesk-signaling velodesk-relay"
