use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rand::Rng;
use serde::{Deserialize, Serialize};
use velodesk_protocol::{AuthProof, DeviceId, DeviceIdentity, PasswordVerifier};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    /// 60fps ultra-low latency (up to 25 Mbps, H.265/H.264 4:2:0 + 200ms static refinement).
    #[default]
    UltraSmooth,
    /// Razor-sharp text/design focus (up to 30 Mbps, frequent static refinement).
    CrispOffice,
    /// Bandwidth-saver for metered/mobile links (up to 4 Mbps, aggressive VFR).
    LowBandwidth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    pub identity_secret_hex: String,
    pub device_id: Option<DeviceId>,
    pub signaling_url: String,
    pub stun_server: SocketAddr,
    pub permanent_salt_hex: Option<String>,
    pub permanent_verifier_hex: Option<String>,
    pub temp_password_enabled: bool,
    pub quality_preset: QualityPreset,
}

impl HostConfig {
    pub fn default_config_path() -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            if let Ok(home) = std::env::var("HOME") {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("VeloDesk")
                    .join("host.json");
            }
            PathBuf::from("/Library/Application Support/VeloDesk/host.json")
        }
        #[cfg(target_os = "windows")]
        {
            if let Ok(pd) = std::env::var("PROGRAMDATA") {
                return PathBuf::from(pd).join("VeloDesk").join("host.json");
            }
            PathBuf::from("C:\\ProgramData\\VeloDesk\\host.json")
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            PathBuf::from("velodesk_host.json")
        }
    }

    pub fn load_or_init(path: &Path) -> std::io::Result<Self> {
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&raw) {
                return Ok(cfg);
            }
        }
        let identity = DeviceIdentity::generate();
        let cfg = Self {
            identity_secret_hex: hex::encode(identity.secret_bytes()),
            device_id: None,
            signaling_url: "ws://101.132.112.12:18443".into(),
            stun_server: "101.132.112.12:3478".parse().unwrap(),
            permanent_salt_hex: None,
            permanent_verifier_hex: None,
            temp_password_enabled: true,
            quality_preset: QualityPreset::UltraSmooth,
        };
        cfg.save(path)?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn identity(&self) -> DeviceIdentity {
        let bytes = hex::decode(&self.identity_secret_hex)
            .ok()
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
            .unwrap_or_else(|| DeviceIdentity::generate().secret_bytes());
        DeviceIdentity::from_secret_bytes(bytes)
    }

    pub fn set_permanent_password(&mut self, password: &str) {
        if password.is_empty() {
            self.permanent_salt_hex = None;
            self.permanent_verifier_hex = None;
        } else {
            let v = PasswordVerifier::from_password(password);
            self.permanent_salt_hex = Some(hex::encode(v.salt));
            self.permanent_verifier_hex = Some(hex::encode(v.verifier));
        }
    }

    pub fn permanent_verifier(&self) -> Option<PasswordVerifier> {
        let salt: [u8; 16] = hex::decode(self.permanent_salt_hex.as_ref()?)
            .ok()?
            .try_into()
            .ok()?;
        let verifier: [u8; 32] = hex::decode(self.permanent_verifier_hex.as_ref()?)
            .ok()?
            .try_into()
            .ok()?;
        Some(PasswordVerifier { salt, verifier })
    }
}

/// Generates a readable 6-character temporary access code (omits ambiguous 0/O/1/I/l).
pub fn generate_temp_password() -> String {
    const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
    let mut rng = rand::thread_rng();
    (0..6)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Local zero-plaintext dual-password authenticator with 5-strike brute-force IP lockout.
pub struct LocalAuthGuard {
    temp_verifier: Option<PasswordVerifier>,
    permanent_verifier: Option<PasswordVerifier>,
    failed_attempts: HashMap<IpAddr, (u32, Instant)>,
}

impl LocalAuthGuard {
    pub fn new(temp_password: Option<&str>, permanent: Option<PasswordVerifier>) -> Self {
        Self {
            temp_verifier: temp_password.map(PasswordVerifier::from_password),
            permanent_verifier: permanent,
            failed_attempts: HashMap::new(),
        }
    }

    pub fn primary_salt(&self) -> [u8; 16] {
        if let Some(p) = self.permanent_verifier {
            p.salt
        } else if let Some(t) = self.temp_verifier {
            t.salt
        } else {
            [0u8; 16]
        }
    }

    pub fn is_locked_out(&mut self, peer_ip: IpAddr) -> bool {
        if let Some(&(fails, last)) = self.failed_attempts.get(&peer_ip) {
            if fails >= 5 {
                if last.elapsed() < Duration::from_secs(300) {
                    return true;
                }
                self.failed_attempts.remove(&peer_ip);
            }
        }
        false
    }

    /// Verifies encrypted zero-plaintext proof against either permanent or temporary verifier.
    pub fn verify_proof(
        &mut self,
        peer_ip: IpAddr,
        auth_key: &[u8; 32],
        challenge_nonce: &[u8; 32],
        proof: &AuthProof,
    ) -> bool {
        if self.is_locked_out(peer_ip) {
            return false;
        }
        let ok_perm = self
            .permanent_verifier
            .is_some_and(|v| v.verify_proof(auth_key, challenge_nonce, proof));
        let ok_temp = self
            .temp_verifier
            .is_some_and(|v| v.verify_proof(auth_key, challenge_nonce, proof));

        if ok_perm || ok_temp {
            self.failed_attempts.remove(&peer_ip);
            true
        } else {
            let entry = self
                .failed_attempts
                .entry(peer_ip)
                .or_insert((0, Instant::now()));
            entry.0 += 1;
            entry.1 = Instant::now();
            false
        }
    }
}
