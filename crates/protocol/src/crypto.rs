use std::collections::HashSet;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::{rngs::OsRng, RngCore};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};

use crate::error::{ProtocolError, Result};
use crate::header::{
    MsgType, PacketFlags, PacketHeader, WirePacket, AEAD_TAG_LEN, HEADER_LEN,
    MAX_PLAINTEXT_PAYLOAD_LEN, PROTOCOL_VERSION,
};
use crate::messages::constant_time_eq;

/// Persistent Ed25519 device identity stored on disk (prevents Device ID hijacking).
#[derive(Clone)]
pub struct DeviceIdentity {
    signing_key: SigningKey,
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self { signing_key }
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&bytes),
        }
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> Result<()> {
        let vk = VerifyingKey::from_bytes(public_key).map_err(|_| ProtocolError::InvalidSignature)?;
        let sig = Signature::from_bytes(signature);
        vk.verify(message, &sig)
            .map_err(|_| ProtocolError::InvalidSignature)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Viewer,
    Host,
}

/// Handshake Init sent by Viewer (unencrypted, 65 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeInit {
    pub version: u8,
    pub viewer_ephemeral_pub: [u8; 32],
    pub viewer_nonce: [u8; 32],
}

impl HandshakeInit {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(65);
        buf.put_u8(self.version);
        buf.put_slice(&self.viewer_ephemeral_pub);
        buf.put_slice(&self.viewer_nonce);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.len() < 65 {
            return Err(ProtocolError::BufferTooShort {
                expected: 65,
                actual: data.len(),
            });
        }
        let version = data.get_u8();
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let mut viewer_ephemeral_pub = [0u8; 32];
        let mut viewer_nonce = [0u8; 32];
        data.copy_to_slice(&mut viewer_ephemeral_pub);
        data.copy_to_slice(&mut viewer_nonce);
        Ok(Self {
            version,
            viewer_ephemeral_pub,
            viewer_nonce,
        })
    }
}

/// Handshake Response sent by Host (160 bytes, Ed25519-signed over full transcript).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeResp {
    pub host_ephemeral_pub: [u8; 32],
    pub host_identity_pub: [u8; 32],
    pub host_nonce: [u8; 32],
    pub signature: [u8; 64],
}

impl HandshakeResp {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(160);
        buf.put_slice(&self.host_ephemeral_pub);
        buf.put_slice(&self.host_identity_pub);
        buf.put_slice(&self.host_nonce);
        buf.put_slice(&self.signature);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.len() < 160 {
            return Err(ProtocolError::BufferTooShort {
                expected: 160,
                actual: data.len(),
            });
        }
        let mut host_ephemeral_pub = [0u8; 32];
        let mut host_identity_pub = [0u8; 32];
        let mut host_nonce = [0u8; 32];
        let mut signature = [0u8; 64];
        data.copy_to_slice(&mut host_ephemeral_pub);
        data.copy_to_slice(&mut host_identity_pub);
        data.copy_to_slice(&mut host_nonce);
        data.copy_to_slice(&mut signature);
        Ok(Self {
            host_ephemeral_pub,
            host_identity_pub,
            host_nonce,
            signature,
        })
    }
}

/// Encrypted zero-plaintext password challenge sent by Host after handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthChallenge {
    pub password_salt: [u8; 16],
    pub challenge_nonce: [u8; 32],
}

impl AuthChallenge {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(48);
        buf.put_slice(&self.password_salt);
        buf.put_slice(&self.challenge_nonce);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.len() < 48 {
            return Err(ProtocolError::BufferTooShort {
                expected: 48,
                actual: data.len(),
            });
        }
        let mut password_salt = [0u8; 16];
        let mut challenge_nonce = [0u8; 32];
        data.copy_to_slice(&mut password_salt);
        data.copy_to_slice(&mut challenge_nonce);
        Ok(Self {
            password_salt,
            challenge_nonce,
        })
    }
}

/// Encrypted zero-plaintext password proof sent by Viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthProof {
    pub proof: [u8; 32],
}

