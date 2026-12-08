//! Batched UDP send/receive on top of `quinn-udp`.
//!
//! One syscall per datagram caps throughput at high packet rates (4K@120fps on a LAN is tens of
//! thousands of datagrams per second). Where the OS supports it, runs of equal-sized datagrams
//! (the shards of one video frame) go out as a single segmentation-offload send (Linux UDP GSO,
//! Windows USO), and receives use `recvmmsg` / GRO / URO. Elsewhere (macOS without Apple's
//! private fast path) it degrades to one datagram per call with identical behaviour.

use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use quinn_udp::{RecvMeta, Transmit, UdpSocketState, BATCH_SIZE};
use tokio::io::Interest;
use tokio::net::UdpSocket;

/// Linux caps one GSO send at 64 KiB of payload.
const MAX_GSO_BYTES: usize = 65_000;

pub struct BatchSocket {
    sock: Arc<UdpSocket>,
    state: UdpSocketState,
    /// Latched true when a segmentation-offload send fails while single-datagram send succeeds
    /// (on Windows `quinn-udp` does not automatically lower `max_gso_segments` on driver rejection).
    gso_disabled: AtomicBool,
}

impl BatchSocket {
    pub fn new(sock: Arc<UdpSocket>) -> io::Result<Self> {
        let state = UdpSocketState::new((&*sock).into())?;
        Ok(Self {
            sock,
            state,
            gso_disabled: AtomicBool::new(false),
        })
    }

    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.sock
    }

    /// Datagrams per segmentation-offload send (1 = no offload on this platform).
    pub fn max_gso_segments(&self) -> usize {
        if self.gso_disabled.load(Ordering::Relaxed) {
            1
        } else {
            self.state.max_gso_segments()
        }
    }

    /// Datagrams the kernel may coalesce into one receive buffer (1 = no GRO/URO).
    pub fn gro_segments(&self) -> usize {
        self.state.gro_segments()
    }

    /// Sends `datagrams` to `dest` in order, coalescing runs of equal-sized datagrams.
    /// A single-datagram error (e.g. `EMSGSIZE` on an MTU probe with DF set, or transient
    /// `ENOBUFS`) never aborts remaining datagrams in the batch; the last error is returned.
    pub async fn send_all(&self, dest: SocketAddr, datagrams: &[Bytes]) -> io::Result<()> {
        let mut last_err: Option<io::Error> = None;
        let mut i = 0;
        while i < datagrams.len() {
            let max_segs = self.max_gso_segments().max(1);
            let len = datagrams[i].len();
            let mut j = i + 1;
            if max_segs > 1 && len > 0 {
                let cap = (MAX_GSO_BYTES / len).clamp(1, max_segs);
                while j < datagrams.len() && j - i < cap && datagrams[j].len() == len {
                    j += 1;
                }
            }
            if j - i == 1 {
                if let Err(e) = self.send_one(dest, &datagrams[i], None).await {
                    last_err = Some(e);
                }
            } else {
                let mut buf = Vec::with_capacity((j - i) * len);
                for d in &datagrams[i..j] {
                    buf.extend_from_slice(d);
                }
                if self.send_one(dest, &buf, Some(len)).await.is_err() {
                    // Driver rejected offload (or transient error); fall back to one-by-one.
                    // If single-datagram send succeeds, latch offload off so Windows USO drivers
                    // don't hit this copy+fail path on every subsequent batch.
                    let mut single_ok = false;
                    for d in &datagrams[i..j] {
                        match self.send_one(dest, d, None).await {
                            Ok(()) => single_ok = true,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    if single_ok && self.state.max_gso_segments() > 1 {
                        self.gso_disabled.store(true, Ordering::Relaxed);
                    }
                }
            }
            i = j;
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    async fn send_one(
        &self,
        dest: SocketAddr,
        contents: &[u8],
        segment: Option<usize>,
    ) -> io::Result<()> {
        let transmit = Transmit {
            destination: dest,
            ecn: None,
            contents,
            segment_size: segment,
            src_ip: None,
        };
        self.sock
            .async_io(Interest::WRITABLE, || {
                self.state.try_send((&*self.sock).into(), &transmit)
            })
            .await
    }

    /// Waits for at least one datagram and reads as many as one batched call returns.
    pub async fn recv(&self, batch: &mut RecvBatch) -> io::Result<()> {
        batch.count = 0;
        let RecvBatch { bufs, metas, count } = batch;
        let n = self
            .sock
            .async_io(Interest::READABLE, || {
                let mut iter = bufs.iter_mut();
                let mut slices: [IoSliceMut<'_>; BATCH_SIZE] =
                    std::array::from_fn(|_| IoSliceMut::new(&mut iter.next().unwrap()[..]));
                self.state.recv((&*self.sock).into(), &mut slices, metas)
            })
            .await?;
        *count = n;
        Ok(())
    }
}

/// Reusable receive buffers for [`BatchSocket::recv`].
pub struct RecvBatch {
    bufs: Vec<Box<[u8]>>,
    metas: Vec<RecvMeta>,
    count: usize,
}

impl RecvBatch {
    /// Buffers sized for `gro_segments` coalesced datagrams each.
    pub fn new(gro_segments: usize) -> Self {
        let buf_len = (gro_segments.max(1) * 1500).clamp(2048, 64 * 1024);
        Self {
            bufs: (0..BATCH_SIZE)
                .map(|_| vec![0u8; buf_len].into_boxed_slice())
                .collect(),
            metas: vec![RecvMeta::default(); BATCH_SIZE],
            count: 0,
        }
    }

    /// Calls `f` for every datagram of the last receive (splitting GRO-coalesced buffers).
    pub fn for_each(&mut self, mut f: impl FnMut(&mut [u8], SocketAddr)) {
        for i in 0..self.count {
            let meta = self.metas[i];
            let stride = if meta.stride == 0 {
                meta.len
            } else {
                meta.stride
            };
            let data = &mut self.bufs[i][..meta.len];
            for chunk in data.chunks_mut(stride.max(1)) {
                f(chunk, meta.addr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batched_send_and_receive_preserve_every_datagram_in_order() {
        let a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let tx = BatchSocket::new(a).unwrap();
        let rx = BatchSocket::new(b.clone()).unwrap();
        let dest = b.local_addr().unwrap();

        // Runs of equal-sized shards (GSO candidates) mixed with odd sizes.
        let mut sent: Vec<Bytes> = Vec::new();
        for frame in 0..6u8 {
            for i in 0..40u8 {
                sent.push(Bytes::from(vec![frame ^ i; 1236]));
            }
            sent.push(Bytes::from(vec![0xEE; 77 + frame as usize]));
        }
        tx.send_all(dest, &sent).await.unwrap();

        let mut batch = RecvBatch::new(rx.gro_segments());
        let mut got: Vec<Vec<u8>> = Vec::new();
        while got.len() < sent.len() {
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv(&mut batch))
                .await
                .expect("datagrams must arrive")
                .unwrap();
            batch.for_each(|d, _| got.push(d.to_vec()));
        }
        assert_eq!(got.len(), sent.len());
        for (g, s) in got.iter().zip(&sent) {
            assert_eq!(g.as_slice(), s.as_ref());
        }
    }
}
