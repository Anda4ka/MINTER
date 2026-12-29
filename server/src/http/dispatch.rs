//! `POST /api/:cmd` — the whole IPC surface in one match.
//!
//! Argument decoding reproduces Tauri exactly: its `#[command]` macro generates
//! a per-command struct with `rename_all = "camelCase"`, and `Option<T>` fields
//! are absent-tolerant. The same shape here means the unmodified `app.js`
//! payloads deserialize unchanged.

use std::sync::Arc;

use serde_json::Value;

use crate::commands as cmds;
use crate::dto::*;
use crate::state::AppState;

/// Declare a command's arguments the way Tauri's macro does.
macro_rules! args {
    ($v:expr, { $($f:ident : $t:ty),* $(,)? }) => {{
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct A { $($f: $t),* }
        let a: A = serde_json::from_value($v)
            .map_err(|e| format!("bad arguments: {e}"))?;
        ($(a.$f,)*)
    }};
}

/// Serialize a command's return value into the envelope's `data`.
macro_rules! j {
    ($e:expr) => {
        serde_json::to_value($e).map_err(|e| e.to_string())
    };
}

/// Commands the shim fulfils in the browser and must never reach the server.
const PICKER_MSG: &str = "File picking happens in the browser on the server build — \
                          the page should have intercepted this call. Reload the page.";

/// Commands that are pure status / polling and do not represent operator
/// presence. The UI auto-refreshes these; counting them as activity would
/// keep the vault unlocked forever just because a page is left open. All
/// other commands (unlock, save_settings, run_mint, sweep_eth, …) still
/// reset the idle timer.
const READ_ONLY_COMMANDS: &[&str] = &[
    "mint_status", "mint_snapshot", "mint_running", "get_status", "list_wallets",
    "market_chart_data", "market_watch", "market_recent",
    "security_status", "execution_status", "notify_status",
    "get_settings", "wallet_balances", "list_proxies",
    "opensea_keys_status", "opensea_key_health",
    "list_drop_phases", "list_scatter_lists",
    "calendar_scan_status", "calendar_get_feed", "calendar_snapshot",
    "results_dir", "app_version", "explorer_tx_url",
    "live_confirm_required", "should_warn_no_proxy",
    "no_proxy_warn_message", "os_buy_results",
    "flip_eth_usd", "flip_approval_status",
    "custom_decode", "thirdweb_inspect", "copy_mint_status",
    "os_collection_info", "os_collection_sales", "os_collection_traits",
    "os_chart_events", "os_collection_dashboard", "os_collection_activity",
    "os_depth_bids",
];