impl AuthProof {
    pub fn encode(&self) -> Bytes {
        Bytes::copy_from_slice(&self.proof)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < 32 {
            return Err(ProtocolError::BufferTooShort {
                expected: 32,
                actual: data.len(),
            });
        }
        let mut proof = [0u8; 32];
        proof.copy_from_slice(&data[..32]);
        Ok(Self { proof })
    }
}

/// Salted password verifier stored locally on the Host (plaintext password is never stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordVerifier {
    pub salt: [u8; 16],
    pub verifier: [u8; 32],
}

impl PasswordVerifier {
    const ITERATIONS: u32 = 10_000;

    pub fn from_password(password: &str) -> Self {
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let verifier = Self::derive_verifier(password, &salt);
        Self { salt, verifier }
    }

    pub fn derive_verifier(password: &str, salt: &[u8; 16]) -> [u8; 32] {
        // Key-stretched salted BLAKE3 derivation (fast on login, resistant to offline brute-force).
        let mut state = *blake3::keyed_hash(
            &Self::expand_salt(salt),
            password.as_bytes(),
        )
        .as_bytes();
        for i in 0..Self::ITERATIONS {
            let mut h = blake3::Hasher::new();
            h.update(&state);
            h.update(salt);
            h.update(&i.to_be_bytes());
            state = *h.finalize().as_bytes();
        }
        state
    }

    fn expand_salt(salt: &[u8; 16]) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[..16].copy_from_slice(salt);
        out[16..].copy_from_slice(b"velodesk-pw-v001");
        out
    }

    pub fn compute_proof(
        auth_key: &[u8; 32],
        password: &str,
        salt: &[u8; 16],
        challenge_nonce: &[u8; 32],
    ) -> AuthProof {
        let verifier = Self::derive_verifier(password, salt);
        Self::proof_from_verifier(auth_key, &verifier, challenge_nonce)
    }

    pub fn verify_proof(
        &self,
        auth_key: &[u8; 32],
        challenge_nonce: &[u8; 32],
        proof: &AuthProof,
    ) -> bool {
        let expected = Self::proof_from_verifier(auth_key, &self.verifier, challenge_nonce);
        constant_time_eq(&expected.proof, &proof.proof)
    }

    fn proof_from_verifier(
        auth_key: &[u8; 32],
        verifier: &[u8; 32],
        challenge_nonce: &[u8; 32],
    ) -> AuthProof {
        let mut h = blake3::Hasher::new_keyed(auth_key);
        h.update(b"velodesk-auth-proof-v1");
        h.update(verifier);
        h.update(challenge_nonce);
        AuthProof {
            proof: *h.finalize().as_bytes(),
        }
    }
}

/// Viewer-side in-flight handshake state.
pub struct ViewerHandshake {
    session_id: u32,
    ephemeral_secret: X25519Secret,
    init: HandshakeInit,
}

impl ViewerHandshake {
    pub fn start(session_id: u32) -> (Self, HandshakeInit) {
        let ephemeral_secret = X25519Secret::random_from_rng(OsRng);
        let ephemeral_pub = X25519PublicKey::from(&ephemeral_secret);
        let mut viewer_nonce = [0u8; 32];
        OsRng.fill_bytes(&mut viewer_nonce);
        let init = HandshakeInit {
            version: PROTOCOL_VERSION,
            viewer_ephemeral_pub: ephemeral_pub.to_bytes(),
            viewer_nonce,
        };
        (
            Self {
                session_id,
                ephemeral_secret,
                init,
            },
            init,
        )
    }

    /// Completes handshake, verifying the Host's Ed25519 identity signature to prevent MITM.
    pub fn finish(
        self,
        resp: &HandshakeResp,
        expected_host_identity_pub: &[u8; 32],
    ) -> Result<SessionCrypto> {
        if !constant_time_eq(&resp.host_identity_pub, expected_host_identity_pub) {
            return Err(ProtocolError::InvalidSignature);
        }
        let transcript = compute_transcript(
            self.session_id,
            &self.init,
            &resp.host_ephemeral_pub,
            &resp.host_identity_pub,
            &resp.host_nonce,
        );
        DeviceIdentity::verify(expected_host_identity_pub, &transcript, &resp.signature)?;

        let shared = self
            .ephemeral_secret
            .diffie_hellman(&X25519PublicKey::from(resp.host_ephemeral_pub));
        Ok(SessionCrypto::from_shared(
            Role::Viewer,
            self.session_id,
            shared.as_bytes(),
            &transcript,
        ))
    }
}

