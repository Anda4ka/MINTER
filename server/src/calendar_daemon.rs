//! Phase-2 calendar daemon: feed refresh, scheduled WL scans, reminders.
//!
//! One task, one 15s tick, three jobs (spec `deploy/CALENDAR.ru.md`):
//!
//! - **feed** every ~10min — REST only, works with a locked vault;
//! - **WL scan** every `calendar_scan_interval_hours` (3–6h) — only when the
//!   vault is unlocked and `calendar_enabled`; one `vault_locked` alert per
//!   lock episode; optional pre-mint re-scan at T−6h;
//! - **reminders** — pure timestamps from the cached feed, never a new
//!   eligibility request: `mint_soon` at T−30min, `stage_open` at open.
//!
//! All alerts go through the member's own Telegram bot and are deduped by
//! `kind:slug:stage:start` so a reminder fires once, not once per tick.


use std::sync::Arc;

use crate::commands::calendar as cal;
use crate::state::{AppState, now_unix};

/// Tick granularity; reminders are ~1min-accurate, this is well under that.
const TICK_SECS: u64 = 15;
/// Feed refresh cadence (cheap: REST + getLogs delta only).
const FEED_EVERY_SECS: u64 = 10 * 60;
/// mint_soon fires this far before a stage opens.
const SOON_WINDOW_SECS: i64 = 30 * 60;
/// stage_open fires for a stage that opened within this window.
const JUST_OPENED_SECS: i64 = 60;
/// Pre-mint scan: re-scan a gated drop once its stage is this close.
const PRE_MINT_WINDOW_SECS: i64 = 6 * 3600;
/// …but only if the last scan of that slug is older than this.
const PRE_MINT_MIN_STALE_SECS: i64 = 3600;

/// Discovery (newest-collections probes + on-chain getLogs) runs far less
/// often than the cheap curated-list refresh: it is dozens of API calls per
/// chain and every 90s would beg for 429s.
const DISCOVERY_EVERY_SECS: u64 = 10 * 60;
/// Reminder/pre-mint dedupe keys older than this are pruned.
const SENT_TTL_SECS: i64 = 48 * 3600;

/// Persisted dedupe state so reminders survive a daemon restart.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
struct DedupeState {
    /// key → unix secs when it was recorded (TTL-pruned).
    sent: std::collections::HashMap<String, i64>,
    /// slug → unix secs of the last mint_soon for that drop.
    last_soon: std::collections::HashMap<String, i64>,
    /// slug → unix secs of the last stage_open for that drop.
    last_open: std::collections::HashMap<String, i64>,
}

pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        run(state).await;
    });
}

