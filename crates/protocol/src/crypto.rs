use aes_gcm::{
    aead::{AeadInPlace, KeyInit, Tag},
    Aes128Gcm,
};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::{rngs::OsRng, RngCore};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};

use crate::error::{ProtocolError, Result};
use crate::fec::{decode_fec_frag_idx, MAX_DATA_SHARDS, MAX_STRIPES, MAX_STRIPE_PARITY};
use crate::header::{
    MsgType, PacketFlags, PacketHeader, WirePacket, AEAD_TAG_LEN, HEADER_LEN,
    MAX_PLAINTEXT_PAYLOAD_LEN, PROTOCOL_VERSION,
};
use crate::messages::constant_time_eq;

/// Cipher preference bitmask advertised in `HandshakeInit`.
pub mod cipher_prefs {
    pub const AES_128_GCM: u8 = 1 << 0;
    pub const CHACHA20_POLY1305: u8 = 1 << 1;
    pub const ALL: u8 = AES_128_GCM | CHACHA20_POLY1305;
}

/// Active AEAD cipher suite negotiated during the 1-RTT E2EE handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CipherSuite {
    /// Hardware-accelerated AES-128-GCM (AES-NI on x86_64, ARMv8 Crypto on Apple Silicon).
    Aes128Gcm = 1,
    /// Portable software-fast ChaCha20-Poly1305 fallback.
    ChaCha20Poly1305 = 2,
}

impl CipherSuite {
    pub fn preferred_for_prefs(prefs: u8) -> Result<Self> {
        if (prefs & cipher_prefs::AES_128_GCM) != 0 {
            Ok(Self::Aes128Gcm)
        } else if (prefs & cipher_prefs::CHACHA20_POLY1305) != 0 {
            Ok(Self::ChaCha20Poly1305)
        } else {
            Err(ProtocolError::Crypto("no mutually supported AEAD cipher suite"))
        }
    }

    pub fn to_pref_bit(self) -> u8 {
        match self {
            Self::Aes128Gcm => cipher_prefs::AES_128_GCM,
            Self::ChaCha20Poly1305 => cipher_prefs::CHACHA20_POLY1305,
        }
    }
}

impl TryFrom<u8> for CipherSuite {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::Aes128Gcm),
            2 => Ok(Self::ChaCha20Poly1305),
            _ => Err(ProtocolError::InvalidField("cipher_suite")),
        }
    }
}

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

/// Handshake Init sent by Viewer (unencrypted, 66 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeInit {
    pub version: u8,
    pub cipher_prefs: u8,
    pub viewer_ephemeral_pub: [u8; 32],
    pub viewer_nonce: [u8; 32],
}

impl HandshakeInit {
    pub const WIRE_LEN: usize = 66;

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::WIRE_LEN);
        buf.put_u8(self.version);
        buf.put_u8(self.cipher_prefs);
        buf.put_slice(&self.viewer_ephemeral_pub);
        buf.put_slice(&self.viewer_nonce);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.len() < Self::WIRE_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: data.len(),
            });
        }
        let version = data.get_u8();
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let cipher_prefs = data.get_u8();
        let mut viewer_ephemeral_pub = [0u8; 32];
        let mut viewer_nonce = [0u8; 32];
        data.copy_to_slice(&mut viewer_ephemeral_pub);
        data.copy_to_slice(&mut viewer_nonce);
        Ok(Self {
            version,
            cipher_prefs,
            viewer_ephemeral_pub,
            viewer_nonce,
        })
    }
}

/// Handshake Response sent by Host (161 bytes, Ed25519-signed over full transcript).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeResp {
    pub selected_cipher: CipherSuite,
    pub host_ephemeral_pub: [u8; 32],
    pub host_identity_pub: [u8; 32],
    pub host_nonce: [u8; 32],
    pub signature: [u8; 64],
}

