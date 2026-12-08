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
use crate::header::{
    PacketFlags, PacketHeader, WirePacket, AEAD_TAG_LEN, HEADER_LEN,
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

/// Sliding anti-replay window over the 64-bit transport sequence: a ring bitmap indexed by
/// `seq % WINDOW`, so advancing costs O(skipped packets) and checking is O(1).
struct ReplayRing {
    initialized: bool,
    highest: u64,
    bits: Box<[u64; Self::WORDS]>,
}

impl ReplayRing {
    const WORDS: usize = 256;
    /// 16384 packets: ~330ms of reordering tolerance at 50k packets/s.
    const WINDOW: u64 = (Self::WORDS as u64) * 64;

    fn new() -> Self {
        Self {
            initialized: false,
            highest: 0,
            bits: Box::new([0u64; Self::WORDS]),
        }
    }

    fn bit(seq: u64) -> (usize, u64) {
        let pos = seq % Self::WINDOW;
        ((pos / 64) as usize, 1u64 << (pos % 64))
    }

    /// Returns false for a replayed or too-old sequence number; otherwise records it.
    fn check_and_record(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            let (w, m) = Self::bit(seq);
            self.bits[w] |= m;
            return true;
        }
        if seq > self.highest {
            let advance = seq - self.highest;
            if advance >= Self::WINDOW {
                self.bits.fill(0);
            } else {
                for s in (self.highest + 1)..seq {
                    let (w, m) = Self::bit(s);
                    self.bits[w] &= !m;
                }
            }
            self.highest = seq;
            let (w, m) = Self::bit(seq);
            self.bits[w] |= m;
            return true;
        }
        if self.highest - seq >= Self::WINDOW {
            return false;
        }
        let (w, m) = Self::bit(seq);
        if self.bits[w] & m != 0 {
            return false;
        }
        self.bits[w] |= m;
        true
    }
}