/// Host-side handshake responder (produces signed response + ready SessionCrypto in 1 RTT).
pub fn host_accept_handshake(
    session_id: u32,
    host_identity: &DeviceIdentity,
    init: &HandshakeInit,
) -> Result<(HandshakeResp, SessionCrypto)> {
    if init.version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(init.version));
    }
    let ephemeral_secret = X25519Secret::random_from_rng(OsRng);
    let host_ephemeral_pub = X25519PublicKey::from(&ephemeral_secret).to_bytes();
    let host_identity_pub = host_identity.public_key_bytes();
    let mut host_nonce = [0u8; 32];
    OsRng.fill_bytes(&mut host_nonce);

    let transcript = compute_transcript(
        session_id,
        init,
        &host_ephemeral_pub,
        &host_identity_pub,
        &host_nonce,
    );
    let signature = host_identity.sign(&transcript);

    let shared = ephemeral_secret.diffie_hellman(&X25519PublicKey::from(init.viewer_ephemeral_pub));
    let crypto = SessionCrypto::from_shared(Role::Host, session_id, shared.as_bytes(), &transcript);
    let resp = HandshakeResp {
        host_ephemeral_pub,
        host_identity_pub,
        host_nonce,
        signature,
    };
    Ok((resp, crypto))
}

fn compute_transcript(
    session_id: u32,
    init: &HandshakeInit,
    host_ephemeral_pub: &[u8; 32],
    host_identity_pub: &[u8; 32],
    host_nonce: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"velodesk-handshake-v1");
    h.update(&session_id.to_be_bytes());
    h.update(&[init.version]);
    h.update(&init.viewer_ephemeral_pub);
    h.update(&init.viewer_nonce);
    h.update(host_ephemeral_pub);
    h.update(host_identity_pub);
    h.update(host_nonce);
    *h.finalize().as_bytes()
}

/// Sliding anti-replay window with compile-time word count (`WORDS * 64` positions).
/// For high-FPS video, 64 words = 4096 slots (~16 full 255-shard frames = ~266ms at 60fps),
/// guaranteeing legitimate NACK retransmissions are never falsely rejected while duplicates are blocked.
#[derive(Debug, Clone)]
struct ReplayWindow<const WORDS: usize> {
    initialized: bool,
    highest: u64,
    bits: [u64; WORDS],
}

impl<const WORDS: usize> Default for ReplayWindow<WORDS> {
    fn default() -> Self {
        Self {
            initialized: false,
            highest: 0,
            bits: [0u64; WORDS],
        }
    }
}

impl<const WORDS: usize> ReplayWindow<WORDS> {
    const WINDOW_SIZE: u64 = (WORDS as u64) * 64;

    fn check_and_record(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            self.set_bit(0);
            return true;
        }
        if seq > self.highest {
            let shift = seq - self.highest;
            self.shift_left(shift);
            self.highest = seq;
            self.set_bit(0);
            true
        } else {
            let diff = self.highest - seq;
            if diff >= Self::WINDOW_SIZE {
                return false;
            }
            if self.get_bit(diff) {
                return false;
            }
            self.set_bit(diff);
            true
        }
    }

    fn get_bit(&self, offset: u64) -> bool {
        let word = (offset / 64) as usize;
        let bit = (offset % 64) as u32;
        (self.bits[word] & (1u64 << bit)) != 0
    }

    fn set_bit(&mut self, offset: u64) {
        let word = (offset / 64) as usize;
        let bit = (offset % 64) as u32;
        self.bits[word] |= 1u64 << bit;
    }

    fn shift_left(&mut self, shift: u64) {
        if shift >= Self::WINDOW_SIZE {
            self.bits = [0u64; WORDS];
            return;
        }
        let word_shift = (shift / 64) as usize;
        let bit_shift = (shift % 64) as u32;
        let mut next = [0u64; WORDS];
        for (i, slot) in next.iter_mut().enumerate() {
            if let Some(s) = i.checked_sub(word_shift) {
                *slot |= self.bits[s] << bit_shift;
                if bit_shift > 0 && s > 0 {
                    *slot |= self.bits[s - 1] >> (64 - bit_shift);
                }
            }
        }
        self.bits = next;
    }
}

