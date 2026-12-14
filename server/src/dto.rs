//! Wire types shared with `app.js`.
//!
//! Ported verbatim from `lib.rs`. Tauri's `#[command]` macro generates argument
//! structs with `rename_all = "camelCase"`, so these must keep exactly that
//! shape for the unmodified frontend to talk to us.

use std::collections::HashMap;

use minter_core::api::Session;
use serde::{Deserialize, Serialize};

/// A file the operator picked: opaque token for reading + display path for the UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedFile {
    /// Pass to `read_text_file`; not a filesystem path.
    pub token: String,
    /// Shown in the UI. On the server this is the *client's* filename: the
    /// import commands prefer the token, and the real server path would be
    /// noise the operator cannot act on.
    pub path: String,
}

/// Deliberately **not** `rename_all = "camelCase"`, matching upstream: `app.js`
/// reads `s.vault_label`, `s.wallet_count`, `s.rpc_ok`, `s.proxy_count`,
/// `s.hint_title` and `s.hint_body`. Renaming these blanks the status strip.
#[derive(Serialize)]
pub struct UiStatus {
    pub unlocked: bool,
    pub vault_label: String,
    pub wallet_count: usize,
    pub dry_run: bool,
    pub network: String,
    pub rpc: String,
    pub rpc_ok: bool,
    /// Configured proxy count — surfaced in the status strip so the operator
    /// can see "0 proxies" before starting a 200-wallet run.
    pub proxy_count: usize,
    pub hint_title: String,
    pub hint_body: String,
}

/// What an import touched. `added` is the count of *new* keys; `addresses`
/// names every wallet in the input so the UI can file them into the open card,
/// including keys the vault already held.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResultDto {
    pub added: usize,
    pub addresses: Vec<String>,
}

impl From<minter_core::vault::ImportOutcome> for ImportResultDto {
    fn from(o: minter_core::vault::ImportOutcome) -> Self {
        Self {
            added: o.added,
            addresses: o.addresses,
        }
    }
}

/// Full settings DTO for the settings form (no need to hand-edit .env).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsDto {
    pub alchemy_api_key: String,
    /// Masked hint only (last 4); empty if no key stored.
    pub alchemy_masked: String,
    pub opensea_api_key: String,
    pub opensea_masked: String,
    pub rpc_urls: String,
    pub rpc_url_ethereum: String,
    pub rpc_url_base: String,
    pub rpc_url_polygon: String,
    pub proxy_url: String,
    pub flashbots_relay_url: String,
    pub flashbots_max_blocks: u64,
    pub flashbots_resubmit_ms: u64,
    pub gas_limit: u64,
    pub use_gql: bool,
    pub priority_fee_gwei: String,
    pub base_fee_multiplier: String,
    pub gas_multiplier: String,
    pub max_retries: u32,
    pub quiet: bool,
    pub skip_preflight: bool,
    pub beep: bool,
    pub export_results: bool,
    pub dry_run: bool,
    pub require_live_confirm: bool,
    pub idle_lock_minutes: u32,
    pub fee_refresh_at_fire: String,
    pub calendar_enabled: bool,
    pub calendar_chains: Vec<String>,
    pub calendar_horizon_hours: u32,
    pub calendar_scan_interval_hours: u32,
    pub calendar_wallet_mode: String,
    pub calendar_pre_mint_scan: bool,
    pub telegram_bot_token: String,
    /// Masked hint only.
    pub telegram_masked: String,
    pub telegram_chat_id: String,
    pub telegram_alerts: std::collections::BTreeMap<String, bool>,
    pub config_path: String,
}