/// Recovers the full 64-bit sequence from its low 32 wire bits: the candidate closest to the
/// highest sequence seen so far (correct while reordering stays far below 2^31 packets).
fn extend_seq(highest: u64, wire: u32) -> u64 {
    const SPAN: u64 = 1 << 32;
    let base = highest & !(SPAN - 1);
    let cand = base | wire as u64;
    let mut best = cand;
    let mut best_dist = cand.abs_diff(highest);
    for alt in [cand.checked_sub(SPAN), cand.checked_add(SPAN)].into_iter().flatten() {
        let d = alt.abs_diff(highest);
        if d < best_dist {
            best = alt;
            best_dist = d;
        }
    }
    best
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
    /// Next transport sequence to send (also the AEAD nonce counter: never reused per key).
    tx_seq: u64,
    replay: ReplayRing,
    /// Full 64-bit sequence of the last successfully opened datagram.
    last_rx_seq: u64,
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
            tx_seq: 0,
            replay: ReplayRing::new(),
            last_rx_seq: 0,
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

    /// Full 64-bit transport sequence of the datagram most recently accepted by `open*`.
    pub fn last_rx_seq(&self) -> u64 {
        self.last_rx_seq
    }

    /// Number of datagrams sealed so far (the next transport sequence).
    pub fn tx_seq(&self) -> u64 {
        self.tx_seq
    }

    /// Assigns the next transport sequence to `header`, returning `(header, nonce)`.
    fn next_tx(&mut self, header: PacketHeader) -> Result<(PacketHeader, [u8; 12])> {
        // 2^48 datagrams is centuries at line rate; refusing beyond it rules out nonce reuse.
        if self.tx_seq >= (1u64 << 48) {
            return Err(ProtocolError::Crypto("transport sequence exhausted; rekey required"));
        }
        let seq = self.tx_seq;
        self.tx_seq += 1;
        let mut hdr = header;
        hdr.session_id = self.session_id;
        hdr.seq = seq as u32;
        hdr.flags = hdr.flags.with(PacketFlags::ENCRYPTED);
        Ok((hdr, build_nonce(&self.tx_nonce_salt, seq)))
    }

    /// Zero-allocation in-place seal into a caller-reused `Vec<u8>`.
    /// Output layout: `[20B header (AAD)][encrypted payload][16B AEAD tag]`.
    pub fn seal_into(
        &mut self,
        header: PacketHeader,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if plaintext.len() > MAX_PLAINTEXT_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: plaintext.len(),
                max: MAX_PLAINTEXT_PAYLOAD_LEN,
            });
        }
        let (hdr, nonce) = self.next_tx(header)?;
        let aad = hdr.to_bytes();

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

    /// Single-allocation seal producing an immutable `Bytes` wire datagram. Every call consumes a
    /// fresh transport sequence, so re-sealing the same packet (a retransmission) is safe.
    pub fn seal(&mut self, packet: &WirePacket) -> Result<Bytes> {
        if packet.payload.len() > MAX_PLAINTEXT_PAYLOAD_LEN {
            return Err(ProtocolError::PayloadTooLarge {
                actual: packet.payload.len(),
                max: MAX_PLAINTEXT_PAYLOAD_LEN,
            });
        }
        let (hdr, nonce) = self.next_tx(packet.header)?;
        let aad = hdr.to_bytes();

        let mut out = BytesMut::with_capacity(HEADER_LEN + packet.payload.len() + AEAD_TAG_LEN);
        out.put_slice(&aad);
        out.put_slice(&packet.payload);
        let tag = self
            .tx_cipher
            .encrypt_in_place_detached(&nonce, &aad, &mut out[HEADER_LEN..])?;
        out.put_slice(&tag);
        Ok(out.freeze())
    }

    /// Validates header fields and derives the receive nonce; returns `(header, seq64, nonce)`.
    fn rx_prepare(&self, raw: &[u8]) -> Result<(PacketHeader, u64, [u8; 12])> {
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
        let seq = extend_seq(self.replay.highest, header.seq);
        Ok((header, seq, build_nonce(&self.rx_nonce_salt, seq)))
    }

    fn rx_accept(&mut self, header: &PacketHeader, seq: u64) -> Result<()> {
        if !self.replay.check_and_record(seq) {
            return Err(ProtocolError::ReplayDetected {
                msg_type: header.msg_type as u8,
                seq,
            });
        }
        self.last_rx_seq = seq;
        Ok(())
    }

    /// Zero-allocation in-place open directly inside a receive buffer.
    /// On success returns `(header, plaintext_len)`, with decrypted bytes at `buf[HEADER_LEN..HEADER_LEN + plaintext_len]`.
    pub fn open_in_place(&mut self, buf: &mut [u8]) -> Result<(PacketHeader, usize)> {
        let (header, seq, nonce) = self.rx_prepare(buf)?;
        let mut aad = [0u8; HEADER_LEN];
        aad.copy_from_slice(&buf[..HEADER_LEN]);
        let ct_end = buf.len() - AEAD_TAG_LEN;
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&buf[ct_end..]);

        self.rx_cipher
            .decrypt_in_place_detached(&nonce, &aad, &mut buf[HEADER_LEN..ct_end], &tag)?;
        self.rx_accept(&header, seq)?;
        Ok((header, ct_end - HEADER_LEN))
    }

    /// Verifies AEAD tag + header integrity + anti-replay window and decrypts the payload.
    pub fn open(&mut self, raw: &[u8]) -> Result<WirePacket> {
        let (header, seq, nonce) = self.rx_prepare(raw)?;
        let aad = &raw[..HEADER_LEN];
        let ct_end = raw.len() - AEAD_TAG_LEN;
        let mut tag = [0u8; AEAD_TAG_LEN];
        tag.copy_from_slice(&raw[ct_end..]);

        let mut plaintext = BytesMut::from(&raw[HEADER_LEN..ct_end]);
        self.rx_cipher
            .decrypt_in_place_detached(&nonce, aad, &mut plaintext, &tag)?;
        self.rx_accept(&header, seq)?;

        Ok(WirePacket {
            header,
            payload: plaintext.freeze(),
        })
    }
}

/// 96-bit nonce `direction_salt || seq64`: unique per datagram because the sender's transport
/// sequence never repeats under one key (each direction has its own key and salt).
fn build_nonce(salt: &[u8; 4], seq: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[0..4].copy_from_slice(salt);
    n[4..12].copy_from_slice(&seq.to_be_bytes());
    n
}