/// Frame-indexed anti-replay window for variable-shard streams (video frames & chunked clipboard).
#[derive(Debug, Default)]
struct FragmentReplayTracker {
    highest_frame_id: u32,
    seen: HashSet<(u32, u16)>,
}

impl FragmentReplayTracker {
    const FRAME_WINDOW: u32 = 32;

    fn check_and_record(&mut self, frame_id: u32, frag_idx: u16) -> bool {
        if frame_id > self.highest_frame_id {
            self.highest_frame_id = frame_id;
            let cutoff = self.highest_frame_id.saturating_sub(Self::FRAME_WINDOW);
            if self.seen.len() > 2048 {
                self.seen.retain(|&(fid, _)| fid >= cutoff);
            }
        } else if self.highest_frame_id.saturating_sub(frame_id) >= Self::FRAME_WINDOW {
            return false;
        }
        self.seen.insert((frame_id, frag_idx))
    }
}

/// Active end-to-end ChaCha20-Poly1305 session cipher with directional keys and anti-replay.
pub struct SessionCrypto {
    role: Role,
    session_id: u32,
    tx_cipher: ChaCha20Poly1305,
    rx_cipher: ChaCha20Poly1305,
    tx_nonce_salt: [u8; 4],
    rx_nonce_salt: [u8; 4],
    auth_key: [u8; 32],
    // Separate replay windows per stream domain so video, audio, clipboard, and control never collide.
    video_replay: FragmentReplayTracker,
    clipboard_replay: FragmentReplayTracker,
    audio_replay: ReplayWindow<4>,    // 256 slots (~5s of 20ms Opus packets)
    control_replay: ReplayWindow<16>, // 1024 slots
}

impl SessionCrypto {
    fn from_shared(role: Role, session_id: u32, shared_secret: &[u8; 32], transcript: &[u8; 32]) -> Self {
        let mut ikm = [0u8; 64];
        ikm[..32].copy_from_slice(shared_secret);
        ikm[32..].copy_from_slice(transcript);

        let v2h_key = blake3::derive_key("velodesk-v1-key-viewer-to-host", &ikm);
        let h2v_key = blake3::derive_key("velodesk-v1-key-host-to-viewer", &ikm);
        let v2h_salt = blake3::derive_key("velodesk-v1-salt-viewer-to-host", &ikm);
        let h2v_salt = blake3::derive_key("velodesk-v1-salt-host-to-viewer", &ikm);
        let auth_key = blake3::derive_key("velodesk-v1-auth-key", &ikm);

        let (tx_k, rx_k, tx_s, rx_s) = match role {
            Role::Viewer => (v2h_key, h2v_key, v2h_salt, h2v_salt),
            Role::Host => (h2v_key, v2h_key, h2v_salt, v2h_salt),
        };

        let mut tx_nonce_salt = [0u8; 4];
        tx_nonce_salt.copy_from_slice(&tx_s[..4]);
        let mut rx_nonce_salt = [0u8; 4];
        rx_nonce_salt.copy_from_slice(&rx_s[..4]);

        Self {
            role,
            session_id,
            tx_cipher: ChaCha20Poly1305::new_from_slice(&tx_k).expect("32-byte key"),
            rx_cipher: ChaCha20Poly1305::new_from_slice(&rx_k).expect("32-byte key"),
            tx_nonce_salt,
            rx_nonce_salt,
            auth_key,
            video_replay: FragmentReplayTracker::default(),
            clipboard_replay: FragmentReplayTracker::default(),
            audio_replay: ReplayWindow::default(),
            control_replay: ReplayWindow::default(),
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn auth_key(&self) -> &[u8; 32] {
        &self.auth_key
    }

    /// Encrypts a packet into MTU-safe wire bytes (`16B header || ciphertext || 16B Poly1305 tag`).
    /// The 16-byte header is authenticated as AEAD Associated Data (AAD).
    pub fn seal(&self, packet: &WirePacket) -> Result<Bytes> {
        if packet.payload.len() > MAX_PLAINTEXT_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: packet.payload.len(),
                max: MAX_PLAINTEXT_PAYLOAD_LEN,
            });
        }
        let mut header = packet.header;
        header.session_id = self.session_id;
        header.flags = header.flags.with(PacketFlags::ENCRYPTED);
        let aad = header.to_bytes();
        let nonce = build_nonce(&self.tx_nonce_salt, &header);

