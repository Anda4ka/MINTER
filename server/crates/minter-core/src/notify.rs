//! Per-transaction notification sinks over the strategy event bus (Phase 5).
//!
//! Non-blocking by construction: the hub subscribes to the [`EventBus`],
//! converts a SUBSET of wallet states into sanitized messages (Broadcast /
//! ConfirmedSuccess / ConfirmedRevert / terminal failure) and hands each to
//! sink tasks. A sink failure NEVER changes a tx outcome and never blocks
//! the hot path (prompt §8).
//!
//! Dedup: one notification per logical transition
//! `(run, wallet, state, tx_hash)` — RPC fanout or reconnects cannot double
//! it. Payload carries run/adapter/chain/short wallet/status/tx hash
//! explorer link/gas and a sanitized error; never raw calldata, signed tx,
//! full wallet lists, RPC/proxy URLs or secrets.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use zeroize::Zeroizing;

use crate::strategy::events::{EventBus, TxEvent};
use crate::strategy::types::WalletTxState;

/// Which wallet states produce a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Broadcast,
    ConfirmedSuccess,
    ConfirmedRevert,
    TerminalFailure,
}

/// Map a wallet state to its notification kind (None = silent).
pub fn note_kind(state: WalletTxState) -> Option<NoteKind> {
    match state {
        WalletTxState::Broadcast => Some(NoteKind::Broadcast),
        WalletTxState::ConfirmedSuccess => Some(NoteKind::ConfirmedSuccess),
        WalletTxState::ConfirmedRevert => Some(NoteKind::ConfirmedRevert),
        WalletTxState::RejectedBeforeSign | WalletTxState::Dropped | WalletTxState::Replaced => {
            Some(NoteKind::TerminalFailure)
        }
        // Unknown stays silent: an ambiguous outcome is not news until it
        // resolves (and it must never be presented as failure or success).
        WalletTxState::Unknown
        | WalletTxState::Pending
        | WalletTxState::Prepared
        | WalletTxState::Simulated
        | WalletTxState::Signed => None,
    }
}

/// The sanitized message every sink renders.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SinkMessage {
    pub kind: &'static str,
    pub run_id: String,
    pub adapter: String,
    pub strategy: String,
    pub chain_id: u64,
    /// Shortened wallet (first/last 4), never the full address list.
    pub wallet_short: String,
    pub status: &'static str,
    pub tx_hash: Option<String>,
    /// Explorer link derived from chain id + hash (display only).
    pub explorer_url: Option<String>,
    pub gas_used: Option<u64>,
    pub error: Option<String>,
}

pub fn explorer_tx_url(chain_id: u64, tx_hash: &str) -> Option<String> {
    let base = match chain_id {
        1 => "https://etherscan.io/tx/",
        8453 => "https://basescan.org/tx/",
        137 => "https://polygonscan.com/tx/",
        42161 => "https://arbiscan.io/tx/",
        10 => "https://optimistic.etherscan.io/tx/",
        7777777 => "https://explorer.zora.energy/tx/",
        57073 => "https://explorer.inkonchain.com/tx/",
        _ => return None,
    };
    Some(format!("{base}{tx_hash}"))
}

/// A notification sink. `send` performs its own bounded retries.
pub trait NotificationSink: Send + Sync {
    fn name(&self) -> &'static str;
    fn send<'a>(
        &'a self,
        msg: &'a SinkMessage,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;
}

/// Dedup key: one notification per logical transition.
fn dedup_key(msg: &SinkMessage) -> String {
    format!(
        "{}|{}|{}|{}",
        msg.run_id,
        msg.wallet_short,
        msg.kind,
        msg.tx_hash.as_deref().unwrap_or("-")
    )
}

/// Fan-out hub. Cheap to build; drop stops the pump task.
pub struct NotifyHub {
    sinks: Vec<Arc<dyn NotificationSink>>,
}

