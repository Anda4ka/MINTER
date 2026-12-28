# Where this code came from

This server began as a headless front-end for MINTER, the desktop app that now
lives in [`../desktop`](../desktop) in this repository. Three parts were taken from it:

| Here | From MINTER |
|---|---|
| `crates/minter-core/` | `crates/minter-core/` — copied wholesale |
| `ui/` | `crates/minter-desktop/ui/` — copied wholesale |
| `src/commands/`, `src/state.rs`, `src/dto.rs`, `src/files.rs`, `src/statefiles.rs`, `src/idle.rs`, `src/reporters.rs` | `crates/minter-desktop/src-tauri/src/lib.rs` — hand-ported |

The copy was taken at MINTER v0.3.1 (`dc444f07`, working tree dirty).
Licensed `MIT OR Apache-2.0`, authored by Anda4ka.

**The fork is now real, in both directions.** Development happens here; fixes
made in the desktop do not arrive on their own, and nothing here goes back.
Everything in this tree — core included — is ours to edit.

## Invariants that must not be broken

Each of these is a bug that was found, fixed and paid for once. They are subtle
enough that a plausible-looking refactor reintroduces them silently, which is
why they are listed rather than left to the code to explain.

| Invariant | Where | Breaks as |
|---|---|---|
| Single `compare_exchange` in `MintBusyGuard` | `src/state.rs:40` | Stop reports a live run cannot be cancelled |
| `run_id` / `cancel_target` publish ordering | `src/commands/mint.rs:87` | a late `cancel_mint` aborts the **next** run |
| Session mutex held across the run-state check | `src/commands/vault.rs:60`, watchdog in `src/idle.rs` | keys stay in RAM after the UI reports "locked" |
| Selective write-back in `probe_rpc` | `src/commands/settings.rs:226` | restoring the snapshot silently re-unlocks the vault |
| Open-once-then-stat in `read_text_file` | `src/files.rs:105` | TOCTOU on the key file |
| `batch_limit` slot around `batch_cancel.reset()` | `src/commands/batch.rs:83` | reset un-cancels an already-stopped run |
| File fsync + directory fsync in `atomic_write_json` | `src/statefiles.rs:40` | `tasks.json` lost on power cut |
| Disperse contract bytecode compared in full before every batch | `crates/minter-core/src/disperse_contract.rs` | the whole payout goes to whatever code sits at that address |
| No fallback gas limit for a batch send | `crates/minter-core/src/disperse_contract.rs` | the batch runs out of gas, burns the fee and delivers nothing |
| Wallet→proxy assignment written by whatever authenticates, never by the probe | `crates/minter-core/src/api.rs` (`warm_auth`) | a wallet mints from an exit IP its OpenSea session was not issued to |
| `maxFeePerGas` floored to `baseFee + tip` | `crates/minter-core/src/gas.rs` (`floor_max_fee`) | nodes reject the tx (`max fee per gas less than block base fee`) and the mint is gone |
| Scatter fees resampled at T−5 s, not only at wait start | `crates/minter-core/src/scatter_mint.rs` | a long wait signs a fee that is already below the new base |
| Flip sell scoped to one collection slug | `crates/minter-core/src/os_flip.rs` (`accept_offers_for_collection`) | a dump mixes slugs into one collection offer |
| Flip approve **and** sell take the money-path slot | `src/commands/flip.rs` | a dump and a mint sign with one key concurrently and collide on the nonce; `lock_vault` reports "Locked" while a signer copy is live |
| Flip approve and sell both require the pinned Flip wallet | `src/commands/flip.rs` (`require_pinned_flip_wallet`) | an approve signs with the same key as a sell, so the pin is the only misclick protection either has |
| Collection-offer quote is per NFT (`price / consideration qty`) | `crates/minter-core/src/os_flip.rs` (`parse_collection_offer`) | a 20-NFT bid of 0.122 WETH is shown and sold as 0.122 each |
| Stables are not × ETH-USD | `crates/minter-core/src/os_flip.rs` (`token_usd_unit`) | 2.1 USDG is quoted as ~$4000 |
| OS Buy only from the pinned buyer | `src/commands/mint.rs` (`buy_os_listing`) | any unlocked wallet can spend |
| Flip sell only from the pinned Flip wallet | `src/commands/flip.rs` (`flip_sell`) | inventory on one vault and a dump from another |
| `SOLD` only on a real sale event with a price | `ui/app.js` (OS Buy stream) | a listing that left the top-50 poll is painted as sold at 0 |

## Where this deliberately differs from the desktop

| Desktop | Here | Why |
|---|---|---|
| `native_confirm` / `confirm_live_spend` (rfd) | `Ok(())` | No display server. SSH access to the host holding `keys.vault` *is* the authorization. The typed-`LIVE` ceremony is gone too — `live_confirm_required` returns `false` and `require_live_confirm` defaults off. Misclick protection is `dry_run` (default **on** for every fund-moving command, Flip included) and the pinned buyer / flip wallet, not a word to type |
| `play_first_confirm_beep` (user32/kernel32 FFI) | no-op; the browser beeps via WebAudio | The `print!("\x07")` fallback is dropped too — under systemd it writes a control byte into the journal |
| `open_folder` (explorer.exe / xdg-open) | no-op, still returns the path string | Headless. The path is what the operator needs for `scp` |
| typed import path | rejected (`allow_typed_paths = false`) | Upload is the only route in; also removes a file-existence oracle against the server |
| forced `QUIET=1` in `run()` | not ported | Core logs belong in the journal |
| `picked_files` cap 64 with `map.clear()` | 256, oldest evicted first | Over HTTP each upload is a separate request, so clear-on-overflow would silently invalidate a token just handed out |
| `windows_subsystem` attribute | not ported | Windows-only |
| command future tied to the connection | detached with `tokio::spawn` | axum cancels a dropped request; Tauri never did. Without this, closing the tab mid-mint aborts the run after some wallets have broadcast |
| — (impossible on the desktop) | run adoption in `app.js` (`mintRunWatch`), backed by the `mint_status` command | A browser client can outlive a run; a Tauri window cannot. A reloaded page asks the server what is running and takes the run over, instead of showing the task as idle with no Stop |
| `X-Minter` header required on all of `/api/*` | `/api/events` exempt | Browser `EventSource` cannot set request headers at all, so guarding it 403s the event stream and the UI silently degrades to "nothing until the run finishes". Safe: side-effect-free GET, cross-origin reads blocked by the absent CORS headers, and the `Host` check still stops rebinding |
| no marketplace pages | OS Buy + Flip Offer (`os_market`, `os_seaport`, `os_flip`) | Desktop has no listing stream or collection-offer dump. The OpenSea key lives in Settings and is never logged |
| CSP `img-src 'self' data:` | also `*.seadn.io`, `openseauserdata.com` and `static.opensea.io` | NFT thumbs on OS Buy / Flip; anything else remote stays blocked |
