//! Settings, proxies and connection probes. Ported from `lib.rs:679-1050, 1544-1551, 1778-1805`.

use std::sync::Arc;

use crate::dto::{ProbeNetworksInput, SaveSettingsInput, SettingsDto, WalletBalancesInput};
use crate::state::{net_slot, AppState};

pub fn get_settings(state: &Arc<AppState>) -> SettingsDto {
    let s = state.session.lock();
    SettingsDto::from_session(&s)
}

/// Execution-engine status for the UI: current mode, default (rollback),
/// effective caps and which paths the engine actually serves.
pub fn execution_status(state: &Arc<AppState>) -> serde_json::Value {
    use minter_core::strategy::wiring::StrategyExecutionSettings;
    let s = state.session.lock();
    let se: &StrategyExecutionSettings = &s.settings.strategy_execution;
    let caps = minter_core::strategy::effective_caps(se, &Default::default())
        .map_err(|e| e.to_string())
        .and_then(|c| serde_json::to_value(caps_dto(&c)).map_err(|e| e.to_string()));
    serde_json::json!({
        "engine": se.engine.as_str(),
        "defaultEngine": "legacy",
        "caps": caps.unwrap_or_else(|e| serde_json::json!({"error": e})),
        "supportedPaths": {
            "openseaStandard": true,
            "rawMint": true,
            "rawMintFlashbots": true,
            "rawSniperCustom": true,
            "scatter": false,
            "advancedStrategies": false,
        },
    })
}

fn caps_dto(caps: &minter_core::strategy::TxSafetyCaps) -> serde_json::Value {
    use minter_core::amount::units_to_decimal;
    serde_json::json!({
        "maxGasLimit": caps.max_gas_limit,
        "maxFeeGwei": units_to_decimal(caps.max_fee_gwei, 9),
        "maxPriorityFeeGwei": units_to_decimal(caps.max_priority_fee_gwei, 9),
        "maxValueEth": units_to_decimal(caps.max_value_wei, 18),
        "maxFeeEthPerTx": units_to_decimal(caps.max_fee_wei_per_tx, 18),
        "maxTotalValueEth": units_to_decimal(caps.max_total_value_wei, 18),
        "maxTotalFeeEth": units_to_decimal(caps.max_total_fee_wei, 18),
        "maxAttemptsPerWallet": caps.max_attempts_per_wallet,
        "maxTotalTxs": caps.max_total_txs,
    })
}

/// Switch execution engine (`legacy` | `strategy`). Persisted immediately;
/// refused while a run is active (prompt §3.1: no mid-run mode change).
pub async fn set_execution_engine(
    state: &Arc<AppState>,
    engine: String,
) -> Result<serde_json::Value, String> {
    use std::sync::atomic::Ordering;

    let parsed =
        minter_core::strategy::ExecutionEngine::parse(&engine).map_err(|e| e.to_string())?;
    {
        let s = state.session.lock();
        // Validate the caps block BEFORE arming strategy mode: a broken caps
        // config must not be discovered mid-run.
        minter_core::strategy::effective_caps(&s.settings.strategy_execution, &Default::default())
            .map_err(|e| format!("strategy caps invalid: {e:#}"))?;
    }
    if state.run_state.load(Ordering::SeqCst) != crate::state::run_state::IDLE {
        return Err("a run is active — switch the execution engine between runs".into());
    }
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let mut s = state.session.lock();
        s.settings.strategy_execution.engine = parsed;
        s.save_settings().map_err(|e| e.to_string())?;
        drop(s);
        Ok(execution_status(&state))
    })
    .await
    .map_err(|e| e.to_string())?
}

// ---- notifications (Phase 5) ----------------------------------------------