impl NotifyHub {
    pub fn new(sinks: Vec<Arc<dyn NotificationSink>>) -> Arc<Self> {
        Arc::new(Self { sinks })
    }

    pub fn sink_count(&self) -> usize {
        self.sinks.len()
    }

    /// One-shot sanitized test message to every sink (UI "Test" button).
    pub async fn send_test(&self) -> Vec<String> {
        let msg = SinkMessage {
            kind: "test",
            run_id: "test-run".into(),
            adapter: "test".into(),
            strategy: "standard".into(),
            chain_id: 8453,
            wallet_short: "0x0000...0000".into(),
            status: "test",
            tx_hash: None,
            explorer_url: None,
            gas_used: None,
            error: None,
        };
        let mut out = Vec::new();
        for sink in &self.sinks {
            let r = sink.send(&msg).await;
            out.push(match r {
                Ok(()) => format!("{}: ok", sink.name()),
                Err(e) => format!("{}: {}", sink.name(), crate::safe_truncate(&e.to_string(), 120)),
            });
        }
        out
    }

    /// Subscribe to the run's event bus and dispatch sanitized messages.
    /// Returns instantly; the pump runs in the background.
    pub fn attach(self: &Arc<Self>, events: &EventBus) {
        if self.sinks.is_empty() {
            return;
        }
        let mut rx = events.subscribe();
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let mut seen: HashSet<String> = HashSet::new();
            while let Ok(ev) = rx.recv().await {
                let Some(kind) = note_kind(ev.state) else { continue };
                let msg = event_to_message(&ev, kind);
                let key = dedup_key(&msg);
                if !seen.insert(key) {
                    continue; // logical duplicate (fanout/reconnect)
                }
                for sink in &hub.sinks {
                    let sink = Arc::clone(sink);
                    let msg = msg.clone();
                    // Fire-and-forget: a slow/broken sink must never hold the
                    // hot path; errors die in the task.
                    tokio::spawn(async move {
                        if let Err(e) = sink.send(&msg).await {
                            crate::rlog!("notify[{}]: {}", sink.name(), crate::safe_truncate(&e.to_string(), 120));
                        }
                    });
                }
            }
        });
    }
}

fn event_to_message(ev: &TxEvent, kind: NoteKind) -> SinkMessage {
    let tx_hash = ev.tx_hash.map(|h| format!("{h:#x}"));
    let wallet_short = match ev.wallet {
        Some(w) => crate::sign::shorten_address(&w),
        None => "-".to_string(),
    };
    let (kind_s, status) = match kind {
        NoteKind::Broadcast => ("broadcast", "broadcast"),
        NoteKind::ConfirmedSuccess => ("confirmed", "confirmed"),
        NoteKind::ConfirmedRevert => ("reverted", "reverted"),
        NoteKind::TerminalFailure => ("failed", "terminal-failure"),
    };
    SinkMessage {
        kind: kind_s,
        run_id: ev.run_id.clone(),
        adapter: ev.adapter.clone(),
        strategy: ev.strategy.clone(),
        chain_id: ev.chain_id,
        wallet_short,
        status,
        explorer_url: tx_hash
            .as_deref()
            .and_then(|h| explorer_tx_url(ev.chain_id, h)),
        tx_hash,
        gas_used: ev.gas_used,
        error: (!ev.message.is_empty())
            .then(|| crate::safe_truncate(&ev.message, 160).to_string()),
    }
}

// ---------------------------------------------------------------------------
// Discord webhook sink
// ---------------------------------------------------------------------------

/// Encrypted-at-rest Discord webhook URL lives in the notify secret store;
/// this sink only ever holds it in memory.
pub struct DiscordSink {
    webhook_url: Zeroizing<String>,
}

const DISCORD_MAX_RETRIES: u32 = 3;

impl DiscordSink {
    pub fn new(webhook_url: String) -> Result<Self> {
        let url = webhook_url.trim().to_string();
        validate_discord_url(&url)?;
        Ok(Self {
            webhook_url: Zeroizing::new(url),
        })
    }

