//! Mint Calendar commands: drops feed refresh/read, manual WL scan, snapshot.
//!
//! Phase 1 of `deploy/CALENDAR.ru.md`: feed + UI board + manual scan. The
//! scheduled daemon (feed 10min, scan every 3–6h, Telegram) is phase 2.

use std::path::PathBuf;
use std::sync::Arc;

use minter_core::calendar::{
    CalendarFeed, CalendarSnapshot, CalendarSnapshotEntry, drop_needs_scan,
    snapshot_entry_from_report,
};
use serde::Deserialize;

use crate::state::{AppState, net_slot};

/// Batch-event kind the streaming WL check emits; the calendar page listens
/// for the same rows the WL Check page does.
const SCAN_KIND: &str = "wlCheck";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarScanInput {
    /// Single-slug recheck; absent = every gated drop in the horizon.
    pub slug: Option<String>,
    /// If empty/absent → all unlocked wallets (`calendar_wallet_mode` "all").
    pub wallet_addresses: Option<Vec<String>>,
    pub concurrency: Option<usize>,
    /// Rescan slugs that already have a fresh snapshot entry (single-slug
    /// rechecks are always fresh).
    pub force: Option<bool>,
}

/// Where `calendar_feed.json` lives: next to `config.json` (the session's
/// data directory), falling back to the working directory.
pub fn feed_path(state: &AppState) -> PathBuf {
    let session = state.session.lock();
    data_dir(&session).join("calendar_feed.json")
}

/// `results/calendar/snapshot.json` under the same data directory, matching
/// where `minter_core::export` writes run artifacts.
pub fn snapshot_path(state: &AppState) -> PathBuf {
    let session = state.session.lock();
    data_dir(&session).join("results").join("calendar").join("snapshot.json")
}