async fn run(state: Arc<AppState>) {
    let mut last_feed: u64 = 0;
    let mut last_discovery: u64 = 0;
    let dedupe_path = dedupe_path(&state);
    let loaded = load_dedupe(&dedupe_path);
    // key → unix secs when it was recorded (TTL-pruned).
    let mut sent: std::collections::HashMap<String, i64> = loaded
        .as_ref()
        .map(|d| d.sent.clone())
        .unwrap_or_default();
    // slug → unix secs of the last mint_soon for that drop.
    let mut last_soon: std::collections::HashMap<String, i64> = loaded
        .as_ref()
        .map(|d| d.last_soon.clone())
        .unwrap_or_default();
    // slug → unix secs of the last stage_open for that drop.
    let mut last_open: std::collections::HashMap<String, i64> = loaded
        .as_ref()
        .map(|d| d.last_open.clone())
        .unwrap_or_default();
    let mut lock_alerted = false;
    let mut last_auto_scan_ok: u64 = 0;

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(TICK_SECS)).await;

        let (enabled, interval_h, has_key, pre_mint) = {
            let s = state.session.lock();
            (
                s.settings.calendar_enabled,
                s.settings.calendar_scan_interval_hours,
                // Phase 4: the key now lives in the encrypted store (with the
                // pre-migration plaintext as fallback).
                s.os_rest().is_ok(),
                s.settings.calendar_pre_mint_scan,
            )
        };
        if !has_key {
            continue;
        }
        // The settings toggle is labelled "Calendar auto" — off means the
        // whole daemon: feed, reminders and scans, not just the scans.
        if !enabled {
            continue;
        }

        let now = now_unix();

        // ---- feed -------------------------------------------------------
        if now.saturating_sub(last_feed) >= FEED_EVERY_SECS {
            let with_discovery = now.saturating_sub(last_discovery) >= DISCOVERY_EVERY_SECS;
            match cal::refresh_feed(&state, with_discovery).await {
                Ok(_) => {
                    last_feed = now;
                    if with_discovery {
                        last_discovery = now;
                    }
                }
                // A busy net slot is not a feed failure: every permit is held
                // by an interactive command (a listing scan, a mint's probes).
                // Retrying on the next 15 s tick is exactly right, and the
                // journal must not fill with a warning every tick either.
                Err(e) if e.contains("Too many network checks") => {}
                Err(e) => eprintln!("calendar: feed refresh failed: {e}"),
            }
        }

        // ---- reminders (feed timestamps only, no eligibility calls) -----
        if let Some(feed) = minter_core::calendar::CalendarFeed::load(&feed_path(&state)) {
            sent.retain(|_, at| now as i64 - *at < SENT_TTL_SECS);
            last_soon.retain(|_, at| now as i64 - *at < SENT_TTL_SECS);
            last_open.retain(|_, at| now as i64 - *at < SENT_TTL_SECS);
            reminders(
                &state,
                &feed,
                now as i64,
                &mut sent,
                &mut last_soon,
                &mut last_open,
            )
            .await;
            save_dedupe(
                &dedupe_path,
                &DedupeState {
                    sent: sent.clone(),
                    last_soon: last_soon.clone(),
                    last_open: last_open.clone(),
                },
            )
            .await;
        }

        // ---- scheduled WL scan ------------------------------------------
        let scan_every = (interval_h.max(3) as u64) * 3600;
        let due = now.saturating_sub(last_auto_scan_ok) >= scan_every;
        if due && !state.calendar_scan_running() {
            let vault_locked = state.session.lock().signers.is_empty();
            if vault_locked {
                if !lock_alerted {
                    lock_alerted = true;
                    alert(
                        &state,
                        "vault_locked",
                        "🔒 Vault is locked — scheduled calendar WL scan paused. \
                         Unlock to resume.",
                    )
                    .await;
                }
            } else {
                lock_alerted = false;
                // Busy (WL check in flight / nothing to scan) retries on a
                // later tick; don't hammer.
                //
                // `scan` only *launches* the detached pass, so `Ok` means
                // "spawned", not "succeeded": the pass reports its own failure
                // into `calendar_scan.last_error` and `last_finished_at`. The
                // schedule therefore advances on launch (otherwise a pass that
                // fails every time would retry every 15 s forever) while the
                // failure stays visible on the board.
                match cal::scan(&state, None).await {
                    Ok(_) => last_auto_scan_ok = now,
                    Err(e) => eprintln!("calendar: scheduled WL scan not started: {e}"),
                }
            }
        }

        // ---- optional pre-mint scan (T−6h, once per slug per window) ----
        if pre_mint && !state.calendar_scan_running() {
            if let Some(feed) = minter_core::calendar::CalendarFeed::load(&feed_path(&state)) {
                if let Some(snap) =
                    minter_core::calendar::CalendarSnapshot::load(&snapshot_path(&state))
                {
                    for drop in &feed.drops {
                        for stage in &drop.stages {
                            let Some(start) = stage.start_time else { continue };
                            let until = start - now as i64;
                            if until <= 0
                                || until > PRE_MINT_WINDOW_SECS
                                || stage.is_public()
                            {
                                continue;
                            }
                            let key = format!(
                                "premint:{}:{}:{}",
                                drop.slug,
                                stage.label.clone().unwrap_or_else(|| stage.stage_type.clone()),
                                start
                            );
                            if sent.contains_key(&key) {
                                continue;
                            }
                            let stale = snap
                                .get(&drop.slug)
                                .map(|e| now as i64 - e.scanned_at > PRE_MINT_MIN_STALE_SECS)
                                .unwrap_or(true);
                            if stale {
                                let started = cal::scan(
                                    &state,
                                    Some(cal::CalendarScanInput {
                                        slug: Some(drop.slug.clone()),
                                        wallet_addresses: None,
                                        concurrency: None,
                                        force: Some(true),
                                    }),
                                )
                                .await
                                .is_ok();
                                // Mark only on success: a failed start (busy
                                // batch, locked vault) must retry on a later
                                // tick — the T−6h window is a one-shot.
                                if started {
                                    sent.insert(key, now as i64);
                                    save_dedupe(
                                        &dedupe_path,
                                        &DedupeState {
                                            sent: sent.clone(),
                                            last_soon: last_soon.clone(),
                                            last_open: last_open.clone(),
                                        },
                                    )
                                    .await;
                                    break; // one slug per tick
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Per-drop reminder throttles: a drop with five tightly packed stages must
/// arrive as at most one ⏳ per 30 minutes and one 🟢 per hour, not five
/// alerts in five minutes.
const SOON_THROTTLE_SECS: i64 = 30 * 60;
const OPEN_THROTTLE_SECS: i64 = 3600;

async fn reminders(
    state: &Arc<AppState>,
    feed: &minter_core::calendar::CalendarFeed,
    now: i64,
    sent: &mut std::collections::HashMap<String, i64>,
    last_soon: &mut std::collections::HashMap<String, i64>,
    last_open: &mut std::collections::HashMap<String, i64>,
) {
    for drop in &feed.drops {
        for stage in &drop.stages {
            let Some(start) = stage.start_time else { continue };
            let label = stage
                .label
                .clone()
                .unwrap_or_else(|| stage.stage_type.clone());
            let until = start - now;
            // mint_soon: fires once per stage inside the half-hour before
            // opening, throttled per drop. The throttle check comes FIRST:
            // recording a key without sending would swallow that stage's
            // alert forever once the throttle window passes.
            if until > 0 && until <= SOON_WINDOW_SECS {
                let key = format!("soon:{}:{}:{start}", drop.slug, label);
                let throttled = last_soon
                    .get(&drop.slug)
                    .map(|t| now - t < SOON_THROTTLE_SECS)
                    .unwrap_or(false);
                if !throttled && sent.insert(key, now).is_none() {
                    last_soon.insert(drop.slug.clone(), now);
                    alert(
                        state,
                        "mint_soon",
                        &format!(
                            "⏳ Mint soon — {} ({})\n{} · {} · opens in {}m\n{}",
                            drop.name,
                            drop.chain,
                            label,
                            stage
                                .price_eth
                                .map(|p| format!("{p:.4} Ξ"))
                                .unwrap_or_else(|| "—".into()),
                            until / 60,
                            drop.opensea_url.as_deref().unwrap_or(""),
                        ),
                    )
                    .await;
                }
            }
            // stage_open: fires once right after a stage opens (all stage
            // types), throttled per drop — same order: throttle first, then
            // record, so a throttled stage retries on a later tick.
            if until <= 0 && until > -JUST_OPENED_SECS {
                let key = format!("open:{}:{}:{start}", drop.slug, label);
                let throttled = last_open
                    .get(&drop.slug)
                    .map(|t| now - t < OPEN_THROTTLE_SECS)
                    .unwrap_or(false);
                if !throttled && sent.insert(key, now).is_none() {
                    last_open.insert(drop.slug.clone(), now);
                    alert(
                        state,
                        "stage_open",
                        &format!(
                            "🟢 Stage open — {} ({})\n{} · LIVE now\n{}",
                            drop.name,
                            drop.chain,
                            label,
                            drop.opensea_url.as_deref().unwrap_or(""),
                        ),
                    )
                    .await;
                }
            }
        }
    }
}

async fn alert(state: &Arc<AppState>, kind: &str, text: &str) {
    let (token, chat, toggles) = {
        let s = state.session.lock();
        (
            s.settings.telegram_bot_token.clone(),
            s.settings.telegram_chat_id.clone(),
            s.settings.telegram_alerts.clone(),
        )
    };
    if token.trim().is_empty() || chat.trim().is_empty() {
        return;
    }
    if !minter_core::telegram::kind_enabled(&toggles, kind) {
        return;
    }
    let _ = minter_core::telegram::send_message(&token, &chat, text).await;
}

fn feed_path(state: &AppState) -> std::path::PathBuf {
    cal::feed_path(state)
}

fn snapshot_path(state: &AppState) -> std::path::PathBuf {
    cal::snapshot_path(state)
}

/// `calendar_dedupe.json` next to `calendar_feed.json` in the session's data dir.
fn dedupe_path(state: &AppState) -> std::path::PathBuf {
    let mut p = cal::feed_path(state);
    p.set_file_name("calendar_dedupe.json");
    p
}

/// Load persisted dedupe state. Absent or malformed file → fresh state.
fn load_dedupe(path: &std::path::Path) -> Option<DedupeState> {
    let json = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&json).ok()
}

/// Persist dedupe state to disk. Failures are logged but never fatal.
async fn save_dedupe(path: &std::path::Path, dedupe: &DedupeState) {
    let path = path.to_path_buf();
    match serde_json::to_string_pretty(dedupe) {
        Ok(json) => {
            let res = tokio::task::spawn_blocking(move || atomic_write(&path, json)).await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("calendar: dedupe write failed: {e}"),
                Err(e) => eprintln!("calendar: dedupe write task failed: {e}"),
            }
        }
        Err(e) => eprintln!("calendar: dedupe serialize failed: {e}"),
    }
}

/// temp file + fsync + rename, so a crash mid-write never leaves a truncated
/// `calendar_dedupe.json` (a truncated file would re-fire every reminder).
fn atomic_write(path: &std::path::Path, data: String) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut tmp = path.to_path_buf();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "calendar_dedupe.json".into());
    tmp.set_file_name(format!(
        "{name}.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
