use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Nonce};
use alloy_primitives::Address;
use anyhow::{Context, Result, bail};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::types::*;

pub struct Vault {
    path: PathBuf,
}

impl Vault {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn default_path() -> Self {
        Self::new(VAULT_FILE)
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    fn derive_key(&self, password: &str, salt: &[u8]) -> [u8; 32] {
        let mut key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, VAULT_KDF_ITERATIONS, &mut key);
        key
    }

    fn encrypt(&self, data: &[u8], password: &str) -> Vec<u8> {
        let salt: [u8; VAULT_SALT_LEN] = {
            let mut s = [0u8; VAULT_SALT_LEN];
            getrandom::getrandom(&mut s).expect("rng failed");
            s
        };
        let key = self.derive_key(password, &salt);
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let cipher = Aes256Gcm::new_from_slice(&key).expect("valid key");
        let ciphertext = cipher.encrypt(&nonce, data).expect("encryption succeeded");
        let mut out =
            Vec::with_capacity(VAULT_SALT_LEN + VAULT_IV_LEN + VAULT_TAG_LEN + ciphertext.len());
        out.extend_from_slice(&salt);
        out.extend_from_slice(&nonce);
        out.extend(ciphertext);
        out
    }

    fn decrypt(&self, blob: &[u8], password: &str) -> Result<Vec<u8>> {
        if blob.len() < VAULT_SALT_LEN + VAULT_IV_LEN + VAULT_TAG_LEN {
            bail!("Vault file too small or corrupted");
        }
        let salt = &blob[..VAULT_SALT_LEN];
        let nonce_bytes = &blob[VAULT_SALT_LEN..VAULT_SALT_LEN + VAULT_IV_LEN];
        let nonce = Nonce::from_slice(nonce_bytes);
        let ciphertext = &blob[VAULT_SALT_LEN + VAULT_IV_LEN..];
        let key = self.derive_key(password, salt);
        let cipher = Aes256Gcm::new_from_slice(&key).context("invalid key")?;
        let plaintext = cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| anyhow::anyhow!("wrong password or corrupted vault: {}", e))?;
        Ok(plaintext)
    }

    fn read_entries(&self, password: &str) -> Result<Vec<VaultEntry>> {
        if !self.exists() {
            return Ok(vec![]);
        }
        #[cfg(windows)]
        crate::windows_secrets::restrict(&self.path)?;
        let blob = std::fs::read(&self.path).context("failed to read vault")?;
        let plaintext = zeroize::Zeroizing::new(self.decrypt(&blob, password)?);
        let entries: Vec<VaultEntry> =
            serde_json::from_slice(&plaintext).context("failed to parse vault")?;
        Ok(entries)
    }

    /// Same-directory rename replaces the previous file without a backup gap.
    pub(crate) fn atomic_write(&self, data: &[u8]) -> Result<()> {
        if let Some(dir) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).map_err(|e| anyhow::anyhow!("temporary name: {e}"))?;
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{}.tmp", hex::encode(random)));
        let tmp = PathBuf::from(&name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        let result = (move || -> Result<()> {
            #[cfg(windows)]
            crate::windows_secrets::restrict(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &self.path).context("replace private file")
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&PathBuf::from(name));
        }
        result
    }

    fn write_entries(&self, entries: &[VaultEntry], password: &str) -> Result<()> {
        let json = zeroize::Zeroizing::new(serde_json::to_vec(entries).context("failed to serialize entries")?);
        let encrypted = self.encrypt(&json, password);
        self.atomic_write(&encrypted)
            .context("failed to write vault atomically")?;
        Ok(())
    }

    pub fn add(&self, private_key: &str, password: &str) -> Result<Address> {
        let pk = private_key.strip_prefix("0x").unwrap_or(private_key);
        let signer: Signer = pk.parse().context("invalid private key")?;
        let addr = signer.address();
        let mut entries = self.read_entries(password)?;
        let addr_lower = format!("{:?}", addr).to_lowercase();
        for e in &entries {
            if e.address.to_lowercase() == addr_lower {
                crate::rlog!("Address {} already in vault, skipping", addr);
                return Ok(addr);
            }
        }
        entries.push(VaultEntry {
            address: format!("{:?}", addr),
            key: if private_key.starts_with("0x") {
                private_key.to_string()
            } else {
                format!("0x{}", private_key)
            },
        });
        self.write_entries(&entries, password)?;
        crate::rlog!("Added {} ({} keys total)", addr, entries.len());
        Ok(addr)
    }

    pub fn remove(&self, address: &str, password: &str) -> Result<()> {
        let addr_lower = address.to_lowercase();
        let mut entries = self.read_entries(password)?;
        let before = entries.len();
        entries.retain(|e| e.address.to_lowercase() != addr_lower);
        if entries.len() == before {
            crate::rlog!("Address {} not found in vault", address);
            return Ok(());
        }
        self.write_entries(&entries, password)?;
        crate::rlog!("Removed {} ({} keys remaining)", address, entries.len());
        Ok(())
    }

    pub fn list_addresses(&self, password: &str) -> Result<Vec<String>> {
        let entries = self.read_entries(password)?;
        Ok(entries.iter().map(|e| e.address.clone()).collect())
    }

    pub fn decrypt_keys(&self, password: &str) -> Result<Vec<zeroize::Zeroizing<String>>> {
        let entries = self.read_entries(password)?;
        Ok(entries.iter().map(|e| zeroize::Zeroizing::new(e.key.clone())).collect())
    }

    /// Import private keys from free-form text (one key per line; `#` comments ok).
    pub fn import_from_text(&self, content: &str, password: &str) -> Result<usize> {
        let mut entries = self.read_entries(password)?;
        let mut seen: std::collections::HashSet<String> =
            entries.iter().map(|e| e.address.to_lowercase()).collect();
        let mut added = 0;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // Support "address,key" or "key" only
            let key_part = if line.contains(',') {
                line.split(',').last().unwrap_or(line).trim()
            } else {
                line
            };
            let pk_owned = if key_part.starts_with("0x") || key_part.starts_with("0X") {
                key_part.to_string()
            } else {
                format!("0x{}", key_part)
            };
            let signer: Signer = match pk_owned.parse() {
                Ok(s) => s,
                Err(_) => continue,
            };
            let addr = format!("{:?}", signer.address());
            if seen.contains(&addr.to_lowercase()) {
                continue;
            }
            entries.push(VaultEntry {
                address: addr.clone(),
                key: pk_owned,
            });
            seen.insert(addr.to_lowercase());
            added += 1;
        }
        if added == 0 {
            crate::rlog!("No new keys to import");
            return Ok(0);
        }
        self.write_entries(&entries, password)?;
        crate::rlog!("Imported {} new key(s) ({} total)", added, entries.len());
        Ok(added)
    }

    pub fn import_from_file(&self, filepath: &Path, password: &str) -> Result<usize> {
        let content = std::fs::read_to_string(filepath).context("failed to read import file")?;
        self.import_from_text(&content, password)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_vault_path(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "minter_vault_test_{}_{}_{}",
            std::process::id(),
            n,
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("keys.vault")
    }

    fn cleanup_vault_path(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let vault = Vault::new("test_vault_tmp.bin");
        let password = "test_password_123";
        let plaintext = b"{\"test\":\"data\"}";

        let encrypted = vault.encrypt(plaintext, password);
        assert_ne!(&encrypted[..], plaintext);

        let decrypted = vault.decrypt(&encrypted, password).unwrap();
        assert_eq!(decrypted.as_slice(), plaintext);
    }

    #[test]
    fn decrypt_wrong_password_fails() {
        let vault = Vault::new("test_vault_tmp.bin");
        let encrypted = vault.encrypt(b"secret", "correct_pw");

        assert!(vault.decrypt(&encrypted, "wrong_pw").is_err());
    }

    #[test]
    fn write_entries_atomic_roundtrip() {
        let path = unique_vault_path("roundtrip");
        let vault = Vault::new(&path);
        let password = "atomic_pw_1";

        let entries = vec![VaultEntry {
            address: "0xabc".to_string(),
            key: "0xdead".to_string(),
        }];
        vault.write_entries(&entries, password).unwrap();

        assert!(path.exists());
        // Temp / bak leftovers should not remain after success.
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        assert!(!PathBuf::from(tmp).exists());
        let mut bak = path.as_os_str().to_owned();
        bak.push(".bak");
        assert!(!PathBuf::from(bak).exists());

        let loaded = vault.read_entries(password).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].address, "0xabc");
        assert_eq!(loaded[0].key, "0xdead");

        cleanup_vault_path(&path);
    }

    #[test]
    fn write_entries_overwrite_preserves_readable_vault() {
        let path = unique_vault_path("overwrite");
        let vault = Vault::new(&path);
        let password = "atomic_pw_2";

        vault
            .write_entries(
                &[VaultEntry {
                    address: "0x1".to_string(),
                    key: "0xaaa".to_string(),
                }],
                password,
            )
            .unwrap();

        vault
            .write_entries(
                &[
                    VaultEntry {
                        address: "0x1".to_string(),
                        key: "0xaaa".to_string(),
                    },
                    VaultEntry {
                        address: "0x2".to_string(),
                        key: "0xbbb".to_string(),
                    },
                ],
                password,
            )
            .unwrap();

        let loaded = vault.read_entries(password).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].address, "0x2");

        // File must be non-empty encrypted blob, not truncated garbage.
        let meta = std::fs::metadata(&path).unwrap();
        assert!(meta.len() > 32);

        cleanup_vault_path(&path);
    }

    #[test]
    fn atomic_write_bytes_roundtrip() {
        let path = unique_vault_path("bytes");
        let vault = Vault::new(&path);
        let payload = b"not-empty-vault-payload-bytes";
        vault.atomic_write(payload).unwrap();
        let read = std::fs::read(&path).unwrap();
        assert_eq!(read, payload);
        cleanup_vault_path(&path);
    }
}