pub async fn dispatch(st: Arc<AppState>, cmd: &str, v: Value) -> Result<Value, String> {
    // Every command touching the app counts as operator presence, so the idle
    // lock measures "nobody is driving this" rather than "no mint is running".
    // Read-only polling is excluded so a page left open does not keep the
    // vault unlocked indefinitely.
    if !READ_ONLY_COMMANDS.contains(&cmd) {
        st.touch_activity();
    }
    let st = &st;

    match cmd {
        // ---- vault ---------------------------------------------------------
        "accept_burner" => {
            cmds::vault::accept_burner(st);
            Ok(Value::Null)
        }
        "unlock" => {
            let (password,) = args!(v, { password: String });
            j!(cmds::vault::unlock(st, password).await?)
        }
        "lock_vault" => j!(cmds::vault::lock_vault(st)?),
        "note_activity" => {
            cmds::vault::note_activity(st);
            Ok(Value::Null)
        }
        "get_status" => j!(cmds::vault::get_status(st)),
        "list_wallets" => j!(cmds::vault::list_wallets(st)),
        "add_key" => {
            let (private_key,) = args!(v, { private_key: String });
            j!(cmds::vault::add_key(st, private_key).await?)
        }
        "import_file" => {
            let (token, path) = args!(v, { token: Option<String>, path: Option<String> });
            j!(cmds::vault::import_file(st, token, path).await?)
        }
        "import_files" => {
            let (tokens, paths) =
                args!(v, { tokens: Option<Vec<String>>, paths: Option<Vec<String>> });
            j!(cmds::vault::import_files(st, tokens, paths).await?)
        }
        "import_keys_text" => {
            let (text,) = args!(v, { text: String });
            j!(cmds::vault::import_keys_text(st, text).await?)
        }
        "remove_wallet" => {
            let (address,) = args!(v, { address: String });
            cmds::vault::remove_wallet(st, address).await?;
            Ok(Value::Null)
        }
        "security_status" => j!(cmds::vault::security_status(st)),
        "clear_auth_cache" => j!(cmds::vault::clear_auth_cache(st)?),
        "read_text_file" => {
            let (token,) = args!(v, { token: String });
            j!(cmds::vault::read_text_file(st, token).await?)
        }

        // ---- settings / connection ----------------------------------------
        "get_settings" => j!(cmds::settings::get_settings(st)),
        "save_settings" => {
            let (input,) = args!(v, { input: SaveSettingsInput });
            j!(cmds::settings::save_settings(st, input).await?)
        }
        "apply_sniper" => {
            cmds::settings::apply_sniper(st);
            Ok(Value::Null)
        }
        "set_dry_run" => {
            let (dry_run,) = args!(v, { dry_run: bool });
            j!(cmds::settings::set_dry_run(st, dry_run).await?)
        }
        "execution_status" => j!(cmds::settings::execution_status(st)),
        "set_execution_engine" => {
            let (engine,) = args!(v, { engine: String });
            j!(cmds::settings::set_execution_engine(st, engine).await?)
        }
        "notify_status" => j!(cmds::settings::notify_status(st)),
        "set_discord_webhook" => {
            let (url,) = args!(v, { url: Option<String> });
            j!(cmds::settings::set_discord_webhook(st, url)?)
        }
        "set_telegram_tx_events" => {
            let (enabled,) = args!(v, { enabled: bool });
            j!(cmds::settings::set_telegram_tx_events(st, enabled)?)
        }
        "test_notifications" => j!(cmds::settings::test_notifications(st).await?),
        "list_proxies" => j!(cmds::settings::list_proxies(st)),
        "wallet_balances" => {
            let (input,) = args!(v, { input: Option<WalletBalancesInput> });
            j!(cmds::settings::wallet_balances(st, input).await?)
        }
        "probe_networks" => {
            let (input,) = args!(v, { input: Option<ProbeNetworksInput> });
            j!(cmds::settings::probe_networks(st, input).await?)
        }
        "probe_rpc" => j!(cmds::settings::probe_rpc(st).await?),
        "measure_latency" => j!(cmds::settings::measure_latency(st).await?),
        "custom_decode" => {
            let (input,) = args!(v, { input: CustomDecodeInput });
            j!(cmds::raw::custom_decode(st, input).await?)
        }
        "custom_adapt_run" => {
            let (input,) = args!(v, { input: CustomAdaptRunInput });
            j!(cmds::raw::custom_adapt_run(st, input).await?)
        }
        "thirdweb_inspect" => {
            let (input,) = args!(v, { input: ThirdwebInspectInput });
            j!(cmds::raw::thirdweb_inspect(st, input).await?)
        }
        "copy_mint_status" => j!(crate::copy_mint::status(st)?),
        "copy_mint_save" => {
            let (input,) = args!(v, { input: minter_core::copy_mint::Config });
            j!(crate::copy_mint::save(st, input)?)
        }
        "copy_mint_start" => {
            let (confirm,) = args!(v, { confirm: Option<String> });
            j!(crate::copy_mint::start(st, confirm.as_deref().unwrap_or_default())?)
        }
        "copy_mint_stop" => j!(crate::copy_mint::stop(st)),

        // ---- OpenSea keys (Phase 4) ---------------------------------------
        "opensea_keys_status" => j!(cmds::os_keys::opensea_keys_status(st)?),
        "set_opensea_issuer_url" => {
            let (input,) = args!(v, { input: OsIssuerUrlInput });
            j!(cmds::settings::set_opensea_issuer_url(st, input.url)?)
        }
        "opensea_key_import" => {
            let (input,) = args!(v, { input: OsKeyImportInput });
            j!(cmds::os_keys::opensea_key_import(st, input)?)
        }
        "opensea_key_generate" => {
            let (input,) = args!(v, { input: OsKeyGenerateInput });
            j!(cmds::os_keys::opensea_key_generate(st, input).await?)
        }
        "opensea_key_health" => {
            let (input,) = args!(v, { input: OsKeyHealthInput });
            j!(cmds::os_keys::opensea_key_health(st, input).await?)
        }
        "opensea_key_delete" => {
            let (input,) = args!(v, { input: OsKeyDeleteInput });
            j!(cmds::os_keys::opensea_key_delete(st, input)?)
        }

        // ---- wallet tools (Phase 3C) ---------------------------------------
        "wallet_check_tokens" => {
            let (input,) = args!(v, { input: TokenCheckInput });
            j!(cmds::funds::wallet_check_tokens(st, input).await?)
        }
        "self_send" => {
            let (input,) = args!(v, { input: SelfSendInput });
            j!(cmds::funds::self_send(st, input).await?)
        }
        "erc20_distribute" => {
            let (input,) = args!(v, { input: Erc20DistributeInput });
            j!(cmds::funds::erc20_distribute(st, input).await?)
        }
        "erc20_consolidate" => {
            let (input,) = args!(v, { input: Erc20ConsolidateInput });
            j!(cmds::funds::erc20_consolidate(st, input).await?)
        }
        "erc721_distribute" => {
            let (input,) = args!(v, { input: Erc721DistributeInput });
            j!(cmds::funds::erc721_distribute(st, input).await?)
        }
        "erc1155_distribute" => {
            let (input,) = args!(v, { input: Erc1155DistributeInput });
            j!(cmds::funds::erc1155_distribute(st, input).await?)
        }

        // ---- mint ----------------------------------------------------------
        "run_mint" => {
            let (input,) = args!(v, { input: RunMintInput });
            j!(cmds::mint::run_mint(st, input).await?)
        }
        "cancel_mint" => {
            #[derive(serde::Deserialize)]
            struct CancelMintArgs {
                #[serde(rename = "runId", alias = "run_id")]
                run_id: Option<u64>,
            }
            let args: CancelMintArgs = serde_json::from_value(v)
                .map_err(|e| format!("bad arguments: {e}"))?;
            j!(cmds::mint::cancel_mint(st, args.run_id)?)
        }
        "mint_running" => j!(cmds::mint::mint_running(st)),
        "mint_status" => j!(cmds::mint::mint_status(st)),
        "mint_snapshot" => {
            let (run_id,) = args!(v, { run_id: Option<u64> });
            j!(cmds::mint::mint_snapshot(st, run_id))
        }
        "list_drop_phases" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::list_drop_phases(st, slug).await?)
        }
        "list_scatter_lists" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::list_scatter_lists(st, slug).await?)
        }
        "run_scatter_mint" => {
            let (input,) = args!(v, { input: RunMintInput });
            j!(cmds::mint::run_scatter_mint(st, input).await?)
        }
        "scan_os_listings" => {
            let (slug, classify) = args!(v, { slug: String, classify: Option<bool> });
            j!(cmds::mint::scan_os_listings(st, slug, classify).await?)
        }
        "poll_os_listings" => {
            let (slug, classify_new, traits, deep) = args!(v, {
                slug: String,
                classify_new: Option<u32>,
                traits: Option<Vec<minter_core::os_market::OsTraitFilter>>,
                deep: Option<bool>
            });
            j!(cmds::mint::poll_os_listings(st, slug, classify_new, traits, deep).await?)
        }
        "os_collection_info" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::os_collection_info(st, slug).await?)
        }
        "os_collection_sales" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::os_collection_sales(st, slug).await?)
        }
        "os_collection_traits" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::os_collection_traits(st, slug).await?)
        }
        "os_chart_events" => {
            let (slug, after) = args!(v, { slug: String, after: Option<i64> });
            j!(cmds::mint::os_chart_events(st, slug, after).await?)
        }
        "os_collection_dashboard" => {
            let (slug, timeframe) = args!(v, { slug: String, timeframe: Option<String> });
            j!(cmds::mint::os_collection_dashboard(st, slug, timeframe).await?)
        }
        "os_collection_activity" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::os_collection_activity(st, slug).await?)
        }
        "os_depth_bids" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::mint::os_depth_bids(st, slug).await?)
        }
        "os_dashboard_note_listed" => {
            let (slug, listed, supply) =
                args!(v, { slug: String, listed: u64, supply: Option<u64> });
            cmds::mint::os_dashboard_note_listed(st, &slug, listed, supply);
            Ok(Value::Null)
        }
        "buy_os_listing" => {
            let (input,) = args!(v, { input: cmds::mint::BuyOsListingInput });
            j!(cmds::mint::buy_os_listing(st, input).await?)
        }
        "os_buy_results" => j!(cmds::mint::os_buy_results(st)),
        // ---- MARKET: DB-backed analytics payload + sync control ------------
        "market_chart_data" => {
            let (slug, timeframe, after, after_floor) = args!(v, {
                slug: String,
                timeframe: Option<i64>,
                after: Option<i64>,
                after_floor: Option<i64>
            });
            j!(cmds::market::market_chart_data(
                st,
                slug,
                timeframe.unwrap_or(300),
                after,
                after_floor
            )
            .await?)
        }
        "market_watch" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::market::market_watch(st, slug).await?)
        }
        "market_recent" => j!(cmds::market::market_recent(st).await?),
        "flip_inventory" => {
            let (wallet, chain) = args!(v, { wallet: String, chain: Option<String> });
            j!(cmds::flip::flip_inventory(st, wallet, chain).await?)
        }
        "flip_best_offer" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::flip::flip_best_offer(st, slug).await?)
        }
        "flip_eth_usd" => j!(cmds::flip::flip_eth_usd(st).await?),
        "flip_approval_status" => {
            let (input,) = args!(v, { input: cmds::flip::FlipApprovalInput });
            j!(cmds::flip::flip_approval_status(st, input).await?)
        }
        "flip_approve" => {
            let (input,) = args!(v, { input: cmds::flip::FlipApprovalInput });
            j!(cmds::flip::flip_approve(st, input).await?)
        }
        "flip_sell" => {
            let (input,) = args!(v, { input: cmds::flip::FlipSellInput });
            j!(cmds::flip::flip_sell(st, input).await?)
        }
        "parse_at_time" => {
            let (raw,) = args!(v, { raw: String });
            j!(cmds::mint::parse_at_time(raw)?)
        }

        // ---- raw contract paths --------------------------------------------
        "raw_mint" => {
            let (input,) = args!(v, { input: RawMintInput });
            j!(cmds::raw::raw_mint(st, input).await?)
        }
        "raw_sniper" => {
            let (input,) = args!(v, { input: minter_core::RawSniperInput });
            j!(cmds::raw::raw_sniper(st, input).await?)
        }
        "probe_raw" => {
            let (input,) = args!(v, { input: RawProbeInput });
            j!(cmds::raw::probe_raw(st, input).await?)
        }
        "detect_raw_mint" => {
            let (chain, contract, url, quantity) =
                args!(v, { chain: String, contract: String, url: String, quantity: u64 });
            j!(cmds::raw::detect_raw_mint(st, chain, contract, url, quantity).await?)
        }
        "discover_raw_functions" => {
            let (contract, chain) = args!(v, { contract: String, chain: String });
            j!(cmds::raw::discover_raw_functions(st, contract, chain).await?)
        }

        // ---- fund movement --------------------------------------------------
        "sweep_eth" => {
            let (input,) = args!(v, { input: SweepEthInput });
            j!(cmds::funds::sweep_eth(st, input).await?)
        }
        "sweep_nfts" => {
            let (input,) = args!(v, { input: SweepNftsInput });
            j!(cmds::funds::sweep_nfts(st, input).await?)
        }
        "forward_minted" => {
            let (input,) = args!(v, { input: ForwardMintedInput });
            j!(cmds::funds::forward_minted(st, input).await?)
        }
        "disperse" => {
            let (input,) = args!(v, { input: DisperseInput });
            j!(cmds::funds::disperse(st, input).await?)
        }
        "disperse_contract_status" => {
            let (chain,) = args!(v, { chain: String });
            j!(cmds::funds::disperse_contract_status(st, chain).await?)
        }
        "deploy_disperse_contract" => {
            let (input,) = args!(v, { input: DeployDisperseInput });
            j!(cmds::funds::deploy_disperse_contract(st, input).await?)
        }
        "estimate_disperse_one_tx_fee" => {
            let (input,) = args!(v, { input: DisperseOneTxFeeInput });
            j!(cmds::funds::estimate_disperse_one_tx_fee(st, input).await?)
        }
        "estimate_disperse_fee" => {
            let (input,) = args!(v, { input: DisperseFeeInput });
            j!(cmds::funds::estimate_disperse_fee(st, input).await?)
        }

        // ---- batch wallet runs ----------------------------------------------
        "test_auth" => {
            let (all_wallets,) = args!(v, { all_wallets: bool });
            j!(cmds::batch::test_auth(st, all_wallets).await?)
        }
        "warm_auth" => {
            let (input,) = args!(v, { input: Option<WarmAuthInput> });
            j!(cmds::batch::warm_auth(st, input).await?)
        }
        "check_eligibility" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::batch::check_eligibility(st, slug).await?)
        }
        "check_eligibility_wallets" => {
            let (input,) = args!(v, { input: CheckEligibilityWalletsInput });
            j!(cmds::batch::check_eligibility_wallets(st, input).await?)
        }
        "cancel_batch" => j!(cmds::batch::cancel_batch(st)?),

        // ---- mint calendar ---------------------------------------------------
        "calendar_refresh_feed" => j!(cmds::calendar::refresh_feed(st, true).await?),
        "calendar_get_feed" => j!(cmds::calendar::get_feed(st)?),
        "calendar_scan" => {
            let (input,) = args!(v, { input: Option<cmds::calendar::CalendarScanInput> });
            j!(cmds::calendar::scan(st, input).await?)
        }
        "calendar_scan_status" => j!(cmds::calendar::scan_status(st)),
        "calendar_snapshot" => j!(cmds::calendar::snapshot(st)?),
        "telegram_test" => j!(cmds::calendar::telegram_test(st).await?),

        // ---- client state documents ------------------------------------------
        "load_wallet_meta" => j!(cmds::ui_state::load_wallet_meta(st)?),
        "save_wallet_meta" => {
            let (file,) = args!(v, { file: WalletMetaFile });
            cmds::ui_state::save_wallet_meta(st, file)?;
            Ok(Value::Null)
        }
        "load_tasks" => j!(cmds::ui_state::load_tasks(st)?),
        "load_scatter_tasks" => j!(cmds::ui_state::load_scatter_tasks(st)?),
        "save_scatter_tasks" => {
            let (file,) = args!(v, { file: TasksFile });
            cmds::ui_state::save_scatter_tasks(st, file)?;
            j!(())
        }
        "save_tasks" => {
            let (file,) = args!(v, { file: TasksFile });
            cmds::ui_state::save_tasks(st, file)?;
            Ok(Value::Null)
        }
        "load_runs_history" => j!(cmds::ui_state::load_runs_history(st)?),
        "save_runs_history" => {
            let (file,) = args!(v, { file: RunsHistoryFile });
            cmds::ui_state::save_runs_history(st, file)?;
            Ok(Value::Null)
        }
        "results_dir" => j!(cmds::ui_state::results_dir()?),
        "open_results_folder" => j!(cmds::ui_state::open_results_folder(st)?),
        "open_logs_folder" => j!(cmds::ui_state::open_logs_folder(st)?),
        "load_wl_for_slug" => {
            let (slug,) = args!(v, { slug: String });
            j!(cmds::ui_state::load_wl_for_slug(slug)?)
        }

        // ---- pure helpers ----------------------------------------------------
        "app_version" => j!(cmds::misc::app_version()),
        "explorer_tx_url" => {
            let (chain, tx_hash) = args!(v, { chain: String, tx_hash: String });
            j!(cmds::misc::explorer_tx_url(chain, tx_hash))
        }
        "live_confirm_required" => {
            let (dry_run,) = args!(v, { dry_run: bool });
            j!(cmds::misc::live_confirm_required(st, dry_run))
        }
        "should_warn_no_proxy" => {
            let (wallet_count, proxy_count) = args!(v, { wallet_count: u32, proxy_count: u32 });
            j!(cmds::misc::should_warn_no_proxy(wallet_count, proxy_count))
        }
        "no_proxy_warn_message" => {
            let (wallet_count,) = args!(v, { wallet_count: u32 });
            j!(cmds::misc::no_proxy_warn_message(wallet_count))
        }

        // ---- browser-side on this build --------------------------------------
        "pick_file" | "pick_files" => Err(PICKER_MSG.into()),

        other => Err(format!("unknown command: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name registered in the desktop's `generate_handler!` must be
    /// reachable here, or the UI silently loses a feature.
    const DESKTOP_COMMANDS: &[&str] = &[
        "accept_burner",
        "unlock",
        "lock_vault",
        "note_activity",
        "live_confirm_required",
        "should_warn_no_proxy",
        "no_proxy_warn_message",
        "get_status",
        "list_wallets",
        "add_key",
        "import_file",
        "import_files",
        "import_keys_text",
        "list_proxies",
        "wallet_balances",
        "probe_networks",
        "load_wallet_meta",
        "save_wallet_meta",
        "pick_files",
        "probe_rpc",
        "get_settings",
        "save_settings",
        "apply_sniper",
        "security_status",
        "sweep_eth",
        "sweep_nfts",
        "forward_minted",
        "run_mint",
        "run_scatter_mint",
        "scan_os_listings",
        "buy_os_listing",
        "list_drop_phases",
        "list_scatter_lists",
        "load_tasks",
        "save_tasks",
        "load_scatter_tasks",
        "save_scatter_tasks",
        "load_runs_history",
        "save_runs_history",
        "app_version",
        "results_dir",
        "open_results_folder",
        "open_logs_folder",
        "explorer_tx_url",
        "parse_at_time",
        "test_auth",
        "warm_auth",
        "check_eligibility",
        "check_eligibility_wallets",
        "cancel_batch",
        "measure_latency",
        "discover_raw_functions",
        "detect_raw_mint",
        "raw_mint",
        "raw_sniper",
        "probe_raw",
        "disperse",
        "estimate_disperse_fee",
        "clear_auth_cache",
        "remove_wallet",
        "set_dry_run",
        "pick_file",
        "read_text_file",
        "cancel_mint",
        "mint_running",
        "load_wl_for_slug",
    ];

    #[tokio::test]
    async fn mint_stop_only_targets_the_expected_run() {
        use crate::state::MintBusyGuard;
        use serde_json::json;
        use std::sync::atomic::Ordering;

        let st = Arc::new(AppState::new(Arc::new(crate::host::NullHost), std::env::temp_dir()));
        let stop = |args| dispatch(st.clone(), "cancel_mint", args);
        assert_eq!(stop(json!({})).await.unwrap(), "No mint running");
        let previous = MintBusyGuard::try_acquire_cancellable(&st.run_state, &st.run_id).unwrap();
        let previous_id = previous.run_id();
        let previous_cancel = st.arm_mint_cancel(previous_id);
        drop(previous);

        let active = MintBusyGuard::try_acquire_cancellable(&st.run_state, &st.run_id).unwrap();
        let active_id = active.run_id();
        let active_cancel = st.arm_mint_cancel(active_id);
        assert!(stop(json!({"runId": previous_id})).await.unwrap_err().contains("was not stopped"));
        assert!(!active_cancel.load(Ordering::SeqCst));
        assert!(!previous_cancel.load(Ordering::SeqCst));

        assert_eq!(stop(json!({"run_id": active_id})).await.unwrap(), "Stopping… cancel requested");
        assert!(active_cancel.load(Ordering::SeqCst));
        assert_eq!(stop(json!({})).await.unwrap(), "Stopping… cancel requested");
    }

    #[tokio::test]
    async fn mint_snapshot_routes_latest_and_explicit_runs() {
        use crate::state::{MintBusyGuard, MintSnapshotGuard, RunLabel};
        use serde_json::{Value, json};

        let st = Arc::new(AppState::new(Arc::new(crate::host::NullHost), std::env::temp_dir()));
        let get = |args| dispatch(st.clone(), "mint_snapshot", args);
        assert_eq!(get(json!({})).await.unwrap(), Value::Null);
        let first = {
            let busy = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
            let run = MintSnapshotGuard::start(&st, &busy, RunLabel::default(), None);
            assert_eq!(get(json!({})).await.unwrap()["running"], true);
            run.finish(&Ok(json!({"confirmed": 2})));
            busy.run_id()
        };
        let busy = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
        let run = MintSnapshotGuard::start(&st, &busy, RunLabel::default(), None);
        run.finish::<Value>(&Err("No wallets unlocked".into()));
        assert_eq!(get(json!({})).await.unwrap()["error"], "No wallets unlocked");
        let old = get(json!({"runId": first})).await.unwrap();
        assert_eq!(old["running"], false);
        assert_eq!(old["summary"]["confirmed"], 2);
        assert_eq!(get(json!({"runId": 999})).await.unwrap(), Value::Null);
    }

    #[tokio::test]
    async fn mint_status_reports_an_idle_engine_with_no_label() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        let v = dispatch(st, "mint_status", serde_json::json!({}))
            .await
            .expect("routed");
        assert_eq!(v["running"], serde_json::json!(false));
        assert_eq!(v["cancellable"], serde_json::json!(false));
        // No run, no identity to hand out — a page must not adopt a stale label.
        assert_eq!(v["taskId"], serde_json::Value::Null);
        assert_eq!(v["runId"], serde_json::json!(0));
    }

    #[tokio::test]
    async fn mint_status_publishes_the_running_label_and_never_a_stale_one() {
        use crate::state::{run_state, RunLabel};
        use std::sync::atomic::Ordering;

        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        *st.run_label.lock() = Some(RunLabel {
            task_id: Some("t7_abc".into()),
            task_name: Some("xcopunks".into()),
            slug: Some("xcopunks".into()),
            dry_run: false,
            started_at: 1_700_000_000,
            kind: crate::state::run_kind::MINT.into(),
        });
        st.run_state
            .store(run_state::RUNNING_CANCELLABLE, Ordering::SeqCst);
        st.run_id.store(42, Ordering::SeqCst);

        let v = dispatch(st.clone(), "mint_status", serde_json::json!({}))
            .await
            .expect("routed");
        assert_eq!(v["running"], serde_json::json!(true));
        assert_eq!(v["cancellable"], serde_json::json!(true));
        assert_eq!(v["taskId"], serde_json::json!("t7_abc"));
        assert_eq!(v["runId"], serde_json::json!(42));

        // The run ends but the label is left behind (it is not cleared on a
        // panic path). A reloaded page must not adopt a run that is over.
        st.run_state.store(run_state::IDLE, Ordering::SeqCst);
        let v = dispatch(st, "mint_status", serde_json::json!({}))
            .await
            .expect("routed");
        assert_eq!(v["running"], serde_json::json!(false));
        assert_eq!(v["taskId"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn every_desktop_command_is_routed() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        assert_eq!(DESKTOP_COMMANDS.len(), 66, "the desktop registers 66 names");

        for name in DESKTOP_COMMANDS {
            // Deliberately empty arguments: most commands will fail on missing
            // fields or a locked vault, which is fine. The one answer that
            // means a routing hole is "unknown command".
            let err = dispatch(st.clone(), name, serde_json::json!({}))
                .await
                .err()
                .unwrap_or_default();
            assert!(
                !err.starts_with("unknown command"),
                "{name} is not routed: {err}"
            );
        }
    }

    #[tokio::test]
    async fn calendar_commands_are_routed() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        // Phase 1 of the calendar spec: feed + manual scan + snapshot. Empty
        // args may fail on decode or a missing feed, but never "unknown".
        for name in [
            "calendar_refresh_feed",
            "calendar_get_feed",
            "calendar_scan",
            "calendar_snapshot",
        ] {
            let err = dispatch(st.clone(), name, serde_json::json!({}))
                .await
                .err()
                .unwrap_or_default();
            assert!(
                !err.starts_with("unknown command"),
                "{name} is not routed: {err}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_command_is_reported_as_such() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        let err = dispatch(st, "definitely_not_a_command", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.starts_with("unknown command"), "{err}");
    }

    #[tokio::test]
    async fn camel_case_arguments_decode_like_tauri() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        // `app.js` sends camelCase; the Rust parameters are snake_case.
        let out = dispatch(
            st.clone(),
            "should_warn_no_proxy",
            serde_json::json!({ "walletCount": 20, "proxyCount": 0 }),
        )
        .await
        .unwrap();
        assert_eq!(out, serde_json::json!(true));

        // snake_case must NOT be accepted, or a caller could drift from the UI.
        let err = dispatch(
            st,
            "should_warn_no_proxy",
            serde_json::json!({ "wallet_count": 20, "proxy_count": 0 }),
        )
        .await
        .unwrap_err();
        assert!(err.starts_with("bad arguments"), "{err}");
    }

    #[tokio::test]
    async fn optional_arguments_may_be_omitted_entirely() {
        let st = Arc::new(AppState::new(
            Arc::new(crate::host::NullHost),
            std::env::temp_dir(),
        ));
        // `invoke("import_file", token ? {token} : {path})` — one key, never both.
        let err = dispatch(
            st,
            "import_file",
            serde_json::json!({ "token": "nope-not-a-real-token" }),
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("Unknown file token"),
            "the missing `path` key must not be a decode error: {err}"
        );
    }
}