impl SettingsDto {
    pub fn from_session(s: &Session) -> Self {
        Self {
            // Never send the full Alchemy secret to the client. Save still
            // accepts a new key; blank keeps the stored one.
            alchemy_api_key: String::new(),
            alchemy_masked: s.settings.alchemy_masked(),
            opensea_api_key: String::new(),
            opensea_masked: s.settings.opensea_masked(),
            rpc_urls: s.settings.rpc_urls.clone(),
            rpc_url_ethereum: s.settings.rpc_url_ethereum.clone(),
            rpc_url_base: s.settings.rpc_url_base.clone(),
            rpc_url_polygon: s.settings.rpc_url_polygon.clone(),
            // Mask `user:pass@` — proxy credentials are paid secrets and must
            // not be shipped to the client on every settings load. Host:port
            // and line order survive so the editor still round-trips; masked
            // lines are restored on save by `merge_masked_proxy_list`.
            proxy_url: minter_core::proxy::mask_proxy_list(&s.settings.proxy_url),
            flashbots_relay_url: s.settings.flashbots_relay_url.clone(),
            flashbots_max_blocks: s.settings.flashbots_max_blocks.max(1),
            flashbots_resubmit_ms: s.settings.flashbots_resubmit_ms.max(200),
            gas_limit: s.settings.gas_limit,
            use_gql: s.settings.use_gql,
            priority_fee_gwei: s.settings.priority_fee_gwei.clone(),
            base_fee_multiplier: s.settings.base_fee_multiplier.clone(),
            gas_multiplier: s.settings.gas_multiplier.clone(),
            max_retries: s.settings.max_retries,
            quiet: s.settings.quiet,
            skip_preflight: s.settings.skip_preflight,
            beep: s.settings.beep,
            export_results: s.settings.export_results,
            dry_run: s.dry_run,
            require_live_confirm: s.settings.require_live_confirm,
            idle_lock_minutes: s.settings.idle_lock_minutes,
            fee_refresh_at_fire: if s.settings.fee_refresh_at_fire.trim().is_empty() {
                "mainnetOnly".into()
            } else {
                s.settings.fee_refresh_at_fire.clone()
            },
            calendar_enabled: s.settings.calendar_enabled,
            calendar_chains: s.settings.calendar_chains.clone(),
            calendar_horizon_hours: s.settings.calendar_horizon_hours,
            calendar_scan_interval_hours: s.settings.calendar_scan_interval_hours,
            calendar_wallet_mode: if s.settings.calendar_wallet_mode.trim().is_empty() {
                "all".into()
            } else {
                s.settings.calendar_wallet_mode.clone()
            },
            calendar_pre_mint_scan: s.settings.calendar_pre_mint_scan,
            // Never send the bot token to the client; blank keeps stored.
            telegram_bot_token: String::new(),
            telegram_masked: s.settings.telegram_masked(),
            telegram_chat_id: s.settings.telegram_chat_id.clone(),
            telegram_alerts: s.settings.telegram_alerts.clone(),
            config_path: s.config_path().display().to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSettingsInput {
    /// Empty string keeps existing key; non-empty replaces.
    pub alchemy_api_key: Option<String>,
    pub opensea_api_key: Option<String>,
    pub clear_opensea: Option<bool>,
    pub rpc_urls: Option<String>,
    pub rpc_url_ethereum: Option<String>,
    pub rpc_url_base: Option<String>,
    pub rpc_url_polygon: Option<String>,
    pub proxy_url: Option<String>,
    pub gas_limit: Option<u64>,
    pub use_gql: Option<bool>,
    pub priority_fee_gwei: Option<String>,
    pub base_fee_multiplier: Option<String>,
    pub gas_multiplier: Option<String>,
    pub max_retries: Option<u32>,
    pub quiet: Option<bool>,
    pub skip_preflight: Option<bool>,
    pub beep: Option<bool>,
    pub export_results: Option<bool>,
    pub dry_run: Option<bool>,
    pub require_live_confirm: Option<bool>,
    pub idle_lock_minutes: Option<u32>,
    pub fee_refresh_at_fire: Option<String>,
    /// If true, clear alchemy key.
    pub clear_alchemy: Option<bool>,
    pub flashbots_relay_url: Option<String>,
    pub flashbots_max_blocks: Option<u64>,
    pub flashbots_resubmit_ms: Option<u64>,
    pub calendar_enabled: Option<bool>,
    pub calendar_chains: Option<Vec<String>>,
    pub calendar_horizon_hours: Option<u32>,
    pub calendar_scan_interval_hours: Option<u32>,
    pub calendar_wallet_mode: Option<String>,
    pub calendar_pre_mint_scan: Option<bool>,
    pub telegram_bot_token: Option<String>,
    pub clear_telegram: Option<bool>,
    pub telegram_chat_id: Option<String>,
    pub telegram_alerts: Option<std::collections::BTreeMap<String, bool>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletBalancesInput {
    pub wallet_addresses: Option<Vec<String>>,
    /// Optional chain name (Raw Mint uses selected network).
    pub chain: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeNetworksInput {
    /// Chain names e.g. ethereum, base, polygon. Empty → common set.
    pub chains: Option<Vec<String>>,
    /// Route JSON-RPC through first Settings proxy.
    pub via_proxy: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawProbeInput {
    pub chain: String,
    pub contract: String,
    pub quantity: Option<u32>,
    pub preset: Option<String>,
}

/// Custom Contract decode/adapt (Phase 3A).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomDecodeInput {
    pub chain: String,
    pub tx_hash: String,
    /// Optional user value override (ETH decimal string). Never auto-raised.
    pub value_eth: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAdaptRunInput {
    pub chain: String,
    pub tx_hash: String,
    pub value_eth: Option<String>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    pub wallet_addresses: Option<Vec<String>>,
}

/// Wallet tools (Phase 3C).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCheckInput {
    pub chain: String,
    /// erc20 | erc721 | erc1155.
    pub kind: String,
    pub token: String,
    /// Mandatory for erc1155, raw integer id.
    pub token_id: Option<String>,
}

/// Thirdweb read-only inspection (Phase 3B).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThirdwebInspectInput {
    pub chain: String,
    pub contract: String,
}

/// OpenSea key management (Phase 4). Secrets are write-only inputs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeyImportInput {
    /// Write-only: never echoed back, never logged.
    pub secret: String,
    /// developer | legacy
    pub source: Option<String>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeyGenerateInput {
    pub confirm: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeyHealthInput {
    pub key_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeyDeleteInput {
    pub key_id: String,
    pub confirm: Option<String>,
}

/// Instant-issuer endpoint URL (empty string = disable).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsIssuerUrlInput {
    pub url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfSendInput {
    pub chain: String,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    pub wallet_addresses: Option<Vec<String>>,
    /// Read-only preview (not a dry-run execution mode).
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Erc20DistributeInput {
    pub chain: String,
    pub token: String,
    pub from: String,
    /// (address, raw integer amount) pairs.
    pub recipients: Vec<(String, String)>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Erc20ConsolidateInput {
    pub chain: String,
    pub token: String,
    pub destination: String,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    pub wallet_addresses: Option<Vec<String>>,
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Erc721DistributeInput {
    pub chain: String,
    pub token: String,
    pub from: String,
    /// (address, token id) pairs.
    pub recipients: Vec<(String, String)>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Erc1155DistributeInput {
    pub chain: String,
    pub token: String,
    pub from: String,
    /// (address, token id, raw integer amount) triples — amount mandatory.
    pub recipients: Vec<(String, String, String)>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    #[serde(default)]
    pub preview_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepEthInput {
    pub chain: String,
    pub destination: String,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepNftsInput {
    pub chain: String,
    pub contract: String,
    pub destination: String,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardMintedInput {
    pub chain: String,
    pub contract: String,
    pub destination: String,
    pub wallet_addresses: Option<Vec<String>>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunMintInput {
    pub slug: String,
    pub quantity: Option<u32>,
    pub dry_run: Option<bool>,
    pub phase_index: Option<usize>,
    pub confirm: Option<String>,
    /// Selected vault addresses (if empty/absent → all wallets).
    pub wallet_addresses: Option<Vec<String>>,
    /// RPC chain override (ethereum, base, …).
    pub chain_override: Option<String>,
    /// Gas limit: omit = settings; 0 = auto estimate; n = fixed (manual).
    pub gas_limit: Option<u64>,
    /// Optional priority fee gwei override.
    pub priority_fee_gwei: Option<String>,
    /// address → proxy list index (manual mapping).
    pub proxy_overrides: Option<HashMap<String, u32>>,
    /// Schedule: unix or ISO/RFC3339.
    pub at_time: Option<String>,
    /// Per-wallet quantity overrides.
    pub wallet_quantities: Option<HashMap<String, u32>>,
    pub skip_estimate_on_open: Option<bool>,
    pub use_flashbots: Option<bool>,
    pub auto_forward: Option<bool>,
    pub forward_to: Option<String>,
    /// Which task card this run belongs to. Sent back out by `mint_status` so a
    /// reloaded page can find the run's card again instead of showing it idle.
    pub task_id: Option<String>,
    pub task_name: Option<String>,
}

/// What the server knows about the run in flight.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MintStatus {
    pub running: bool,
    /// Whether Stop would be honoured — only some money paths poll the token.
    pub cancellable: bool,
    pub run_id: u64,
    pub task_id: Option<String>,
    pub task_name: Option<String>,
    pub slug: Option<String>,
    pub dry_run: bool,
    /// Unix seconds; 0 when nothing is running.
    pub started_at: u64,
    /// `mint` or `buy` — lets the UI tell an adoptable mint from a
    /// seconds-long OS buy holding the same money-path slot.
    pub kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WarmAuthInput {
    pub wallet_addresses: Option<Vec<String>>,
    /// address → proxy list index, the same manual mapping the mint takes. Auth
    /// must run through the proxy the mint will use, or the SIWE token is issued
    /// to one exit IP and spent from another.
    pub proxy_overrides: Option<HashMap<String, u32>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckEligibilityWalletsInput {
    pub slug: String,
    /// If empty/absent → all unlocked wallets.
    pub wallet_addresses: Option<Vec<String>>,
    /// Operator-selected worker count (forced to 1 when no proxies are set).
    pub concurrency: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawMintInput {
    pub chain: String,
    pub contract: String,
    pub function: String,
    pub params: Option<Vec<String>>,
    pub value_eth: Option<String>,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    /// Selected vault addresses (if empty/absent → all wallets).
    pub wallet_addresses: Option<Vec<String>>,
    pub use_flashbots: Option<bool>,
    pub priority_fee_gwei: Option<String>,
    pub max_fee_gwei: Option<String>,
    pub gas_multiplier: Option<String>,
    pub gas_limit: Option<u64>,
    /// Lowercase `0x` address → full function params (merkle proof per wallet).
    #[serde(default)]
    pub wallet_params: Option<std::collections::HashMap<String, Vec<String>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisperseInput {
    pub chain: String,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    pub amount_eth: String,
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
    /// Pay everyone in a single transaction through the Disperse contract.
    /// Absent means the per-wallet path, which is what older clients get.
    pub one_tx: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployDisperseInput {
    pub chain: String,
    /// Vault wallet that pays for the deployment and sends it.
    pub from_address: String,
    /// Absent means dry-run — a deployment costs real gas.
    pub dry_run: Option<bool>,
    pub confirm: Option<String>,
}

/// Fee for the whole batch sent as one transaction.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisperseOneTxFeeInput {
    pub chain: String,
    pub from_address: String,
    pub to_addresses: Vec<String>,
    pub amount_eth: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisperseFeeInput {
    pub chain: String,
    pub from_address: String,
    /// Any one recipient — the estimate is per transfer, and they are identical.
    pub to_address: String,
    pub amount_eth: String,
}

// ---------------------------------------------------------------------------
// wallet_meta.json — groups + proxy map (no private keys)
// ---------------------------------------------------------------------------

/// Current on-disk schema for `wallet_meta.json`.
///
/// v1 stored one group name per wallet. A wallet can be whitelisted for several
/// drop phases at once, so v2 stores a list and the UI shows a wallet in every
/// card it belongs to.
pub const WALLET_META_VERSION: u32 = 2;

/// `groups` as written by either schema version.
///
/// v1: `{"0xab…": "batch-1"}` · v2: `{"0xab…": ["batch-1", "fleurhoodart-phase-2"]}`
/// Untagged so a v1 file still parses; [`WalletMetaFile::normalize`] lifts it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GroupsField {
    /// v2 — the shape we always write.
    Many(HashMap<String, Vec<String>>),
    /// v1 — read-only, migrated on load.
    One(HashMap<String, String>),
}

impl Default for GroupsField {
    fn default() -> Self {
        Self::Many(Default::default())
    }
}

/// Per-card metadata. Membership alone can't carry this: a card the operator
/// just created has no wallets yet, and inferring "newest first" or the source
/// collection from a name is guesswork.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CardMeta {
    /// Unix ms. 0 when unknown (a card inferred from an older file).
    #[serde(default)]
    pub created_at: i64,
    /// Collection slug for cards produced by a WL check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// Drop phase label as OpenSea reported it, e.g. "Phase 2".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WalletMetaFile {
    /// Defaulted, like the fields below: a file missing one key used to fail
    /// the whole parse, which sent every group assignment to a backup copy and
    /// showed the operator an empty Wallets page.
    #[serde(default)]
    pub version: u32,
    /// address → group names the wallet belongs to (may be empty).
    #[serde(default)]
    pub groups: GroupsField,
    /// address → proxy list index
    #[serde(default)]
    pub proxy_map: HashMap<String, u32>,
    /// card name → metadata. Holds cards that currently have no wallets, which
    /// membership alone would forget.
    #[serde(default)]
    pub cards: HashMap<String, CardMeta>,
    /// The wallet the operator funds from. It is one address among hundreds and
    /// belongs to no card, so without remembering it every disperse starts by
    /// hunting for it in the dropdown.
    #[serde(default)]
    pub funding_wallet: Option<String>,
    /// The only vault wallet allowed to buy OpenSea listings (OS Buy ★).
    #[serde(default)]
    pub buyer_wallet: Option<String>,
    /// Wallet that receives minted NFTs and accepts Flip Offer dumps.
    #[serde(default)]
    pub flip_wallet: Option<String>,
}

impl WalletMetaFile {
    pub fn empty() -> Self {
        Self {
            version: WALLET_META_VERSION,
            groups: GroupsField::default(),
            proxy_map: Default::default(),
            cards: Default::default(),
            funding_wallet: None,
            buyer_wallet: None,
            flip_wallet: None,
        }
    }

    /// Migrate a loaded file to v2 in place: a v1 string becomes a one-element
    /// list, and an empty name becomes no membership at all (v1 used `""` to
    /// mean "ungrouped", which as a list entry would show up as a nameless
    /// card). Duplicates within one wallet are dropped, order preserved.
    pub fn normalize(&mut self) {
        let mut many = match std::mem::take(&mut self.groups) {
            GroupsField::Many(m) => m,
            GroupsField::One(one) => one
                .into_iter()
                .map(|(addr, g)| {
                    let list = if g.trim().is_empty() {
                        Vec::new()
                    } else {
                        vec![g]
                    };
                    (addr, list)
                })
                .collect(),
        };
        for list in many.values_mut() {
            let mut seen = std::collections::HashSet::new();
            list.retain(|g| !g.trim().is_empty() && seen.insert(g.clone()));
        }
        // A wallet with no memberships carries no information — drop the key so
        // the file doesn't grow one empty array per wallet ever grouped.
        many.retain(|_, list| !list.is_empty());
        // Every card a wallet points at must exist as a card, so a file written
        // by an older build (memberships, no `cards`) still shows its cards.
        for list in many.values() {
            for name in list {
                self.cards.entry(name.clone()).or_default();
            }
        }
        self.cards.retain(|name, _| !name.trim().is_empty());
        self.groups = GroupsField::Many(many);
        self.version = WALLET_META_VERSION;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TasksFile {
    pub version: u32,
    pub tasks: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunsHistoryFile {
    pub version: u32,
    /// Newest first.
    pub runs: Vec<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: the migrated map, so tests read as assertions about content.
    fn groups_of(f: &WalletMetaFile) -> HashMap<String, Vec<String>> {
        match &f.groups {
            GroupsField::Many(m) => m.clone(),
            GroupsField::One(_) => panic!("normalize() left the file on v1"),
        }
    }

    #[test]
    fn wallet_meta_v1_migrates_to_list() {
        let raw = r#"{"version":1,"groups":{"0xaa":"batch-1","0xbb":""},"proxyMap":{"0xaa":3}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        assert_eq!(f.version, WALLET_META_VERSION);
        let g = groups_of(&f);
        assert_eq!(g.get("0xaa"), Some(&vec!["batch-1".to_string()]));
        // v1 used "" for "ungrouped" — it must not become a nameless card.
        assert!(!g.contains_key("0xbb"));
        // Untouched by the migration.
        assert_eq!(f.proxy_map.get("0xaa"), Some(&3));
    }

    #[test]
    fn wallet_meta_v2_roundtrips_multiple_groups() {
        let raw =
            r#"{"version":2,"groups":{"0xaa":["batch-1","fleurhoodart-phase-2"]},"proxyMap":{}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        assert_eq!(
            groups_of(&f).get("0xaa"),
            Some(&vec![
                "batch-1".to_string(),
                "fleurhoodart-phase-2".to_string()
            ])
        );
        let out = serde_json::to_string(&f).unwrap();
        assert!(out.contains("\"version\":2"));
        // Re-reading our own output must be stable.
        let mut again: WalletMetaFile = serde_json::from_str(&out).unwrap();
        again.normalize();
        assert_eq!(groups_of(&again), groups_of(&f));
    }

    #[test]
    fn wallet_meta_normalize_drops_dupes_and_empties() {
        let raw = r#"{"version":2,"groups":{"0xaa":["a","a"," ","b"],"0xbb":[]},"proxyMap":{}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        let g = groups_of(&f);
        assert_eq!(
            g.get("0xaa"),
            Some(&vec!["a".to_string(), "b".to_string()]),
            "duplicate and blank names must not survive"
        );
        assert!(!g.contains_key("0xbb"), "empty membership carries no info");
    }

    #[test]
    fn wallet_meta_backfills_cards_from_memberships() {
        // A file written before `cards` existed: the cards must still appear.
        let raw = r#"{"version":2,"groups":{"0xaa":["batch-1","fleurhoodart-phase-2"]}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        assert!(f.cards.contains_key("batch-1"));
        assert!(f.cards.contains_key("fleurhoodart-phase-2"));
        assert_eq!(f.cards.len(), 2);
    }

    #[test]
    fn wallet_meta_keeps_empty_cards() {
        // The card the operator just made, before anything is imported into it.
        let raw = r#"{"version":2,"groups":{},"cards":{"new-drop":{"createdAt":123,"collection":"fleurhoodart"}}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        let c = f.cards.get("new-drop").expect("empty card must survive");
        assert_eq!(c.created_at, 123);
        assert_eq!(c.collection.as_deref(), Some("fleurhoodart"));
    }

    #[test]
    fn wallet_meta_missing_fields_do_not_discard_the_file() {
        // A missing key used to fail the whole parse, and load_wallet_meta
        // then backed the file up and returned an empty one — silently losing
        // every group and proxy assignment.
        let raw = r#"{"groups":{"0xaa":"g"}}"#;
        let mut f: WalletMetaFile = serde_json::from_str(raw).unwrap();
        f.normalize();
        assert_eq!(f.version, WALLET_META_VERSION);
        assert_eq!(groups_of(&f).get("0xaa"), Some(&vec!["g".to_string()]));
        assert!(f.proxy_map.is_empty());

        // Proxies alone, no groups key at all.
        let mut only_proxies: WalletMetaFile =
            serde_json::from_str(r#"{"version":2,"proxyMap":{"0xbb":7}}"#).unwrap();
        only_proxies.normalize();
        assert_eq!(only_proxies.proxy_map.get("0xbb"), Some(&7));
        assert!(groups_of(&only_proxies).is_empty());
    }

    #[test]
    fn wallet_meta_buyer_wallet_optional() {
        let mut f: WalletMetaFile = serde_json::from_str(r#"{"version":2,"groups":{}}"#).unwrap();
        f.normalize();
        assert!(f.buyer_wallet.is_none());
        f.buyer_wallet = Some("0xAA".into());
        let out = serde_json::to_string(&f).unwrap();
        assert!(out.contains("buyerWallet"));
        let again: WalletMetaFile = serde_json::from_str(&out).unwrap();
        assert_eq!(again.buyer_wallet.as_deref(), Some("0xAA"));
    }
}