    fn render(&self, m: &SinkMessage) -> serde_json::Value {
        let color = match m.kind {
            "confirmed" => 0x2ecc71u32,
            "reverted" | "failed" => 0xe74c3c,
            _ => 0x3498db,
        };
        let mut fields = vec![
            serde_json::json!({"name": "Run", "value": m.run_id, "inline": true}),
            serde_json::json!({"name": "Path", "value": format!("{} / {}", m.adapter, m.strategy), "inline": true}),
            serde_json::json!({"name": "Chain", "value": m.chain_id, "inline": true}),
            serde_json::json!({"name": "Wallet", "value": m.wallet_short, "inline": true}),
            serde_json::json!({"name": "Status", "value": m.status, "inline": true}),
        ];
        if let Some(hash) = &m.tx_hash {
            fields.push(serde_json::json!({
                "name": "Tx",
                "value": m.explorer_url.clone().unwrap_or_else(|| hash.clone()),
                "inline": false
            }));
        }
        if let Some(gas) = m.gas_used {
            fields.push(serde_json::json!({"name": "Gas used", "value": gas, "inline": true}));
        }
        if let Some(err) = &m.error {
            fields.push(serde_json::json!({
                "name": "Error",
                "value": crate::safe_truncate(err, 100),
                "inline": false
            }));
        }
        serde_json::json!({
            "embeds": [{ "title": format!("mint · {}", m.kind), "color": color, "fields": fields }]
        })
    }
}

fn validate_discord_url(url: &str) -> Result<()> {
    let parsed = url
        .parse::<reqwest::Url>()
        .context("invalid webhook URL")?;
    if parsed.scheme() != "https" {
        bail!("Discord webhook must be HTTPS");
    }
    let host = parsed.host_str().unwrap_or_default();
    if host != "discord.com" && host != "discordapp.com" {
        bail!("Discord webhook must point at discord.com/discordapp.com");
    }
    if !parsed.path().starts_with("/api/webhooks/") {
        bail!("URL is not a Discord webhook path");
    }
    Ok(())
}

impl NotificationSink for DiscordSink {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn send<'a>(
        &'a self,
        msg: &'a SinkMessage,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
        // No redirects to another origin: a webhook URL that bounces is a
        // leak vector, so redirects are disabled outright.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .context("discord http")?;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let resp = client
                .post(self.webhook_url.as_str())
                .json(&self.render(msg))
                .send()
                .await
                .context("discord send")?;
            match resp.status().as_u16() {
                200..=299 => return Ok(()),
                429 => {
                    // Respect Retry-After; beyond the bounded attempts this
                    // message is dropped — notification loss is acceptable,
                    // tx outcome changes are not.
                    let wait = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .unwrap_or(2)
                        .min(30);
                    if attempt >= DISCORD_MAX_RETRIES {
                        bail!("discord 429 after {attempt} attempts");
                    }
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
                s if (500..=599).contains(&s) && attempt < DISCORD_MAX_RETRIES => {
                    let jitter = (attempt as u64 * 150) + (rand_jitter_ms() % 150);
                    tokio::time::sleep(Duration::from_millis(jitter)).await;
                }
                s => bail!("discord HTTP {s}"),
            }
        }
        })
    }
}

fn rand_jitter_ms() -> u64 {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).unwrap_or(());
    u32::from_le_bytes(b) as u64
}

// ---------------------------------------------------------------------------
// Telegram sink (reuses the existing transport; opt-in per-tx kind)
// ---------------------------------------------------------------------------

pub struct TelegramSink {
    token: Zeroizing<String>,
    chat_id: String,
}

impl TelegramSink {
    pub fn new(token: String, chat_id: String) -> Self {
        Self {
            token: Zeroizing::new(token),
            chat_id,
        }
    }
}