/// Set/clear the instant-issuer URL (empty string = disable). HTTPS-only.
pub fn set_opensea_issuer_url(
    state: &Arc<AppState>,
    url: String,
) -> Result<serde_json::Value, String> {
    // `&mut` guard: the session mutates its settings in place, so the live
    // status reflects the new endpoint immediately.
    let mut s = state.session.lock();
    s.set_opensea_issuer_url(&url).map_err(|e| e.to_string())
}

pub fn notify_status(state: &Arc<AppState>) -> serde_json::Value {
    let s = state.session.lock();
    s.notify_status()
}

/// Write-only webhook input; stored encrypted next to the config.
pub fn set_discord_webhook(
    state: &Arc<AppState>,
    url: Option<String>,
) -> Result<serde_json::Value, String> {
    let s = state.session.lock();
    let enabled = s
        .set_discord_webhook(url)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "discord": { "enabled": enabled } }))
}

/// Telegram per-tx events are opt-in via the alerts map.
pub fn set_telegram_tx_events(
    state: &Arc<AppState>,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    let state = state.clone();
    let mut s = state.session.lock();
    s.settings
        .telegram_alerts
        .insert("tx".to_string(), enabled);
    s.save_settings().map_err(|e| e.to_string())?;
    drop(s);
    Ok(notify_status(&state))
}

/// Send one sanitized test event through every configured sink.
pub async fn test_notifications(
    state: &Arc<AppState>,
) -> Result<serde_json::Value, String> {
    let hub = {
        let s = state.session.lock();
        s.notify_hub()
    };
    let Some(hub) = hub else {
        return Err("no notification sink configured".into());
    };
    let results = hub.send_test().await;
    Ok(serde_json::json!({ "results": results }))
}

pub async fn save_settings(
    state: &Arc<AppState>,
    input: SaveSettingsInput,
) -> Result<String, String> {
    // Disarming a safety control is confirmed through the host. On the desktop
    // that is an OS dialog the renderer can neither forge nor suppress; on the
    // server it is a no-op by operator decision (see `host::Host::confirm`).
    if input.require_live_confirm == Some(false) {
        let currently_on = state.session.lock().settings.require_live_confirm;
        if currently_on {
            state
                .host
                .confirm(
                    "Disable LIVE confirmation?".into(),
                    "Every live transaction will run WITHOUT the typed-LIVE prompt.\n\n\
                     Only do this if you understand the risk.\n\nDisable it?"
                        .into(),
                )
                .await?;
        }
    }
    if input.dry_run == Some(false) {
        let currently_dry = state.session.lock().dry_run;
        if currently_dry {
            state
                .host
                .confirm(
                    "Switch to LIVE mode?".into(),
                    "Dry Run will be turned OFF. Runs will broadcast real \
                     transactions and spend real funds.\n\nSwitch to LIVE?"
                        .into(),
                )
                .await?;
        }
    }

    let state = state.clone();
    // Persisting writes config.json (with fsync), mirrors .env and rewrites the
    // proxies file — three blocking writes that must not run on an async worker.
    tokio::task::spawn_blocking(move || save_settings_inner(&state, input))
        .await
        .map_err(|e| e.to_string())?
}

