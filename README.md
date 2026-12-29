<img src="docs/readme/minter-banner.svg" width="100%" alt="MINTER · Rust toolkit for OpenSea drops, with Windows desktop and Linux server editions">

MINTER is a Rust toolkit for minting OpenSea drops from many wallets at once. It ships as a Windows desktop app (Tauri 2) and as a headless Linux server with the same interface in your browser. Both are free, with no license keys and no telemetry.

[Server docs](server/README.md) · [Документация сервера](server/README.ru.md) · [Desktop docs](desktop/README.md) · [Запуск Desktop](desktop/ЗАПУСК.md) · [𝕏 @AndarkFomo](https://x.com/AndarkFomo)

<img src="docs/readme/minter-server-ui.png" width="100%" alt="MINTER server edition in a browser: Home page with vault status, launch cards for OpenSea, Scatter and Raw Mint, and the sidebar of mint, wallet and trading tools">

> [!WARNING]
> **Burner wallets only.** Do not load wallets that hold anything you cannot afford to lose.
> Live mints spend real gas and the mint price. OpenSea rate limits, RPC quality and phase timing are outside the app's control, and no mint is guaranteed.

## Editions

| | [Desktop](desktop/) | [Server](server/) |
| :--- | :--- | :--- |
| **Runs on** | Windows, as a local GUI app | Linux VPS, headless |
| **You use it through** | The app window | Your browser, over an SSH tunnel to `127.0.0.1:7777` |
| **Drop mints** | Multi-wallet tasks, phase-open sniper path, Raw Mint | The same, plus Scatter (many wallets, one clock) and Copy Mint |
| **Wallet tools** | Encrypted vault, per-wallet proxies, Disperse, Sweep ETH | The same vault, with proxies ranked by measured latency |
| **Trading** | Not included | OS Buy stream, Flip Offer, Market history in SQLite |
| **Scheduling** | Task queue | Task queue and a drop calendar with on-chain stage discovery |
| **Development** | Maintained | Actively developed |

The two trees share an origin (`crates/minter-core`) but are edited independently now, and the server copy is far ahead. [`server/PORTED_FROM.md`](server/PORTED_FROM.md) lists every money-path invariant the server edition protects.

## Quick start

**Desktop (Windows)**

```powershell
cd desktop
cargo build -p minter-desktop --release
# target/release/minter-desktop.exe
```

Then follow [`desktop/ЗАПУСК.md`](desktop/ЗАПУСК.md) or the full user guide in [`desktop/Public/ИНСТРУКЦИЯ.md`](desktop/Public/ИНСТРУКЦИЯ.md) (both in Russian).

**Server (Linux)**

```bash
cd server
cargo build --release
# run under minter-server.service, then from your own machine:
ssh -N -L 127.0.0.1:7777:127.0.0.1:7777 minter@your.server
# open http://127.0.0.1:7777 and unlock the vault
```

Build requirements, the systemd unit, the tunnel and Tailscale Serve are covered in [`server/README.md`](server/README.md) ([Русский](server/README.ru.md)).

## What is stored locally

Everything stays on the machine that runs MINTER. Nothing is sent to the author.

| Data | Where it lives |
| :--- | :--- |
| Private keys | `keys.vault`, encrypted with AES-256-GCM under a key derived from your password (PBKDF2-HMAC-SHA256). The password is never stored, and keys are decrypted only in memory. |
| OpenSea API keys, Discord webhook (Server) | `opensea_keys.vault` and `notify.vault`, encrypted |
| Settings, tasks, proxies | `config.json`, `tasks.json`, `proxies.txt` and related state files |
| Run output | `results/` (JSON/CSV exports) and `logs/` |
| Market history (Server) | `minter.db`, a local SQLite file |

Never share or commit `keys.vault`, `config.json`, `proxies.txt`, `results/` or `logs/`. Old copies and backups of them can still hold credentials.

## Operating limits

- **Success means an on-chain confirmation.** A sent transaction is not a mint until its block confirms.
- **The server has no second factor.** Anyone who can reach its port while the vault is unlocked can spend funds. It binds to loopback by default and refuses a non-loopback address unless `MINTER_TOKEN` is set; reach it only through a tunnel.
- **A restart locks the vault.** Unlocking is always interactive, and the server also locks itself after an idle period.
- **OS Buy and Flip Offer need your own OpenSea API key.** There is no anonymous fallback.
- **Gas spend is capped per wallet and per run**, as described below.

### OpenSea mint safety settings

The Desktop and Server legacy OpenSea mint workers stop after a mined
revert. A later launch is a new paid attempt. Simulation errors can be
retried before signing. A generic execution revert stops at attempt three
or earlier, including when previous attempts were network failures.

Server tasks saved before this update default to simulation. Edit a task
and explicitly enable **Skip simulation** to use fixed gas without an
estimate. A successful estimate does not guarantee a successful mint.
Desktop also has a global skip-preflight setting for fixed gas.

Set positive decimal wei values in the application process environment
before launch to change the execution gas ceilings.

| Variable | Default wei | Scope |
| --- | ---: | --- |
| MINTER_WALLET_GAS_WEI | 20000000000000000 | One wallet in one run |
| MINTER_RUN_GAS_WEI | 200000000000000000 | All wallets in one run |

These defaults correspond to 0.02 and 0.2 native tokens on 18-decimal
networks. Check the limits for the network and wallet count before launch.
The worker reserves gas limit times maximum fee before signing. Replacing
the same nonce reserves only the increase. Timeouts and rejected sends
retain their reservations until the run ends, so an otherwise affordable
mint may stop. The run log reports known reverted execution costs from
receipts with effectiveGasPrice and gasUsed. Missing data is reported
separately. Check receipts for final settlement.

These ceilings exclude mint price, L1 data surcharges, forwarding, and
other operations such as Scatter, Buy, raw mint, and sweeps. The separate
Server strategy engine retains its own caps.

### Windows Desktop migration

Back up the vault securely before upgrading. Unlock it under its owning
Windows account. The app restricts file permissions on vault access and
uses user-scoped DPAPI for the Alchemy key when saving Settings. Re-save
Settings once to migrate legacy plaintext configuration and remove the
Alchemy key from the legacy .env mirror. Keep the original API key in a
password manager. Another Windows profile may need to enter it again.
Old copies, backups, and custom RPC URLs may still contain credentials.
On non-Windows builds the config uses owner-only file permissions and
does not use DPAPI. Rebuild Desktop from source to apply these changes.

## Recent updates

<details>
<summary>Raw Mint, Copy Mint, OS Buy and wallet safety</summary>

- **Raw Mint (Desktop and Server):** Auto-detect the mint function, price and
  stages for supported SeaDrop, Thirdweb and generic mint contracts. Server
  ties detection to the active network, discards stale results when inputs or
  the network change, and uses only RPCs with the verified `chainId` for Raw
  Mint. Mint-site lookups block non-public IPs after DNS resolution and on
  redirects.
- **Copy Mint (Server):** Watch external wallets for supported public ERC-721
  mints. Dry run is the default; live mode requires a contract allowlist and
  explicit confirmation each time. The monitor catches up on blocks in order
  and skips wallets removed from the vault without using their mint attempts.
- **OS Buy (Server):** Purchase status is separate by network and collection,
  failures are scoped to individual orders, and confirmations are matched by
  network and transaction hash.
- **Wallet and transaction safety (Desktop):** Sweep ETH rejects the zero
  address, pins RPCs to the selected network by `chainId`, and asks you to
  confirm the network and recipient before sending. Dry run uses the same
  balance and gas checks as live, including an L1 fee reserve on supported
  OP Stack networks. Disperse accepts `0,5` and `0.5` and tracks the remaining
  balance across recipients in dry run. Raw Mint and Disperse coordinate live
  nonces per wallet and network. Probe RPC no longer restores deleted wallets
  and discards results if the RPC settings changed during the probe.
- **Security hardening:** See [OpenSea mint safety settings](#opensea-mint-safety-settings)
  and [Windows Desktop migration](#windows-desktop-migration) above.

</details>

## Author

[𝕏 @AndarkFomo](https://x.com/AndarkFomo) · [Telegram](https://t.me/grassfoundationn)

## License

MIT OR Apache-2.0
