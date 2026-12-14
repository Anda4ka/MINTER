//! OpenSea application-key management (Phase 4). Thin commands over the
//! encrypted key store; no endpoint ever reveals or exports a secret.

use std::sync::Arc;

use crate::dto::{
    OsKeyDeleteInput, OsKeyGenerateInput, OsKeyHealthInput, OsKeyImportInput,
};
use crate::state::AppState;

pub fn opensea_keys_status(
    state: &Arc<AppState>,
) -> Result<minter_core::os_keys::OsKeysReport, String> {
    let s = state.session.lock();
    s.opensea_keys_status().map_err(|e| e.to_string())
}

/// Write-only secret input; the response carries only the internal id.
pub fn opensea_key_import(
    state: &Arc<AppState>,
    input: OsKeyImportInput,
) -> Result<String, String> {
    let s = state.session.lock();
    let source = match input.source.as_deref().unwrap_or("developer") {
        "developer" => minter_core::os_keys::KeySource::Developer,
        "legacy" => minter_core::os_keys::KeySource::LegacyImported,
        other => return Err(format!("unknown key source '{other}' (developer|legacy)")),
    };
    s.opensea_key_import(input.secret.trim(), source, input.expires_at)
        .map_err(|e| e.to_string())
}

/// Instant issuance from the configured issuer endpoint. Explicit typed
/// confirm; issuer 429 → hard cooldown, never rotation.
pub async fn opensea_key_generate(
    state: &Arc<AppState>,
    input: OsKeyGenerateInput,
) -> Result<minter_core::os_keys::OsKeyStatus, String> {
    if input.confirm.as_deref().unwrap_or("") != "GENERATE" {
        return Err("type GENERATE to issue an instant OpenSea key".into());
    }
    let s = state.session.lock().clone();
    s.opensea_key_generate().await.map_err(|e| e.to_string())
}

pub async fn opensea_key_health(
    state: &Arc<AppState>,
    input: OsKeyHealthInput,
) -> Result<minter_core::os_keys::OsKeyStatus, String> {
    let s = state.session.lock().clone();
    s.opensea_key_health(&input.key_id)
        .await
        .map_err(|e| e.to_string())
}

pub fn opensea_key_delete(
    state: &Arc<AppState>,
    input: OsKeyDeleteInput,
) -> Result<minter_core::os_keys::OsKeyStatus, String> {
    if input.confirm.as_deref().unwrap_or("") != "DELETE" {
        return Err("type DELETE to remove the key".into());
    }
    let s = state.session.lock();
    s.opensea_key_delete(&input.key_id).map_err(|e| e.to_string())
}
