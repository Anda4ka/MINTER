# MINTER

OpenSea drop minter. Two editions, one codebase family — both free, no license keys, no telemetry.

| Edition | What it is | Where |
|---|---|---|
| **Desktop** | Windows GUI (Tauri 2). Runs fully offline on your machine. | [`desktop/`](desktop/) |
| **Server** | Headless Linux build with the same UI served over HTTP, plus OS Buy, Flip, Market, Calendar, Scatter and more. Runs on a VPS, driven from your browser through an SSH tunnel. | [`server/`](server/) |

> **Burner wallets only.** Do not use main wallets with real holdings.
> Live mints spend real gas and mint price. OpenSea rate limits, RPC quality
> and phase timing are outside the app's control. No mint guarantee.

## Desktop

Local Windows app for OpenSea drop mints: multi-wallet sniper with an encrypted
vault, per-wallet proxies, task queue and a phase-open sniper path.

- Build: `cargo build -p minter-desktop --release` → `target/release/minter-desktop.exe`
- Guide (Russian): [`desktop/ЗАПУСК.md`](desktop/ЗАПУСК.md), [`desktop/Public/ИНСТРУКЦИЯ.md`](desktop/Public/ИНСТРУКЦИЯ.md)

## Server

The actively developed edition. Started as a headless front-end for the desktop
app and went far past it: the desktop UI served over HTTP with the `__TAURI__`
bridge shimmed to `fetch`, plus everything that only makes sense on a server —
proxies ranked by measured latency, Scatter (many wallets, one clock), OS Buy
stream, collection-offer dumps with a pinned Flip wallet, MARKET history in
SQLite, and a drop calendar with on-chain stage discovery.

- Full docs: [`server/README.md`](server/README.md) · [Русский](server/README.ru.md)
- Quick start: build, run under [`server/minter-server.service`](server/minter-server.service), SSH-tunnel to `127.0.0.1:7777`, unlock the vault in the browser.

## Recent updates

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
  and [Windows Desktop migration](#windows-desktop-migration) below.

## Shared DNA

`crates/minter-core` in both trees comes from the same origin; the server's copy
is far ahead and the fork is final — they are edited independently now. The
server edition documents every money-path invariant it protects in
[`server/PORTED_FROM.md`](server/PORTED_FROM.md).

## Author

[X @AndarkFomo](https://x.com/AndarkFomo) · [Telegram](https://t.me/grassfoundationn)

## License

MIT OR Apache-2.0

## OpenSea mint safety settings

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