        let ciphertext = self
            .tx_cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &packet.payload,
                    aad: &aad,
                },
            )
            .map_err(|_| ProtocolError::Crypto("aead seal failed"))?;

        let mut out = BytesMut::with_capacity(HEADER_LEN + ciphertext.len());
        out.put_slice(&aad);
        out.put_slice(&ciphertext);
        Ok(out.freeze())
    }

    /// Verifies AEAD tag + header integrity + anti-replay window and decrypts the payload.
    pub fn open(&mut self, raw: &[u8]) -> Result<WirePacket> {
        if raw.len() < HEADER_LEN + AEAD_TAG_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: HEADER_LEN + AEAD_TAG_LEN,
                actual: raw.len(),
            });
        }
        let header = PacketHeader::decode(raw)?;
        if !header.flags.is_encrypted() {
            return Err(ProtocolError::Crypto("packet missing ENCRYPTED flag"));
        }
        if header.session_id != self.session_id {
            return Err(ProtocolError::Crypto("session_id mismatch"));
        }

        let aad = &raw[..HEADER_LEN];
        let ciphertext = &raw[HEADER_LEN..];
        let nonce = build_nonce(&self.rx_nonce_salt, &header);

        let plaintext = self
            .rx_cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| ProtocolError::Crypto("aead authentication failed"))?;

        // Check anti-replay AFTER AEAD succeeds so forged packets cannot shift the window.
        let seq = replay_seq(&header);
        let accepted = match header.msg_type {
            MsgType::VideoData | MsgType::VideoFec => self
                .video_replay
                .check_and_record(header.frame_id, header.frag_idx),
            MsgType::Clipboard => self
                .clipboard_replay
                .check_and_record(header.frame_id, header.frag_idx),
            MsgType::AudioOpus => self.audio_replay.check_and_record(seq),
            _ => self.control_replay.check_and_record(seq),
        };
        if !accepted {
            return Err(ProtocolError::ReplayDetected {
                msg_type: header.msg_type as u8,
                seq,
            });
        }

        Ok(WirePacket {
            header,
            payload: Bytes::from(plaintext),
        })
    }
}

/// Deterministic 96-bit nonce unique per `(direction_salt, msg_type, frame_id, frag_idx)`.
fn build_nonce(salt: &[u8; 4], header: &PacketHeader) -> Nonce {
    let mut n = [0u8; 12];
    n[0..4].copy_from_slice(salt);
    n[4] = header.msg_type as u8;
    n[5] = 0; // reserved
    n[6..10].copy_from_slice(&header.frame_id.to_be_bytes());
    n[10..12].copy_from_slice(&header.frag_idx.to_be_bytes());
    *Nonce::from_slice(&n)
}

/// Monotonic sequence key for anti-replay tracking.
fn replay_seq(header: &PacketHeader) -> u64 {
    match header.msg_type {
        MsgType::VideoData | MsgType::VideoFec => {
            // Pack frame_id (upper) + frag_idx (lower 8 bits; MAX_TOTAL_RS_SHARDS = 255).
            ((header.frame_id as u64) << 8) | ((header.frag_idx as u64) & 0xFF)
        }
        _ => header.frame_id as u64,
    }
}
