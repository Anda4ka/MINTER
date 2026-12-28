//! Vault lifecycle, wallet list, key import. Ported from `lib.rs:358-682, 1755-1776, 2121-2160`.

use std::sync::Arc;

use crate::dto::{ImportResultDto, UiStatus};
use crate::files::{read_text_file_blocking, resolve_import_source, MAX_IMPORT_FILES};
use crate::state::AppState;

pub fn accept_burner(state: &Arc<AppState>) {
    state.session.lock().accept_burner_warning();
}

/// Vault ops run 600k-iteration PBKDF2 (up to 3 derivations each) and must not
/// occupy an async worker; run them on the blocking pool.
pub async fn unlock(state: &Arc<AppState>, password: String) -> Result<usize, String> {
    let state = state.clone();
    // Snapshot what the derivation needs, then release the lock. Holding the
    // session mutex across 600k PBKDF2 rounds blocked the `get_status` poll,
    // freezing the UI for the whole unlock — the very symptom moving to the
    // blocking pool was meant to remove.
    {
        let s = state.session.lock();
        if !s.burner_accepted {
            return Err("Accept burner-wallet warning first".to_string());
        }
    }
    let session_snapshot = state.session.lock().clone();
    let mut unlocked = tokio::task::spawn_blocking(move || {
        let mut s = session_snapshot;
        // No lock held here: this is the expensive PBKDF2 work.
        s.unlock(&password).map(|n| (s, n))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    // Re-check under the lock and install only the unlocked key material, so a
    // concurrent lock/settings change is not clobbered by the stale snapshot.
    let mut s = state.session.lock();
    if !s.burner_accepted {
        return Err("Accept burner-wallet warning first".to_string());
    }
    s.adopt_unlocked(&mut unlocked.0);
    // Phase 4: after unlock, migrate the legacy plaintext OpenSea key into
    // the encrypted store (import → verify → only then clear plaintext via
    // the atomic config save). Idempotent; on any error the config stays
    // untouched and the next unlock retries.
    if let Err(e) = s.migrate_legacy_opensea_key() {
        eprintln!("vault: legacy OpenSea key migration failed: {e}");
    }
    state.touch_activity();
    Ok(unlocked.1)
}

/// Clear signers + password from RAM (idle lock / manual lock).
///
/// Money paths operate on a `Session` **clone**, so `Session::lock()` cannot
/// reach their copy. Previously this checked "is a run active?" and then took
/// the session mutex as two separate steps: a run starting in between was
/// missed, `lock_vault` cleared only the original, and the UI reported "Locked"
/// while the run kept signing with live keys.
///
/// Holding the session lock across the check closes that window, because every
/// money path clones the session under the same mutex.
pub fn lock_vault(state: &Arc<AppState>) -> Result<String, String> {
    let mut s = state.session.lock();
    if state.mint_running() {
        return Err("Cannot lock vault while a mint is running — Stop first".into());
    }
    // A calendar scan holds a Session clone with private keys while a single
    // slug is in flight; locking under it would leave the UI showing
    // "Locked" while SIWE keeps running with live keys.
    if state.calendar_scan_running() {
        return Err("Cannot lock vault while a calendar scan is running — Stop it first".into());
    }
    s.lock();
    crate::copy_mint::on_vault_lock(state);
    drop(s);
    // Server-only: uploaded key lists are cleartext on disk until the
    // operator locks up — locking takes them with it. Entries the server
    // did not create (desktop-picked operator files) are only forgotten;
    // their files are never ours to delete, wherever they live.
    let drained = state.picked_files.lock().drain();
    for entry in drained {
        if entry.upload_owned {
            let _ = std::fs::remove_file(entry.path);
        }
    }
    Ok("Vault locked".into())
}

/// Frontend heartbeat for the server-side idle lock.
///
/// The auto-lock timer used to live entirely in JS, so a compromised or wedged
/// client simply never locked and the password stayed resident in RAM. Rust
/// now owns the timer; the UI only reports that the operator is present.
pub fn note_activity(state: &Arc<AppState>) {
    state.touch_activity();
}

pub fn get_status(state: &Arc<AppState>) -> UiStatus {
    let s = state.session.lock();
    let (hint_title, hint_body) = if !s.has_wallets() {
        (
            "What you need next".into(),
            "Import or add burner wallets, then configure RPC in Settings.".into(),
        )
    } else if !s.rpc_configured() {
        (
            "What you need next".into(),
            "Open Settings → set Alchemy API key or custom RPC URLs, then Check Connection.".into(),
        )
    } else if s.dry_run {
        (
            "You're almost ready".into(),
            "Wallets + RPC OK. Dry Run is ON — open Mint Wizard to dry-run a drop.".into(),
        )
    } else {
        (
            "Live mode".into(),
            "LIVE is on — real transactions. Prefer Dry Run until you are sure.".into(),
        )
    };
    UiStatus {
        unlocked: s.is_unlocked(),
        vault_label: if s.is_unlocked() {
            "Unlocked".into()
        } else if s.vault_exists() {
            "Locked".into()
        } else {
            "No vault".into()
        },
        wallet_count: s.signers.len(),
        dry_run: s.dry_run,
        network: s.network_label.clone(),
        rpc: s.rpc_status.clone(),
        rpc_ok: s.rpc_configured(),
        proxy_count: s.proxy_count,
        hint_title,
        hint_body,
    }
}

pub fn list_wallets(state: &Arc<AppState>) -> Vec<minter_core::WalletInfo> {
    state.session.lock().list_wallets()
}

pub async fn add_key(state: &Arc<AppState>, private_key: String) -> Result<String, String> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        state
            .session
            .lock()
            .add_key(&private_key)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn import_file(
    state: &Arc<AppState>,
    token: Option<String>,
    path: Option<String>,
) -> Result<ImportResultDto, String> {
    let resolved = resolve_import_source(state, token, path)?;
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        state
            .session
            .lock()
            .import_file_detailed(&resolved)
            .map(ImportResultDto::from)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn import_files(
    state: &Arc<AppState>,
    tokens: Option<Vec<String>>,
    paths: Option<Vec<String>>,
) -> Result<ImportResultDto, String> {
    // Bound the fan-out: an unbounded list multiplied every per-file cost.
    let token_list = tokens.unwrap_or_default();
    let path_list = paths.unwrap_or_default();
    if token_list.len() + path_list.len() > MAX_IMPORT_FILES {
        return Err(format!("Too many files (max {MAX_IMPORT_FILES})"));
    }

    let mut resolved: Vec<std::path::PathBuf> = Vec::new();
    for t in token_list {
        resolved.push(resolve_import_source(state, Some(t), None)?);
    }
    for p in path_list {
        resolved.push(resolve_import_source(state, None, Some(p))?);
    }
    if resolved.is_empty() {
        return Err("No files to import".into());
    }

    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        state
            .session
            .lock()
            .import_files_detailed(&resolved)
            .map(ImportResultDto::from)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn import_keys_text(
    state: &Arc<AppState>,
    text: String,
) -> Result<ImportResultDto, String> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        state
            .session
            .lock()
            .import_keys_text_detailed(&text)
            .map(ImportResultDto::from)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub async fn remove_wallet(state: &Arc<AppState>, address: String) -> Result<(), String> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        state
            .session
            .lock()
            .remove_wallet(&address)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn security_status(state: &Arc<AppState>) -> minter_core::SecurityStatus {
    state.session.lock().security_status()
}

pub fn clear_auth_cache(state: &Arc<AppState>) -> Result<String, String> {
    state
        .session
        .lock()
        .clear_auth_cache()
        .map_err(|e| e.to_string())
}

/// Read a text file the operator uploaded.
///
/// Takes an opaque **token**, never a path. The desktop signature once accepted
/// any path from the webview, which made this an arbitrary local file read: the
/// extension allowlist still permitted every `.txt`/`.csv` on the machine (seed
/// phrases, exported password CSVs), the `PROTECTED` filename list was dead code
/// and could be bypassed with a hardlink, and UNC paths turned it into an SMB
/// fetch that leaked NTLM credentials while bypassing the CSP.
///
/// Only a path this process itself registered can be read, so a compromised
/// client cannot name a target at all.
pub async fn read_text_file(state: &Arc<AppState>, token: String) -> Result<String, String> {
    let path = state
        .picked_files
        .lock()
        .get(&token)
        .ok_or_else(|| String::from("Unknown file token — pick the file again"))?;

    tokio::task::spawn_blocking(move || read_text_file_blocking(&path))
        .await
        .map_err(|e| e.to_string())?
}