fn save_settings_inner(state: &AppState, input: SaveSettingsInput) -> Result<String, String> {
    let mut s = state.session.lock();
    let mut settings = s.settings.clone();
    // RPC endpoints may change — drop the per-chain buy clients built from the
    // old list so the next buy reconnects to what was just saved.
    crate::state::clear_rpc_cache(state);

    if input.clear_alchemy.unwrap_or(false) {
        settings.alchemy_api_key.clear();
    } else if let Some(key) = input.alchemy_api_key {
        let t = key.trim();
        // Keep existing when UI sends blank (user didn't re-type secret)
        if !t.is_empty() {
            settings.alchemy_api_key = t.to_string();
        }
    }
    if input.clear_opensea.unwrap_or(false) {
        settings.opensea_api_key.clear();
    } else if let Some(key) = input.opensea_api_key {
        let t = key.trim();
        if !t.is_empty() {
            settings.opensea_api_key = t.to_string();
        }
    }
    if let Some(v) = input.rpc_urls {
        settings.rpc_urls = v;
    }
    if let Some(v) = input.rpc_url_ethereum {
        settings.rpc_url_ethereum = v;
    }
    if let Some(v) = input.rpc_url_base {
        settings.rpc_url_base = v;
    }
    if let Some(v) = input.rpc_url_polygon {
        settings.rpc_url_polygon = v;
    }
    if let Some(v) = input.proxy_url {
        // The UI only ever saw masked credentials, so restore any still-masked
        // line from the stored list before persisting. Without this, saving the
        // Settings page would overwrite real credentials with "••••".
        let merged = minter_core::proxy::merge_masked_proxy_list(&v, &settings.proxy_url);
        settings.set_proxies_text(&merged);
    }
    if let Some(v) = input.gas_limit {
        settings.gas_limit = v;
    }
    if let Some(v) = input.use_gql {
        settings.use_gql = v;
    }
    if let Some(v) = input.priority_fee_gwei {
        settings.priority_fee_gwei = v;
    }
    if let Some(v) = input.base_fee_multiplier {
        settings.base_fee_multiplier = v;
    }
    if let Some(v) = input.gas_multiplier {
        settings.gas_multiplier = v;
    }
    if let Some(v) = input.max_retries {
        settings.max_retries = v;
    }
    if let Some(v) = input.quiet {
        settings.quiet = v;
    }
    if let Some(v) = input.skip_preflight {
        settings.skip_preflight = v;
    }
    if let Some(v) = input.beep {
        settings.beep = v;
    }
    if let Some(v) = input.export_results {
        settings.export_results = v;
    }
    if let Some(v) = input.dry_run {
        settings.dry_run = v;
        s.dry_run = v;
    }
    if let Some(v) = input.require_live_confirm {
        settings.require_live_confirm = v;
    }
    if let Some(v) = input.idle_lock_minutes {
        settings.idle_lock_minutes = v.min(24 * 60);
    }
    if let Some(v) = input.fee_refresh_at_fire {
        let t = v.trim();
        settings.fee_refresh_at_fire = if t.is_empty() {
            "mainnetOnly".into()
        } else {
            minter_core::FeeRefreshMode::parse(t).as_str().to_string()
        };
    }
    if let Some(v) = input.flashbots_relay_url {
        settings.flashbots_relay_url = v.trim().to_string();
    }
    if let Some(v) = input.flashbots_max_blocks {
        if v > 0 {
            settings.flashbots_max_blocks = v.min(20);
        }
    }
    if let Some(v) = input.flashbots_resubmit_ms {
        if v >= 200 {
            settings.flashbots_resubmit_ms = v.min(10_000);
        }
    }
    if let Some(v) = input.calendar_enabled {
        settings.calendar_enabled = v;
    }
    if let Some(v) = input.calendar_chains {
        let chains: Vec<String> = v
            .into_iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .collect();
        settings.calendar_chains = chains;
    }
    if let Some(v) = input.calendar_horizon_hours {
        settings.calendar_horizon_hours = v.clamp(1, 24 * 30);
    }
    if let Some(v) = input.calendar_scan_interval_hours {
        settings.calendar_scan_interval_hours = v.clamp(3, 6);
    }
    if let Some(v) = input.calendar_wallet_mode {
        let t = v.trim();
        settings.calendar_wallet_mode = if t.is_empty() { "all".into() } else { t.to_string() };
    }
    if let Some(v) = input.calendar_pre_mint_scan {
        settings.calendar_pre_mint_scan = v;
    }
    if input.clear_telegram.unwrap_or(false) {
        settings.telegram_bot_token.clear();
    } else if let Some(v) = input.telegram_bot_token {
        let t = v.trim();
        if !t.is_empty() {
            settings.telegram_bot_token = t.to_string();
        }
    }
    if let Some(v) = input.telegram_chat_id {
        settings.telegram_chat_id = v.trim().to_string();
    }
    if let Some(v) = input.telegram_alerts {
        // Keep only known kinds, everything else would be dead config.
        settings.telegram_alerts = v
            .into_iter()
            .filter(|(k, _)| minter_core::telegram::KINDS.contains(&k.as_str()))
            .collect();
    }

    s.apply_settings(settings);
    s.save_settings().map_err(|e| e.to_string())?;
    Ok(format!("Saved → {}", s.config_path().display()))
}