fn data_dir(session: &minter_core::api::Session) -> PathBuf {
    let parent = session.config_path().parent();
    match parent {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Fetch the board and cache it to disk. Needs only the OpenSea API key —
/// the vault may be locked. The curated lists are fetched for **all** chains
/// (the board's chain select filters them); `with_discovery` additionally
    /// runs the expensive channels — newest-collection probes and on-chain
    /// SeaDrop getLogs — on the operator's `calendar_chains` (the daemon calls
    /// it on every feed refresh, which is already rate-limit friendly).
pub async fn refresh_feed(state: &Arc<AppState>, with_discovery: bool) -> Result<CalendarFeed, String> {
    let _slot = net_slot(state).await?;
    let chains = state.session.lock().settings.calendar_chains.clone();
    let chain_rpcs: Vec<(String, String)> = if with_discovery {
        // Operator-configured RPC first, public fallback second: the public
        // endpoints are the ones most likely to 429 or lag, and the operator
        // already pays for a working one.
        let configured: Vec<(String, Vec<String>)> = {
            let s = state.session.lock();
            chains
                .iter()
                .map(|c| {
                    let c = c.trim().to_ascii_lowercase();
                    let urls = minter_core::api::collect_rpc_urls_for_chain(&s.env, Some(&c), &[]);
                    (c, urls)
                })
                .collect()
        };
        configured
            .into_iter()
            .filter_map(|(c, urls)| {
                urls.into_iter().next().or_else(|| {
                    minter_core::api::public_rpc_fallback(&c)
                        .first()
                        .map(|u| u.to_string())
                })
                .map(|u| (c, u))
            })
            .collect()
    } else {
        Vec::new()
    };
    let prev_index = CalendarFeed::load(&feed_path(state))
        .map(|f| f.chain_index)
        .unwrap_or_default();
    // Without discovery the cursors must survive verbatim (the core loop is
    // skipped when chain_rpcs is empty and returns the map unchanged).
    let discover_chains = if with_discovery { chains.clone() } else { Vec::new() };
    let rest = state.session.lock().os_rest().map_err(|e| e.to_string())?;
    let feed = minter_core::calendar::fetch_drop_feed(&rest, &[], &discover_chains, &chain_rpcs, prev_index)
        .await
        .map_err(|e| e.to_string())?;
    let path = feed_path(state);
    let feed2 = feed.clone();
    tokio::task::spawn_blocking(move || feed2.save(&path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(feed)
}

/// Cached feed from disk (no network). `None` until the first refresh.
pub fn get_feed(state: &Arc<AppState>) -> Result<Option<CalendarFeed>, String> {
    Ok(CalendarFeed::load(&feed_path(state)))
}

/// Cached snapshot from disk. `None` until the first scan.
pub fn snapshot(state: &Arc<AppState>) -> Result<Option<CalendarSnapshot>, String> {
    Ok(CalendarSnapshot::load(&snapshot_path(state)))
}

/// Manual WL scan. Without a `slug`, scans every drop from the cached feed
/// whose gated stages sit inside the horizon (or are live). Cancel via
/// `cancel_batch`, same as the WL Check page.
///
/// The pass runs as a **detached task**: a phone switching networks used to
/// kill the scan together with the HTTP request that started it, losing the
/// rest of the pass. `calendar_scan` only validates and launches; the UI
/// follows progress via `calendar_scan_status`.
pub async fn scan(
    state: &Arc<AppState>,
    input: Option<CalendarScanInput>,
) -> Result<serde_json::Value, String> {
    if state.calendar_scan.lock().running {
        return Err(String::from("A calendar scan is already running — Stop it first"));
    }

    let input = input.unwrap_or(CalendarScanInput {
        slug: None,
        wallet_addresses: None,
        concurrency: None,
        force: None,
    });

    let (chains, horizon, interval_hours) = {
        let s = state.session.lock();
        (
            s.settings.calendar_chains.clone(),
            s.settings.calendar_horizon_hours,
            s.settings.calendar_scan_interval_hours,
        )
    };

    {
        let s = state.session.lock();
        if s.signers.is_empty() {
            return Err(String::from("Vault is locked — unlock it to scan WL"));
        }
    }

    let feed = CalendarFeed::load(&feed_path(state))
        .ok_or_else(|| String::from("No cached feed — press Refresh feed first"))?;
    let now = now_i64();
    let prev_snap = CalendarSnapshot::load(&snapshot_path(state)).unwrap_or_default();
    let interval_secs = (interval_hours.max(1) as i64) * 3600;
    let force = input.force.unwrap_or(false);
    // A snapshot entry younger than the scan interval is still good — a full
    // pass skips it instead of re-paying wallets × SIWE for the same answer.
    // Single-slug rechecks always run.
    let is_fresh = |slug: &str| -> bool {
        !force
            && prev_snap
                .get(slug)
                .map(|e| e.error.is_none() && !e.cancelled && now - e.scanned_at < interval_secs)
                .unwrap_or(false)
    };

    // Which drops to scan: the one slug asked for, or every gated drop in
    // the horizon, soonest stage first.
    let mut targets: Vec<minter_core::calendar::CalendarDrop> = match input.slug.as_deref() {
        Some(s) if !s.trim().is_empty() => {
            let s = s.trim();
            feed.drops
                .iter()
                .filter(|d| d.slug == s)
                .cloned()
                .collect::<Vec<_>>()
        }
        _ => {
            let mut v: Vec<_> = feed
                .drops
                .iter()
                .filter(|d| {
                    chain_allowed(&chains, &d.chain)
                        && drop_needs_scan(d, now, horizon as u64)
                        && !is_fresh(&d.slug)
                })
                .cloned()
                .collect();
            v.sort_by_key(|d| {
                d.stages
                    .iter()
                    .filter_map(|s| s.start_time)
                    .filter(|t| *t > now)
                    .min()
                    .unwrap_or(i64::MAX)
            });
            v
        }
    };
    if targets.is_empty() {
        return Err(String::from(
            "Nothing to scan: no gated drops in the horizon, or all already checked recently \
             (press Recheck on a card for a forced re-scan)",
        ));
    }
    // A full pass over every gated drop is expensive for OpenSea; cap it and
    // say so. Per-slug rechecks are not capped.
    const MAX_SCAN_SLUGS: usize = 20;
    if targets.len() > MAX_SCAN_SLUGS {
        targets.truncate(MAX_SCAN_SLUGS);
    }

    let wallets = input.wallet_addresses.and_then(|v| {
        let v: Vec<String> = v.into_iter().filter(|s| !s.trim().is_empty()).collect();
        if v.is_empty() { None } else { Some(v) }
    });

    {
        // Atomic claim in ONE critical section: check-then-set as two locks
        // let two concurrent requests both spawn, and the loser's finish()
        // would then clobber the winner's `running`.
        let mut st = state.calendar_scan.lock();
        if st.running {
            return Err(String::from("A calendar scan is already running — Stop it first"));
        }
        st.running = true;
        st.label = format!("{} (1/{})", targets[0].slug, targets.len());
        st.wallets_done = 0;
        st.wallets_total = 0;
        st.last_error = None;
    }

    // Advisory pre-check so the common "WL check in flight" case errors
    // before spawning; the authoritative acquire stays inside scan_pass.
    // Never touch `running` here: resetting it could clobber another scan's
    // authoritative claim under the calendar_scan lock.
    if state.batch_limit.available_permits() == 0 {
        return Err(String::from("A wallet check is already running — Stop it first"));
    }

    let st2 = state.clone();
    tokio::spawn(async move {
        scan_pass(st2, targets, wallets, input.concurrency, prev_snap, interval_hours).await;
    });

    Ok(serde_json::json!({ "started": true }))
}

/// Persist the snapshot off-thread, joining both error layers (spawn + disk).
///
/// Save failures are surfaced, never swallowed: a snapshot that silently
/// fails to land looks identical to one that was never scanned.
async fn save_snapshot(snap: CalendarSnapshot, path: std::path::PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || snap.save(&path))
        .await
        .map_err(|e| format!("calendar snapshot save task failed: {e}"))?
        .map_err(|e| format!("calendar snapshot save failed: {e}"))
}

/// The detached pass. Owns the batch slot for its whole life (the shared
/// `batch_cancel` token must belong to exactly one run) and always clears
/// `running`, even on error paths.
///
/// No `Session` clone is held across slugs: each iteration clones under the
/// mutex and drops the clone at its end, so a lock between slugs really
/// clears the keys from RAM (the pass then stops with a partial-results
/// error instead of continuing with live keys).
async fn scan_pass(
    state: Arc<AppState>,
    targets: Vec<minter_core::calendar::CalendarDrop>,
    wallets: Option<Vec<String>>,
    concurrency: Option<usize>,
    mut snap: CalendarSnapshot,
    interval_hours: u32,
) {
    let finish = |err: Option<String>| {
        let mut st = state.calendar_scan.lock();
        st.running = false;
        st.last_error = err;
        st.last_finished_at = crate::state::now_unix();
    };

    let _batch = match state.batch_limit.try_acquire() {
        Ok(b) => b,
        Err(_) => {
            finish(Some(String::from(
                "A wallet check was already running — nothing started",
            )));
            return;
        }
    };
    let _slot = match state.net_limit.try_acquire() {
        Ok(s) => s,
        Err(_) => {
            finish(Some(String::from(
                "Too many network checks running — nothing started",
            )));
            return;
        }
    };

    // Alerts go to the member's own bot, if configured.
    let (tg_token, tg_chat, tg_alerts) = {
        let s = state.session.lock();
        (
            s.settings.telegram_bot_token.clone(),
            s.settings.telegram_chat_id.clone(),
            s.settings.telegram_alerts.clone(),
        )
    };
    let tg_enabled = |kind: &str| {
        !tg_token.trim().is_empty()
            && !tg_chat.trim().is_empty()
            && minter_core::telegram::kind_enabled(&tg_alerts, kind)
    };
    let alert = |text: String| {
        let token = tg_token.clone();
        let chat = tg_chat.clone();
        tokio::spawn(async move {
            // Alert failures must never fail the scan; the board is the
            // source of truth, Telegram is a convenience.
            let _ = minter_core::telegram::send_message(&token, &chat, &text).await;
        });
    };
    let document = |filename: String, body: String, caption: String| {
        let token = tg_token.clone();
        let chat = tg_chat.clone();
        tokio::spawn(async move {
            let _ = minter_core::telegram::send_document(
                &token,
                &chat,
                &filename,
                body.as_bytes(),
                &caption,
            )
            .await;
        });
    };

    let reporter: Arc<dyn minter_core::batch::BatchReporter> =
        Arc::new(crate::reporters::HostBatchReporter {
            host: state.host.clone(),
        });
    // Safe to reset: the batch slot above guarantees no other run is in flight.
    state.batch_cancel.reset();
    let cancel = state.batch_cancel.clone();

    let snapshot_file = snapshot_path(&state);
    let total = targets.len();
    let mut locked_mid_scan = false;
    let mut last_save_error: Option<String> = None;

    for (i, drop) in targets.into_iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        // Fresh clone per slug, dropped at the end of the iteration: a lock
        // between slugs clears the keys instead of leaving them with us.
        let session = {
            let s = state.session.lock();
            if s.signers.is_empty() {
                locked_mid_scan = true;
                break;
            }
            s.clone()
        };
        {
            let mut st = state.calendar_scan.lock();
            st.label = format!("{} ({}/{})", drop.slug, i + 1, total);
            st.wallets_done = 0;
            st.wallets_total = 0;
        }
        // Wallet-level progress rides the same reporter the WL page uses,
        // mirrored into the pollable scan state.
        let reporter2 = ProgressReporter {
            host: state.host.clone(),
            scan: state.calendar_scan.clone(),
        };
        minter_core::batch::report(
            Some(&reporter),
            minter_core::batch::BatchEvent::message(
                SCAN_KIND,
                i,
                total,
                format!("calendar scan {}/{}: {}", i + 1, total, drop.slug),
            ),
        );
        let outcome = session
            .check_eligibility_wallets_streaming(
                &drop.slug,
                wallets.clone(),
                concurrency,
                Some(Arc::new(reporter2)),
                Some(cancel.clone()),
            )
            .await;
        // Eligible addresses ride along to the alert path: the hit message
        // carries them as a .txt attachment (one address per line).
        let mut eligible_addrs: Vec<String> = Vec::new();
        let entry = match outcome {
            Ok(report) => {
                eligible_addrs = report
                    .wallets
                    .iter()
                    .filter(|w| w.ok && !w.eligible_labels.is_empty())
                    .map(|w| w.address.clone())
                    .collect();
                snapshot_entry_from_report(
                    &drop.name,
                    &drop.chain,
                    &report,
                    now_i64(),
                    cancel.is_cancelled(),
                )
            }
            Err(e) => {
                // A single slug failing must not kill the pass; record it so
                // the board shows why there is no verdict for this drop.
                CalendarSnapshotEntry {
                    slug: drop.slug.clone(),
                    name: drop.name.clone(),
                    chain: drop.chain.clone(),
                    scanned_at: now_i64(),
                    wallets: 0,
                    eligible_wallets: 0,
                    error_wallets: 0,
                    stages: vec![],
                    error: Some(e.to_string()),
                    cancelled: cancel.is_cancelled(),
                    sampled: false,
                    wallet_verdicts: Default::default(),
                }
            }
        };
        // Alerts: a hit is the whole point; an error deserves a nudge too.
        if entry.error.is_none() {
            let hits: Vec<_> = entry
                .stages
                .iter()
                .filter(|s| s.hit)
                .map(|s| {
                    format!(
                        "{} ✓{}/{}",
                        s.label.clone().unwrap_or_else(|| s.stage_type.clone()),
                        s.eligible,
                        entry.wallets
                    )
                })
                .collect();
            if !hits.is_empty() && tg_enabled("wl_hit") {
                alert(format!(
                    "🎯 WL hit — {} ({})\n{} · {}/{} wallets\n{}",
                    entry.name,
                    entry.slug,
                    hits.join("\n"),
                    entry.eligible_wallets,
                    entry.wallets,
                    drop.opensea_url.as_deref().unwrap_or(""),
                ));
                // The eligible list as a file: 200 addresses do not belong
                // in a chat message, but they belong with it.
                if !eligible_addrs.is_empty() {
                    let filename = format!("{}_eligible.txt", entry.slug);
                    let body = eligible_addrs.join("\n") + "\n";
                    let caption = format!(
                        "{} — {} eligible wallet(s)",
                        entry.name,
                        entry.eligible_wallets
                    );
                    document(filename, body, caption);
                }
            }
        } else if tg_enabled("scan_error") {
            alert(format!(
                "⚠️ Calendar scan error — {} ({}): {}",
                entry.name,
                entry.slug,
                entry.error.clone().unwrap_or_default()
            ));
        }
        snap.upsert(entry);
        // Persist after every slug so a cancelled or crashed pass keeps what
        // it already learned. A failed save must not kill the pass (later
        // slugs still scan), but it is logged and reported at the end.
        let snap2 = snap.clone();
        let path2 = snapshot_file.clone();
        if let Err(e) = save_snapshot(snap2, path2).await {
            eprintln!("calendar scan: {e}");
            last_save_error = Some(e);
        }
    }

    snap.last_scan_at = now_i64();
    snap.interval_hours = interval_hours;
    let path = snapshot_file;
    if let Err(e) = save_snapshot(snap, path).await {
        eprintln!("calendar scan: {e}");
        last_save_error = Some(e);
    }
    finish(match last_save_error {
        Some(e) => Some(e),
        None if locked_mid_scan => Some(String::from(
            "Vault was locked mid-scan — partial results kept on the board",
        )),
        None => None,
    });
}

/// Reporter that forwards rows to the host (so any listening page sees them)
/// and mirrors done/total into the pollable calendar scan state.
struct ProgressReporter {
    host: Arc<dyn crate::host::Host>,
    scan: Arc<parking_lot::Mutex<crate::state::CalendarScanState>>,
}

impl minter_core::batch::BatchReporter for ProgressReporter {
    fn report(&self, event: minter_core::batch::BatchEvent) {
        if event.row.is_some() && event.total > 0 {
            let mut st = self.scan.lock();
            st.wallets_done = event.done;
            st.wallets_total = event.total;
        }
        crate::reporters::HostBatchReporter {
            host: self.host.clone(),
        }
        .report(event);
    }
}

/// Pollable progress of the detached scan.
pub fn scan_status(state: &Arc<AppState>) -> crate::state::CalendarScanState {
    state.calendar_scan.lock().clone()
}

/// Send a test message through the member's bot.
pub async fn telegram_test(state: &Arc<AppState>) -> Result<String, String> {
    let (token, chat) = {
        let s = state.session.lock();
        (s.settings.telegram_bot_token.clone(), s.settings.telegram_chat_id.clone())
    };
    minter_core::telegram::send_message(
        &token,
        &chat,
        "Minter test — calendar alerts are configured ✔",
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok("Test message sent".into())
}

fn chain_allowed(chains: &[String], chain: &str) -> bool {
    chains.is_empty() || chains.iter().any(|c| c.eq_ignore_ascii_case(chain))
}

fn now_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