impl HandshakeResp {
    pub const WIRE_LEN: usize = 161;

    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(Self::WIRE_LEN);
        buf.put_u8(self.selected_cipher as u8);
        buf.put_slice(&self.host_ephemeral_pub);
        buf.put_slice(&self.host_identity_pub);
        buf.put_slice(&self.host_nonce);
        buf.put_slice(&self.signature);
        buf.freeze()
    }

    pub fn decode(mut data: &[u8]) -> Result<Self> {
        if data.len() < Self::WIRE_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: data.len(),
            });
        }
        let selected_cipher = CipherSuite::try_from(data.get_u8())?;
        let mut host_ephemeral_pub = [0u8; 32];
        let mut host_identity_pub = [0u8; 32];
        let mut host_nonce = [0u8; 32];
        let mut signature = [0u8; 64];
        data.copy_to_slice(&mut host_ephemeral_pub);
        data.copy_to_slice(&mut host_identity_pub);
        data.copy_to_slice(&mut host_nonce);
        data.copy_to_slice(&mut signature);
        Ok(Self {
            selected_cipher,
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
        let mut state = *blake3::keyed_hash(&Self::expand_salt(salt), password.as_bytes()).as_bytes();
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
        Self::start_with_ciphers(session_id, cipher_prefs::ALL)
    }

    pub fn start_with_ciphers(session_id: u32, prefs: u8) -> (Self, HandshakeInit) {
        let ephemeral_secret = X25519Secret::random_from_rng(OsRng);
        let ephemeral_pub = X25519PublicKey::from(&ephemeral_secret);
        let mut viewer_nonce = [0u8; 32];
        OsRng.fill_bytes(&mut viewer_nonce);
        let init = HandshakeInit {
            version: PROTOCOL_VERSION,
            cipher_prefs: prefs,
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

    /// Completes handshake, verifying the Host's Ed25519 identity signature and selected cipher.
    pub fn finish(
        self,
        resp: &HandshakeResp,
        expected_host_identity_pub: &[u8; 32],
    ) -> Result<SessionCrypto> {
        if !constant_time_eq(&resp.host_identity_pub, expected_host_identity_pub) {
            return Err(ProtocolError::InvalidSignature);
        }
        if (self.init.cipher_prefs & resp.selected_cipher.to_pref_bit()) == 0 {
            return Err(ProtocolError::Crypto("host selected unoffered cipher suite"));
        }
        let transcript = compute_transcript(
            self.session_id,
            &self.init,
            resp.selected_cipher,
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
            resp.selected_cipher,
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
    let selected_cipher = CipherSuite::preferred_for_prefs(init.cipher_prefs)?;
    let ephemeral_secret = X25519Secret::random_from_rng(OsRng);
    let host_ephemeral_pub = X25519PublicKey::from(&ephemeral_secret).to_bytes();
    let host_identity_pub = host_identity.public_key_bytes();
    let mut host_nonce = [0u8; 32];
    OsRng.fill_bytes(&mut host_nonce);

    let transcript = compute_transcript(
        session_id,
        init,
        selected_cipher,
        &host_ephemeral_pub,
        &host_identity_pub,
        &host_nonce,
    );
    let signature = host_identity.sign(&transcript);

    let shared = ephemeral_secret.diffie_hellman(&X25519PublicKey::from(init.viewer_ephemeral_pub));
    let crypto = SessionCrypto::from_shared(
        Role::Host,
        session_id,
        selected_cipher,
        shared.as_bytes(),
        &transcript,
    );
    let resp = HandshakeResp {
        selected_cipher,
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
    selected_cipher: CipherSuite,
    host_ephemeral_pub: &[u8; 32],
    host_identity_pub: &[u8; 32],
    host_nonce: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"velodesk-handshake-v2");
    h.update(&session_id.to_be_bytes());
    h.update(&[init.version, init.cipher_prefs, selected_cipher as u8]);
    h.update(&init.viewer_ephemeral_pub);
    h.update(&init.viewer_nonce);
    h.update(host_ephemeral_pub);
    h.update(host_identity_pub);
    h.update(host_nonce);
    *h.finalize().as_bytes()
}

/// Sliding anti-replay window with compile-time word count (`WORDS * 64` positions).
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

/// Zero-allocation fixed ring-bitmap anti-replay tracker for high-FPS fragmented frames.
/// Tracks 64 concurrent frames (~533ms at 120fps / ~1.06s at 60fps), up to 4096 data shards
/// and 2048 Striped FEC parity shards per frame in O(1) time with 0 heap allocations.
struct ReplaySlot {
    frame_id: u32,
    occupied: bool,
    data_bits: [u64; MAX_DATA_SHARDS / 64],                 // 4096 data bits
    fec_bits: [u64; (MAX_STRIPES * MAX_STRIPE_PARITY) / 64], // 2048 FEC bits
}

impl Default for ReplaySlot {
    fn default() -> Self {
        Self {
            frame_id: 0,
            occupied: false,
            data_bits: [0u64; MAX_DATA_SHARDS / 64],
            fec_bits: [0u64; (MAX_STRIPES * MAX_STRIPE_PARITY) / 64],
        }
    }
}

impl ReplaySlot {
    fn clear(&mut self, frame_id: u32) {
        self.frame_id = frame_id;
        self.occupied = true;
        self.data_bits.fill(0);
        self.fec_bits.fill(0);
    }

    fn check_and_set_data(&mut self, idx: usize) -> bool {
        if idx >= MAX_DATA_SHARDS {
            return false;
        }
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if (self.data_bits[word] & mask) != 0 {
            return false;
        }
        self.data_bits[word] |= mask;
        true
    }

    fn check_and_set_fec(&mut self, idx: usize) -> bool {
        if idx >= MAX_STRIPES * MAX_STRIPE_PARITY {
            return false;
        }
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if (self.fec_bits[word] & mask) != 0 {
            return false;
        }
        self.fec_bits[word] |= mask;
        true
    }
}

struct FragmentReplayTracker {
    initialized: bool,
    highest_frame_id: u32,
    slots: Box<[ReplaySlot; Self::FRAME_WINDOW]>,
}

impl Default for FragmentReplayTracker {
    fn default() -> Self {
        Self {
            initialized: false,
            highest_frame_id: 0,
            slots: Box::new(std::array::from_fn(|_| ReplaySlot::default())),
        }
    }
}

impl FragmentReplayTracker {
    const FRAME_WINDOW: usize = 64;

    fn slot_for_frame(&mut self, frame_id: u32) -> Option<&mut ReplaySlot> {
        if !self.initialized {
            self.initialized = true;
            self.highest_frame_id = frame_id;
            let slot = &mut self.slots[(frame_id as usize) % Self::FRAME_WINDOW];
            slot.clear(frame_id);
            return Some(slot);
        }

        if frame_id > self.highest_frame_id {
            let gap = (frame_id - self.highest_frame_id) as usize;
            if gap >= Self::FRAME_WINDOW {
                for slot in self.slots.iter_mut() {
                    slot.occupied = false;
                }
            } else {
                for step in 1..=gap {
                    let fid = self.highest_frame_id + (step as u32);
                    self.slots[(fid as usize) % Self::FRAME_WINDOW].occupied = false;
                }
            }
            self.highest_frame_id = frame_id;
        } else if (self.highest_frame_id - frame_id) as usize >= Self::FRAME_WINDOW {
            return None;
        }

        let slot = &mut self.slots[(frame_id as usize) % Self::FRAME_WINDOW];
        if !slot.occupied || slot.frame_id != frame_id {
            slot.clear(frame_id);
        }
        Some(slot)
    }

    fn check_and_record_data(&mut self, frame_id: u32, frag_idx: u16) -> bool {
        let Some(slot) = self.slot_for_frame(frame_id) else {
            return false;
        };
        slot.check_and_set_data(frag_idx as usize)
    }

    fn check_and_record_fec(&mut self, frame_id: u32, frag_idx: u16) -> bool {
        let (stripe_idx, parity_idx, _parity_cnt) = decode_fec_frag_idx(frag_idx);
        if stripe_idx >= MAX_STRIPES || parity_idx >= MAX_STRIPE_PARITY {
            return false;
        }
        let Some(slot) = self.slot_for_frame(frame_id) else {
            return false;
        };
        slot.check_and_set_fec(stripe_idx * MAX_STRIPE_PARITY + parity_idx)
    }
}

enum AeadEngine {
    Aes128Gcm(Box<Aes128Gcm>),
    ChaCha20Poly1305(Box<ChaCha20Poly1305>),
}

impl AeadEngine {
    fn new(suite: CipherSuite, key32: &[u8; 32]) -> Self {
        match suite {
            CipherSuite::Aes128Gcm => {
                Self::Aes128Gcm(Box::new(Aes128Gcm::new_from_slice(&key32[..16]).expect("16-byte key")))
            }
            CipherSuite::ChaCha20Poly1305 => Self::ChaCha20Poly1305(Box::new(
                ChaCha20Poly1305::new_from_slice(key32).expect("32-byte key"),
            )),
        }
    }

    #[inline]
    fn encrypt_in_place_detached(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> Result<[u8; 16]> {
        let tag = match self {
            Self::Aes128Gcm(c) => c
                .encrypt_in_place_detached(aes_gcm::Nonce::from_slice(nonce), aad, buf)
                .map_err(|_| ProtocolError::Crypto("aes-gcm seal failed"))?,
            Self::ChaCha20Poly1305(c) => c
                .encrypt_in_place_detached(Nonce::from_slice(nonce), aad, buf)
                .map_err(|_| ProtocolError::Crypto("chacha20 seal failed"))?,
        };
        let mut out = [0u8; 16];
        out.copy_from_slice(tag.as_slice());
        Ok(out)
    }

    #[inline]
    fn decrypt_in_place_detached(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        buf: &mut [u8],
        tag: &[u8; 16],
    ) -> Result<()> {
        match self {
            Self::Aes128Gcm(c) => c
                .decrypt_in_place_detached(
                    aes_gcm::Nonce::from_slice(nonce),
                    aad,
                    buf,
                    Tag::<Aes128Gcm>::from_slice(tag),
                )
                .map_err(|_| ProtocolError::Crypto("aes-gcm authentication failed")),
            Self::ChaCha20Poly1305(c) => c
                .decrypt_in_place_detached(
                    Nonce::from_slice(nonce),
                    aad,
                    buf,
                    chacha20poly1305::Tag::from_slice(tag),
                )
                .map_err(|_| ProtocolError::Crypto("chacha20 authentication failed")),
        }
    }
}

/// Active end-to-end AEAD session cipher (hardware AES-128-GCM or ChaCha20-Poly1305)
/// with directional keys, zero-allocation in-place operations, and O(1) anti-replay windows.
pub struct SessionCrypto {
    role: Role,
    session_id: u32,
    cipher_suite: CipherSuite,
    tx_cipher: AeadEngine,
    rx_cipher: AeadEngine,
    tx_nonce_salt: [u8; 4],
    rx_nonce_salt: [u8; 4],
    auth_key: [u8; 32],
    video_replay: FragmentReplayTracker,
    clipboard_replay: FragmentReplayTracker,
    audio_replay: ReplayWindow<4>,
    control_replay: ReplayWindow<32>, // 2048 slots
}

impl SessionCrypto {
    fn from_shared(
        role: Role,
        session_id: u32,
        cipher_suite: CipherSuite,
        shared_secret: &[u8; 32],
        transcript: &[u8; 32],
    ) -> Self {
        let mut ikm = [0u8; 64];
        ikm[..32].copy_from_slice(shared_secret);
        ikm[32..].copy_from_slice(transcript);

        let v2h_key = blake3::derive_key("velodesk-v2-key-viewer-to-host", &ikm);
        let h2v_key = blake3::derive_key("velodesk-v2-key-host-to-viewer", &ikm);
        let v2h_salt = blake3::derive_key("velodesk-v2-salt-viewer-to-host", &ikm);
        let h2v_salt = blake3::derive_key("velodesk-v2-salt-host-to-viewer", &ikm);
        let auth_key = blake3::derive_key("velodesk-v2-auth-key", &ikm);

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
            cipher_suite,
            tx_cipher: AeadEngine::new(cipher_suite, &tx_k),
            rx_cipher: AeadEngine::new(cipher_suite, &rx_k),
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

    pub fn cipher_suite(&self) -> CipherSuite {
        self.cipher_suite
    }

    pub fn auth_key(&self) -> &[u8; 32] {
        &self.auth_key
    }

    /// Zero-allocation in-place seal into a caller-reused `Vec<u8>`.
    /// Output layout: `[16B header (AAD)][encrypted payload][16B AEAD tag]`.
    pub fn seal_into(&self, header: PacketHeader, plaintext: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if plaintext.len() > MAX_PLAINTEXT_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: plaintext.len(),
                max: MAX_PLAINTEXT_PAYLOAD_LEN,
            });
        }
        let mut hdr = header;
        hdr.session_id = self.session_id;
        hdr.flags = hdr.flags.with(PacketFlags::ENCRYPTED);
        let aad = hdr.to_bytes();
        let nonce = build_nonce(&self.tx_nonce_salt, &hdr);

        out.clear();
        out.reserve(HEADER_LEN + plaintext.len() + AEAD_TAG_LEN);
        out.extend_from_slice(&aad);
        out.extend_from_slice(plaintext);
        let tag = self
            .tx_cipher
            .encrypt_in_place_detached(&nonce, &aad, &mut out[HEADER_LEN..])?;
        out.extend_from_slice(&tag);
        Ok(())
    }

    /// Single-allocation seal producing an immutable `Bytes` wire datagram.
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

        let mut out = BytesMut::with_capacity(HEADER_LEN + packet.payload.len() + AEAD_TAG_LEN);
        out.put_slice(&aad);
        out.put_slice(&packet.payload);
        let tag = self
            .tx_cipher
            .encrypt_in_place_detached(&nonce, &aad, &mut out[HEADER_LEN..])?;
        out.put_slice(&tag);
        Ok(out.freeze())
    }

    /// Zero-allocation in-place open directly inside a receive buffer.
    /// On success returns `(header, plaintext_len)`, with decrypted bytes at `buf[HEADER_LEN..HEADER_LEN + plaintext_len]`.
    pub fn open_in_place(&mut self, buf: &mut [u8]) -> Result<(PacketHeader, usize)> {
        if buf.len() < HEADER_LEN + AEAD_TAG_LEN {
            return Err(ProtocolError::BufferTooShort {
                expected: HEADER_LEN + AEAD_TAG_LEN,
                actual: buf.len(),
            });
        }
        let header = PacketHeader::decode(buf)?;
        if !header.flags.is_encrypted() {
            return Err(ProtocolError::Crypto("packet missing ENCRYPTED flag"));
        }
        if header.session_id != self.session_id {
            return Err(ProtocolError::Crypto("session_id mismatch"));
        }

        let mut aad = [0u8; HEADER_LEN];
        aad.copy_from_slice(&buf[..HEADER_LEN]);
        let ct_end = buf.len() - AEAD_TAG_LEN;
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&buf[ct_end..]);
        let nonce = build_nonce(&self.rx_nonce_salt, &header);

        self.rx_cipher
            .decrypt_in_place_detached(&nonce, &aad, &mut buf[HEADER_LEN..ct_end], &tag)?;

        self.record_replay(&header)?;
        Ok((header, ct_end - HEADER_LEN))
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
        let ct_end = raw.len() - AEAD_TAG_LEN;
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&raw[ct_end..]);
        let nonce = build_nonce(&self.rx_nonce_salt, &header);

        let mut plaintext = BytesMut::from(&raw[HEADER_LEN..ct_end]);
        self.rx_cipher
            .decrypt_in_place_detached(&nonce, aad, &mut plaintext, &tag)?;

        self.record_replay(&header)?;

        Ok(WirePacket {
            header,
            payload: plaintext.freeze(),
        })
    }

    fn record_replay(&mut self, header: &PacketHeader) -> Result<()> {
        let accepted = match header.msg_type {
            MsgType::VideoData => self
                .video_replay
                .check_and_record_data(header.frame_id, header.frag_idx),
            MsgType::VideoFec => self
                .video_replay
                .check_and_record_fec(header.frame_id, header.frag_idx),
            MsgType::Clipboard => self
                .clipboard_replay
                .check_and_record_data(header.frame_id, header.frag_idx),
            MsgType::AudioOpus => self.audio_replay.check_and_record(header.frame_id as u64),
            _ => self.control_replay.check_and_record(header.frame_id as u64),
        };
        if !accepted {
            return Err(ProtocolError::ReplayDetected {
                msg_type: header.msg_type as u8,
                seq: ((header.frame_id as u64) << 16) | (header.frag_idx as u64),
            });
        }
        Ok(())
    }
}

/// Deterministic 96-bit nonce unique per `(direction_salt, msg_type, frame_id, frag_idx)`.
fn build_nonce(salt: &[u8; 4], header: &PacketHeader) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0..4].copy_from_slice(salt);
    n[4] = header.msg_type as u8;
    n[5] = 0;
    n[6..10].copy_from_slice(&header.frame_id.to_be_bytes());
    n[10..12].copy_from_slice(&header.frag_idx.to_be_bytes());
    n
}