impl NotificationSink for TelegramSink {
    fn name(&self) -> &'static str {
        "telegram"
    }

    fn send<'a>(
        &'a self,
        msg: &'a SinkMessage,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
        // Same transport as the calendar alerts (no second bot client).
        let tx = msg
            .tx_hash
            .as_deref()
            .map(|h| {
                msg.explorer_url
                    .clone()
                    .unwrap_or_else(|| h.to_string())
            })
            .unwrap_or_default();
        let err = msg
            .error
            .as_deref()
            .map(|e| format!("\n⚠️ {}", crate::safe_truncate(e, 120)))
            .unwrap_or_default();
        let text = format!(
            "mint · {} · {} · chain {}\nwallet {} → {}{}{}",
            msg.kind,
            msg.adapter,
            msg.chain_id,
            msg.wallet_short,
            msg.status,
            if tx.is_empty() { String::new() } else { format!("\n{}", tx) },
            err
        );
        crate::telegram::send_message(self.token.as_str(), &self.chat_id, &text).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(state: WalletTxState, hash: Option<alloy_primitives::B256>) -> TxEvent {
        TxEvent {
            event_id: 1,
            run_id: "run-1".into(),
            ts_ms: 0,
            chain_id: 8453,
            adapter: "raw".into(),
            strategy: "standard".into(),
            wallet: Some(alloy_primitives::Address::from([7u8; 20])),
            state,
            run_terminal: None,
            attempt: 1,
            nonce: Some(1),
            tx_hash: hash,
            gas_used: None,
            cost_wei: None,
            error_kind: None,
            message: String::new(),
        }
    }

    #[test]
    fn only_notable_states_notify_and_unknown_stays_silent() {
        assert_eq!(
            note_kind(WalletTxState::Broadcast),
            Some(NoteKind::Broadcast)
        );
        assert_eq!(
            note_kind(WalletTxState::ConfirmedSuccess),
            Some(NoteKind::ConfirmedSuccess)
        );
        assert_eq!(
            note_kind(WalletTxState::Unknown),
            None,
            "UNKNOWN must not notify as failure or success"
        );
        assert_eq!(note_kind(WalletTxState::Signed), None);
    }

    #[test]
    fn dedup_key_collapses_fanout_of_one_transition() {
        let hash = alloy_primitives::B256::from([3; 32]);
        let m1 = event_to_message(&ev(WalletTxState::Broadcast, Some(hash)), NoteKind::Broadcast);
        let m2 = event_to_message(&ev(WalletTxState::Broadcast, Some(hash)), NoteKind::Broadcast);
        assert_eq!(dedup_key(&m1), dedup_key(&m2));
        let m3 =
            event_to_message(&ev(WalletTxState::ConfirmedSuccess, Some(hash)), NoteKind::ConfirmedSuccess);
        assert_ne!(dedup_key(&m1), dedup_key(&m3));
    }

    #[test]
    fn message_is_sanitized() {
        let m = event_to_message(
            &ev(WalletTxState::ConfirmedRevert, Some(alloy_primitives::B256::from([1; 32]))),
            NoteKind::ConfirmedRevert,
        );
        let s = serde_json::to_string(&m).unwrap();
        // Short wallet form only (0x prefix + …), never a full address.
        assert!(m.wallet_short.contains("...") && m.wallet_short.len() < 15);
        assert!(!s.contains("calldata"));
        assert!(!s.contains("http://"));
        assert!(m.explorer_url.as_deref().unwrap_or("").starts_with("https://"));
    }

    #[test]
    fn discord_url_validation_is_strict() {
        assert!(DiscordSink::new("https://discord.com/api/webhooks/123/abc".into()).is_ok());
        assert!(DiscordSink::new("https://discordapp.com/api/webhooks/1/x".into()).is_ok());
        assert!(DiscordSink::new("http://discord.com/api/webhooks/1/x".into()).is_err());
        assert!(DiscordSink::new("https://evil.example/api/webhooks/1/x".into()).is_err());
        assert!(DiscordSink::new("https://discord.com/other".into()).is_err());
        assert!(DiscordSink::new("not a url".into()).is_err());
    }
}