pub fn apply_sniper(state: &Arc<AppState>) {
    state.session.lock().apply_sniper_preset();
}

/// Toggle Dry Run / Live in session + persist to config.json.
pub async fn set_dry_run(state: &Arc<AppState>, dry_run: bool) -> Result<bool, String> {
    // Arming LIVE is a security-relevant transition — routed through the host
    // so the desktop can gate it on an OS dialog.
    if !dry_run {
        let currently_dry = state.session.lock().dry_run;
        if currently_dry {
            state
                .host
                .confirm(
                    "Switch to LIVE mode?".into(),
                    "Dry Run will be turned OFF. Runs will broadcast real \
                     transactions and spend real funds.\n\nSwitch to LIVE?"
                        .into(),
                )
                .await?;
        }
    }
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let mut s = state.session.lock();
        s.dry_run = dry_run;
        s.settings.dry_run = dry_run;
        s.save_settings().map_err(|e| e.to_string())?;
        Ok(s.dry_run)
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn list_proxies(state: &Arc<AppState>) -> Vec<minter_core::ProxyListItem> {
    state.session.lock().list_proxies()
}

pub async fn wallet_balances(
    state: &Arc<AppState>,
    input: Option<WalletBalancesInput>,
) -> Result<Vec<minter_core::WalletBalanceRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let (addrs, chain) = match input {
        Some(i) => (i.wallet_addresses, i.chain),
        None => (None, None),
    };
    session
        .wallet_balances(addrs, chain.as_deref())
        .await
        .map_err(|e| e.to_string())
}

pub async fn probe_networks(
    state: &Arc<AppState>,
    input: Option<ProbeNetworksInput>,
) -> Result<Vec<minter_core::NetworkProbeRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let (chains, via_proxy) = match input {
        Some(i) => (i.chains, i.via_proxy.unwrap_or(false)),
        None => (None, false),
    };
    session
        .probe_networks(chains, via_proxy)
        .await
        .map_err(|e| e.to_string())
}

pub async fn probe_rpc(state: &Arc<AppState>) -> Result<Vec<minter_core::RpcProbeResult>, String> {
    let _slot = net_slot(state).await?;
    let mut session = {
        let s = state.session.lock();
        s.clone()
    };
    let res = session.probe_rpc().await.map_err(|e| e.to_string())?;
    // Write back ONLY what the probe mutates. Restoring the whole pre-probe
    // clone was a lost update: the probe can run for seconds, and anything the
    // user (or the idle auto-lock) did meanwhile was silently reverted — most
    // dangerously `lock_vault`, which would come back **unlocked** with the
    // private keys reinstated while the UI showed it as locked.
    //
    // `env` is likewise NOT restored wholesale. `apply_settings`/`save_settings`
    // write connection values into `env`, so assigning the stale snapshot back
    // silently reverted a settings save that landed during the probe: the UI
    // showed the new RPC (it lives in `settings`) while requests still used the
    // old one. Only the probe's own status fields are published.
    {
        let mut s = state.session.lock();
        s.rpc_status = session.rpc_status;
        s.network_label = session.network_label;
    }
    Ok(res)
}

pub async fn measure_latency(
    state: &Arc<AppState>,
) -> Result<minter_core::LatencyReport, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session.measure_latency().await.map_err(|e| e.to_string())
}
