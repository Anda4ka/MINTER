//! Generic encrypted-JSON secret store (Phase 4/5 shared persistence).
//!
//! Same envelope as the wallet vault: AES-256-GCM, PBKDF2 600k, fresh
//! salt+nonce per save, versioned envelope (authenticated inside the GCM
//! plaintext), atomic temp→fsync→rename→fsync(dir), 0700 dir / 0600 file
//! on Unix. Used by the OpenSea key store and the notify webhook store.

use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const SALT_LEN: usize = 32;
const IV_LEN: usize = 12;
const KDF_ITERATIONS: u32 = 600_000;
const ENVELOPE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u32,
    salt: String,
    nonce: String,
    ciphertext: String,
}

pub struct EncryptedJsonStore {
    path: PathBuf,
}

impl EncryptedJsonStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn path_display(&self) -> String {
        self.path.display().to_string()
    }

    fn derive_key(&self, password: &str, salt: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0u8; 32]);
        pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, KDF_ITERATIONS, key.as_mut());
        key
    }

    /// `Ok(None)` when the file does not exist (first use is not an error).
    pub fn load<T: serde::de::DeserializeOwned>(&self, password: &str) -> Result<Option<T>> {
        if !self.exists() {
            return Ok(None);
        }
        let raw = std::fs::read(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let envelope: Envelope = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt store {}", self.path.display()))?;
        if envelope.version != ENVELOPE_VERSION {
            bail!(
                "unsupported envelope version {} (expected {ENVELOPE_VERSION})",
                envelope.version
            );
        }
        let salt = base64_decode(&envelope.salt).context("corrupt salt")?;
        let nonce_bytes = base64_decode(&envelope.nonce).context("corrupt nonce")?;
        let ct = base64_decode(&envelope.ciphertext).context("corrupt ciphertext")?;
        if salt.len() != SALT_LEN || nonce_bytes.len() != IV_LEN {
            bail!("envelope geometry mismatch");
        }
        let key = self.derive_key(password, &salt);
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).context("invalid key")?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(nonce, ct.as_slice())
                .map_err(|_| anyhow::anyhow!("wrong password (or corrupt store)"))?,
        );
        Ok(Some(serde_json::from_slice(plaintext.as_slice())?))
    }

    pub fn save<T: Serialize>(&self, value: &T, password: &str) -> Result<()> {
        let mut salt = [0u8; SALT_LEN];
        getrandom::getrandom(&mut salt).context("rng")?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let key = self.derive_key(password, &salt);
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).context("invalid key")?;
        let json = Zeroizing::new(serde_json::to_vec(value).context("serialize")?);
        let ct = cipher
            .encrypt(&nonce, json.as_slice())
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        let envelope = Envelope {
            version: ENVELOPE_VERSION,
            salt: base64_encode(&salt),
            nonce: base64_encode(nonce.as_slice()),
            ciphertext: base64_encode(&ct),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&envelope).context("serialize envelope")?);
        self.atomic_write(&bytes)
    }

    fn atomic_write(&self, data: &[u8]) -> Result<()> {
        let parent = self.path.parent().filter(|p: &&Path| !p.as_os_str().is_empty());
        if let Some(dir) = parent {
            if !dir.exists() {
                std::fs::create_dir_all(dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let mut tmp_path = self.path.as_os_str().to_owned();
        tmp_path.push(".tmp");
        let tmp_path = PathBuf::from(tmp_path);
        {
            let mut file = std::fs::File::create(&tmp_path)
                .with_context(|| format!("create {}", tmp_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .context("set permissions")?;
            }
            file.write_all(data).context("write temp")?;
            file.sync_all().context("fsync temp")?;
        }
        std::fs::rename(&tmp_path, &self.path).with_context(|| {
            format!("rename {} -> {}", tmp_path.display(), self.path.display())
        })?;
        #[cfg(unix)]
        {
            if let Some(dir) = self.path.parent() {
                if let Ok(d) = std::fs::File::open(dir) {
                    let _ = d.sync_all();
                }
            }
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(s: &str) -> Result<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for ch in s.chars() {
        let v = T
            .iter()
            .position(|&c| c as char == ch)
            .ok_or_else(|| anyhow::anyhow!("invalid base64"))? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize, PartialEq, Debug, Default)]
    struct Payload {
        webhook: String,
    }

    #[test]
    fn roundtrip_wrong_password_and_perms() {
        let dir = std::env::temp_dir().join(format!("secstore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = EncryptedJsonStore::new(dir.join("s.vault"));
        let p = Payload {
            webhook: "https://discord.com/api/webhooks/1/xyz".into(),
        };
        store.save(&p, "pw1").unwrap();
        assert!(store.load::<Payload>("bad").is_err());
        let re: Payload = store.load("pw1").unwrap().unwrap();
        assert_eq!(re, p);
        // Plaintext never on disk.
        let raw = std::fs::read(dir.join("s.vault")).unwrap();
        assert!(!raw.windows(10).any(|w| w == b"discord.com"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("s.vault")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Fresh salt+nonce per save.
        let first = raw.clone();
        store.save(&p, "pw1").unwrap();
        assert_ne!(first, std::fs::read(dir.join("s.vault")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_none_not_error() {
        let dir = std::env::temp_dir().join(format!("secstore-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = EncryptedJsonStore::new(dir.join("absent.vault"));
        assert!(store.load::<Payload>("pw").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
