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

## Shared DNA

`crates/minter-core` in both trees comes from the same origin; the server's copy
is far ahead and the fork is final — they are edited independently now. The
server edition documents every money-path invariant it protects in
[`server/PORTED_FROM.md`](server/PORTED_FROM.md).

## Author

[X @AndarkFomo](https://x.com/AndarkFomo) · [Telegram](https://t.me/grassfoundationn)

## License

MIT OR Apache-2.0
