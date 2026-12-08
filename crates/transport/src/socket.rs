use std::net::{SocketAddr, UdpSocket as StdUdpSocket};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

/// Default 8 MiB UDP kernel buffer target for 4K@60/120fps bursts (prevents OS tail drops on large IDRs).
pub const DEFAULT_UDP_SOCKET_BUF_BYTES: usize = 8 * 1024 * 1024;

/// High-throughput 16 MiB target for Relay / LAN 4K@120fps hubs.
pub const HIGH_UDP_SOCKET_BUF_BYTES: usize = 16 * 1024 * 1024;

/// Binds a non-blocking std `UdpSocket` with OS `SO_RCVBUF`/`SO_SNDBUF` tuned for high-bitrate video bursts.
/// Gracefully steps down when the OS enforces a lower cap (e.g., macOS `kern.ipc.maxsockbuf` or Linux `rmem_max`).
pub fn bind_tuned_std_udp_socket(
    addr: SocketAddr,
    target_buf_bytes: usize,
) -> std::io::Result<StdUdpSocket> {
    bind_std(addr, target_buf_bytes, false)
}

/// Like [`bind_tuned_udp_socket`], with `SO_REUSEPORT` on Unix so several sockets (one per worker
/// thread) can share the port; Linux spreads incoming flows across them by 4-tuple hash.
pub fn bind_tuned_udp_socket_reuseport(
    addr: SocketAddr,
    target_buf_bytes: usize,
) -> std::io::Result<UdpSocket> {
    UdpSocket::from_std(bind_std(addr, target_buf_bytes, true)?)
}

fn bind_std(
    addr: SocketAddr,
    target_buf_bytes: usize,
    reuse_port: bool,
) -> std::io::Result<StdUdpSocket> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_nonblocking(true)?;
    #[cfg(unix)]
    if reuse_port {
        sock.set_reuse_port(true)?;
    }
    #[cfg(not(unix))]
    let _ = reuse_port;
    sock.bind(&addr.into())?;

    let applied_rx = apply_buffer_ladder(target_buf_bytes, |sz| sock.set_recv_buffer_size(sz));
    let applied_tx = apply_buffer_ladder(target_buf_bytes, |sz| sock.set_send_buffer_size(sz));
    let actual_rx = sock.recv_buffer_size().unwrap_or(applied_rx);
    let actual_tx = sock.send_buffer_size().unwrap_or(applied_tx);

    tracing::debug!(
        %addr,
        requested = target_buf_bytes,
        actual_rx,
        actual_tx,
        "bound tuned high-throughput UDP socket"
    );

    Ok(sock.into())
}

/// Binds a Tokio async `UdpSocket` with enlarged OS `SO_RCVBUF`/`SO_SNDBUF` buffers.
pub fn bind_tuned_udp_socket(
    addr: SocketAddr,
    target_buf_bytes: usize,
) -> std::io::Result<UdpSocket> {
    let std_sock = bind_tuned_std_udp_socket(addr, target_buf_bytes)?;
    UdpSocket::from_std(std_sock)
}

fn apply_buffer_ladder<F>(target: usize, mut setter: F) -> usize
where
    F: FnMut(usize) -> std::io::Result<()>,
{
    const LADDER: &[usize] = &[
        16 * 1024 * 1024,
        8 * 1024 * 1024,
        4 * 1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
        256 * 1024,
    ];
    if target > 0 && setter(target).is_ok() {
        return target;
    }
    for &sz in LADDER {
        if sz < target && setter(sz).is_ok() {
            return sz;
        }
    }
    0
}
