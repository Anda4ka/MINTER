# minter-server

[English](README.md) · [Русский](README.ru.md)

Headless OpenSea minter. Runs on an Ubuntu server; you drive it from a browser on
your own machine through an SSH tunnel, using the **same UI** the MINTER desktop
app ships — bridged to HTTP by a shim that replaces `window.__TAURI__`.

## Status

Working end to end in a browser, on Linux, against a live drop.

| | |
|---|---|
| Command layer | all 65 desktop commands ported and routed, plus the OS Buy stream, Flip Offer and Market (SQLite history) commands this tree adds |
| Rust tests | 638 passing — `cargo test --workspace` (495 from `minter-core`, 143 here incl. market DB, gap detection, aggregation, retention and integration suites) |
| Shim contract | 20 passing, no server needed — `node tests/shim_contract.mjs`; +2 live checks against a running server with `LIVE=1` |
| Chart ingest | `node tests/chart_ingest.mjs` — drives the real `ui/os-terminal-chart.js` data path |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` clean |
| HTTP surface | verified with curl: dispatch, envelopes, CSP, `Host` check, `X-Minter` check, non-loopback refusal, upload + token resolution, typed-path refusal, SSE headers + keepalive |
| Browser, operator-driven | verified — see below |
| Linux build | verified — no OpenSSL, no GUI libraries |
| **Live mint** | **confirmed on chain** — xcopunks `SIGNED_PRESALE#2`, chainId 4663, 14 Aug 2026 |

Exercised by an operator against a real vault (206 wallets) and a real
collection: page load and the shim, unlock, wallet import from a file, WL check
with rows streaming in live, settings save surviving a reload, mint task creation
and persistence, phase resolution and the barrier (`Phase opens in 18h…`), live
`mint-event` rows, Stop, the balance filter, idle auto-lock, and a run surviving
a tab close.

Note `--workspace`: this tree's root is itself a package, so a bare `cargo test`
skips `minter-core` and its 495 tests.

## What is left

Roughly in the order that de-risks the most:

- [ ] **Deploy under systemd** with [the unit](minter-server.service) —
      confirm `WorkingDirectory` puts `keys.vault` and `results/` where you
      expect, that `/run/minter/uploads` is tmpfs and gets wiped on stop, and
      that files land 0600.
- [ ] **Reattaching to a run in a real browser.** Start a mint, reload the page,
      expect the task card to come back as *running* with a working Stop, and
      new rows to keep arriving. `app.js` asks the server (`mint_status`) and
      adopts the run; there is no automated test for it, so it needs one human
      look.
- [ ] **SSE reconnect.** Drop the tunnel mid-run and restore it; rows should
      resume without a gap (`Last-Event-ID` replay, 512-frame buffer).
- [ ] **A live mint at scale.** One wallet has minted for real; the 206-wallet
      path is still unproven, and that is where proxy load and OpenSea's own
      rate limits will show up.

`tests/shim_contract.mjs` loads `assets/tauri-shim.js` into a stub DOM and drives
it: the three globals `app.js` destructures, camelCase
arguments, error unwrapping, both picker-dismissal paths, the
pick → upload → token → `read_text_file` round trip, and event delivery
including malformed frames and throwing listeners. The unit section runs
standalone; the live checks opt in with `LIVE=1`:

```bash
node tests/shim_contract.mjs                                    # units, no server needed
BASE=http://127.0.0.1:7777 LIVE=1 node tests/shim_contract.mjs  # + live checks
node tests/chart_ingest.mjs                                     # chart data path
```

That covers the shim's logic, but **not** the browser itself — script ordering,
the real `EventSource`, and CSP enforcement still need one manual look. See
[Manual verification](#manual-verification).

> **Security posture.** Anyone who can reach this port while the vault is unlocked can
> spend funds. There is no second factor: the native OS confirmation dialog that guards
> spends on the desktop has no headless equivalent, and by design it is not replaced.
> SSH access to the host holding `keys.vault` *is* the authorization boundary. Bind to
> loopback and reach it only through a tunnel (or Tailscale Serve on the same
> loopback — same boundary, tailnet membership instead of a shell).

## Relationship to MINTER

This started as a copy of the MINTER desktop app — `minter-core`, the UI, and a
hand-port of the Tauri command layer. **That fork is now final, in both
directions:** development happens here, desktop fixes do not arrive on their
own, and nothing here goes back. Everything in this tree, core included, is
ours to edit. The desktop itself lives on in [`../desktop`](../desktop).

The UI is embedded at compile time with `include_dir!`; the shim `<script>` tag is
spliced into the served copy of `index.html` at startup, never written to disk.

[PORTED_FROM.md](PORTED_FROM.md) has the provenance, the money-path invariants
that must not be broken, and what diverges from the desktop on purpose.

## What this build adds

Beyond serving the desktop UI, this tree now carries features the desktop does
not have. They came out of running real drops:

- **Proxies ranked by measured speed.** The latency check records each proxy's
  timing; warm auth then puts *that run's* wallets on the fastest of them and
  writes the assignment down. Deciding at authentication time is the point: a
  wallet mints from the exit IP its OpenSea session was issued to, and a run of
  six out of two hundred wallets gets the six fastest proxies rather than
  whatever its file positions pointed at.
- **Calldata pre-fetch that survives the phase barrier.** The request launched
  before the open is handed to the mint worker over a channel instead of being
  aborted and started again — see [PORTED_FROM.md](PORTED_FROM.md) for the
  invariants around it.
- **Funding a card.** A wallet card has a *Fund wallets* button that opens
  Disperse with its wallets already ticked, and the source wallet can be pinned
  so it is not hunted for among hundreds every time.
- **Sessions refreshed before the phase opens.** A task scheduled hours out
  authenticated once, at the start; the token could be dead by the time it
  mattered, and the pre-fetch cannot re-authenticate — it can only spin on 401s
  until it gives up. Stale sessions are now re-issued shortly before the open,
  through the proxy each wallet was assigned.
- **Disperse in one transaction.** Optional: pay every recipient through
  disperse.app's contract in a single transaction instead of one each. The
  contract's bytecode is pinned in the source and verified on chain before every
  send; where a network has no Disperse, one can be deployed from the UI and is
  then remembered for that chain. On 84 already-funded wallets this measured
  873 658 gas against 1 764 000 for separate sends — but funding *never-used*
  addresses costs more this way, because paying a fresh account from inside a
  contract is charged 25 000 gas that a plain transaction is not.
- **OS Buy stream.** A dedicated page that polls OpenSea listings about every
  2 s, shows sales and offers in the activity column, and buys only from the
  pinned buyer wallet. See [OS Buy and Flip Offer](#os-buy-and-flip-offer).
- **Flip Offer.** After a mint, dump NFTs into that collection's bid — one
  slug at a time, one Seaport approve per contract, click the tokens you want.
  Collection-offer prices are per NFT, and USDG is not multiplied by ETH-USD.
- **Scatter fees resampled before fire.** Waiting from task start to T0 with a
  stale `maxFeePerGas` loses the mint when base fee rises. Fees are sampled
  again at T−5 s, and `maxFeePerGas` is never signed below `baseFee + tip`.
- **MARKET + OS BUY split, with local SQLite history.** The trading terminal
  became **Market** — a persistent analytics terminal (chart, floor, sales
  scatter with execution-side semantics, candles, volume, listings/RSI panes,
  Orders/Depth/Off liquidity profile, live activity) fed from a local
  `minter.db` that lives **next to the binary**. **OS Buy** is now a separate
  execution terminal: book table, collection/trait offers, my bids, traits
  sidebar, rules and a redesigned Sniper panel (`START/STOP SNIPER`, states
  OFF/READY/RUNNING/MATCHED/BUYING/PAUSED). Both pages share one collection —
  open fooms in Market, switch to OS Buy, the book is already on it. See
  [Market: local history](#market-local-history).

## Market: local history

`minter-server` opens `minter.db` (SQLite, WAL) **in the executable's
directory** — `E:\Bot\zaebalsa\minter-server.exe` and `E:\Bot\zaebalsa\minter.db`
— regardless of the working directory it was launched from. `MINTER_DB_PATH`
overrides it (tests, deployments). A corrupt DB is renamed to
`minter.db.corrupt-<ts>` and recreated; user history is never deleted silently.

Schema (migrations via `PRAGMA user_version`, v3): `collections`,
`market_events` (raw normalized events stored **once**, deterministic
`event_key` UNIQUE — replays and reconnect overlaps insert nothing),
`floor_points` (per-timestamp, per-source), `listing_snapshots` (only when the
count changes or every ≥30 s), `offer_snapshots`, `sync_state` (per stream:
events/floor/offers/orderbook/listings), `coverage_marks` (hourly buckets of
covered history). Retention prunes raw data older than
**180 days** at startup and then at most once per 24 h — never on the poll
path.

A background sync daemon tracks the collection the UI is looking at. It keeps
live streams fresh (events ~15 s, offers ~30 s, cheapest-listings page ~45 s,
stats + authoritative floor series ~60 s), repairs **offline gaps** through the
`sync_state` coverage horizon with a 2-minute overlap, and backfills history
**newest-first, 24 h before older data, 7 days maximum** — one bounded fetch
per tick, always through the shared OpenSea 429 gate, and it stands down
entirely while a buy is in flight. Historical listed counts are **not**
reconstructed — a snapshot series accrues from first observation (no fake
data). The daemon pauses network work whenever the buy semaphore is occupied,
so backfill can never starve a purchase.

The UI asks one command, `market_chart_data` (`slug`, `timeframe`, independent
`after` / `afterFloor` cursors for incremental merges): collection info, floor
history, candles, sale points (with execution `side` + rolling-median outlier
flags), derived Mid series, RSI(14), listings/offer history, the current
aggregated order book (asks red / bids green, with cumulative depth), recent
activity and coverage/sync metadata. Opening a collection also calls
`market_watch`, which hands the slug to the sync daemon. Timeframes
(1m/5m/15m/1h/1d) are pure bucket sizes over the same raw data — switching
never re-fetches history. The chart's autoscale pool excludes strong outliers
and can never go below zero.

## OS Buy and Flip Offer

Both pages need an **OpenSea API key** in Settings (Connection). It is stored
encrypted in `opensea_keys.vault` (never in `config.json`, never logged); a
legacy plaintext key in `config.json` is migrated into the vault on first
use, and an empty field on save keeps the existing value. Robinhood (4663)
is the chain these pages talk to;
Ink (57073) is also supported end-to-end — pick it in the chain select.

Supported chains (chainId): Ethereum 1, Base 8453, Polygon 137, Arbitrum
42161/42170, Optimism 10, Zora 7777777, Avalanche 43114, BSC 56, Blast 81457,
Shape 360, ApeChain 33139, Monad 143, MegaETH 4326, Robinhood 4663, Ink 57073, Arc 5042.

The key is required. OpenSea's marketplace API rejects anonymous calls; there is
no scrape fallback.

### OS Buy

Pin one vault wallet with ★. That address is the only one allowed to buy —
`buy_os_listing` refuses any other. Change clears the pin.

- Enter the collection slug and a max ETH, then Scan. Live keeps the book
  fresh (~2 s) while the page is open.
- The board is the cheapest listings. `NEW` / `CHG` mark a listing that just
  appeared or moved; `SOLD` is only a real sale event with a price, never a
  row that dropped out of the top 50.
- Activity is sales and offers. Transfers and listing spam stay out.
- Rarity (OpenRarity, when OS has scored the token) is shown on both columns.
  A rare sitting at or within 20 % of floor is tagged `FL+20`, rises, glows,
  and beeps.
- Buy sends OpenSea `listings/fulfillment_data` through Seaport 1.6. The
  fulfiller is the pinned buyer. MintBusyGuard still holds: one money path at
  a time.

NFT thumbs load from `*.seadn.io` / `openseauserdata.com` / `static.opensea.io`;
the CSP `img-src` allows those hosts and nothing else remote.

### Flip Offer

Pin a Flip wallet ★. Sell is refused unless the request is that address.

- Refresh NFTs loads the pinned wallet's inventory, grouped by collection
  slug. Pick **one** collection. A sell with an empty slug is refused so a
  dump cannot mix collections into one offer.
- The quote is the best **collection-wide** bid (no trait offers). OpenSea's
  `price` is the whole order; the UI shows **per NFT** (`price / consideration
  qty`). Remaining is how many fills are left on that order.
- Dollars: ETH / WETH × spot ETH-USD (Coinbase, then Binance). USDG, USDC,
  USDT and other `USD*` stables stay ≈ $1. A 2.1 USDG bid for 21 NFTs is
  0.10 USDG ≈ $0.10 each, not $3999.
- Click NFT cards to pick which tokens to sell. `qty` is a shortcut for the
  first N (sorted by token id). Sell does not silently take "whatever is
  first" if nothing is selected.
- Approve once sets `setApprovalForAll` on the Seaport conduit for that NFT
  contract. After that, Sell accepts the collection offer for the selected
  ids.

`wallet_meta.json` remembers three pins: the Disperse funding wallet, the OS
Buy buyer, and the Flip wallet.

## Where to run it

The mint's clock is round trips to OpenSea, not CPU. The project moved from an
Asian box to a US one on 15 Aug 2026; the same three checks on both:

| leg | Asia | US | what it means |
|---|---|---|---|
| trivial query to `gql.opensea.io` | 750–840 ms | **41 ms** | the number that decides everything. Eighteen times closer |
| TLS handshake to the edge | 23 ms | 41 ms | a Cloudflare edge is next door in both places — and says nothing about where the answer comes from |
| TCP to the proxies | 169–259 ms | ~70 ms | paid on top, on every connection that is not already warm |
| direct request to `opensea.io` | HTTP 403 | **HTTP 200** | not a universal rule — see below |

Those 750 ms were why a SIWE handshake cost 2.1–2.9 s: it is two or three round
trips. On the US box the same handshake is a fraction of that.

**Proxies are not always about access.** The Asian IP was refused by Cloudflare
in 30 ms, so proxies were the only way in. The US box is served normally, which
leaves proxies doing the other job they were always doing: spreading wallets
across IPs so a fleet does not trip a per-IP rate limit. With a handful of
wallets, running without them is now worth measuring rather than assuming.

Do not read 41 ms as the cost of fetching calldata. That query is authenticated
and uncacheable, so it reaches the origin; the trivial one may not. What the
number does say is that every round trip on this path now costs tens of
milliseconds instead of hundreds.

Before moving anything, measure the candidate — [`tools/vps-check.sh`](tools/vps-check.sh)
runs the three checks above and prints a verdict against the current box:

```bash
scp tools/vps-check.sh candidate:~/ && ssh candidate './vps-check.sh 1.2.3.4:6789 5.6.7.8:5000'
```

It needs only bash and curl, and never reads proxy credentials — a TCP connect
is timed with host and port alone.

What no server will fix: OpenSea's own work generating the signed calldata,
measured at about six seconds on a live open.

## Building

Build on the server; cross-compiling from Windows needs a glibc sysroot and a C toolchain
for `aws-lc-rs`, which is not worth the setup for occasional builds.

```bash
sudo apt update
sudo apt install -y build-essential pkg-config cmake perl git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y   # needs 1.85+ (edition 2024)

# NOT needed: libwebkit2gtk-4.1-dev, libgtk-3-dev, libsoup-3.0-dev, libssl-dev.
# minter-server depends on neither Tauri nor OpenSSL. Verify from the tree root:
cargo tree | grep -iE 'tauri|rfd|gtk|webkit|soup|native-tls' || echo clean

cargo build --release -j 2       # -j 2 on a 7 GB box; the default OOMs
```

Nothing else needs to be on the box — no MINTER checkout, no Node (that is only
for the JS contract tests, `tests/shim_contract.mjs` and
`tests/chart_ingest.mjs`), no GUI libraries, no OpenSSL. TLS is rustls only;
confirm with `ldd target/release/minter-server | grep -i ssl` finding nothing.

## Running

```
MINTER_BIND=127.0.0.1:7777      # default; refuses to start on a non-loopback bind
                                #   unless MINTER_TOKEN is also set
MINTER_UPLOAD_DIR=/run/minter/uploads
MINTER_TOKEN=...                # optional shared secret; then open /?t=<token> once
MINTER_ALLOWED_HOSTS=host:port  # entries MUST be host:port (the Host header
                                #   carries the port); required behind Tailscale Serve
MINTER_UI_DIR=...               # optional, serve the UI from disk instead of the embedded copy
QUIET=1 / DEBUG=1               # passed through to minter-core
```

All data files are **relative to the working directory**: `keys.vault`, `config.json`,
`.env`, `proxies.txt`, `auth_cache.bin`, `wallet_meta.json`, `tasks.json`,
`scatter_tasks.json`, `runs_history.json`, `proxy_latency.json`,
`disperse_contracts.json`, `calendar_feed.json`, `results/`, `logs/` — plus the
encrypted stores the Settings pages create: `opensea_keys.vault` (OpenSea API
keys) and `notify.vault` (Discord webhook). The one deliberate exception is
`minter.db`, which lives next to the executable; the unit pins it back with
`MINTER_DB_PATH` — see [minter-server.service](minter-server.service). The
cwd-relative layout is deliberate and matches `minter_core::export`, which
writes to a bare `results/`. Set `WorkingDirectory` in the unit file
accordingly — see [minter-server.service](minter-server.service).

The vault password is **never** stored: unlock is interactive in the browser and the keys
live only in RAM. A restart always drops back to the locked state.

### Deploying

Copy this one directory over, build it there, and point the unit at a data
directory:

```
/srv/minter/            minter:minter 0700   <- WorkingDirectory, and the data dir
  src/                  <- this directory, copied
  bin/minter-server     <- from src/target/release/
  keys.vault  opensea_keys.vault  notify.vault   0600
  config.json           0600   Alchemy key and proxy creds in cleartext; OpenSea
                               API keys live encrypted in opensea_keys.vault
  minter.db                    MARKET history — the unit pins MINTER_DB_PATH here
  .env  proxies.txt  auth_cache.bin  wallet_meta.json  tasks.json  runs_history.json
  results/  logs/       0700
/run/minter/uploads/    tmpfs 0700, created and wiped by systemd
```

```bash
# From inside server/. --exclude-from=.gitignore is what keeps operator data
# out of the copy: keys.vault, config.json, .env, proxies.txt, wallet_meta.json,
# tasks.json, runs_history.json, results/ and logs/ are all listed there, and
# they belong in /srv/minter/ — the WorkingDirectory — never in src/.
rsync -a --exclude-from=.gitignore --exclude .git \
      ./ minter@your.server:/srv/minter/src/
ssh minter@your.server 'cd /srv/minter/src && cargo build --release &&
                        install -m750 target/release/minter-server /srv/minter/bin/'
sudo cp /srv/minter/src/minter-server.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now minter-server
```

The unit file is `minter-server.service`, so the service is **`minter-server`** —
`systemctl status minter-server`, `journalctl -u minter-server -f`.

Move the operator data over separately, into the working directory rather than
the source copy, and only over a channel you would trust with a private key:

```bash
scp keys.vault opensea_keys.vault notify.vault config.json .env proxies.txt \
    minter@your.server:/srv/minter/
ssh minter@your.server 'chmod 600 /srv/minter/keys.vault /srv/minter/opensea_keys.vault
                        /srv/minter/notify.vault /srv/minter/config.json
                        /srv/minter/.env /srv/minter/proxies.txt'
```

Uploads must land on tmpfs: unlike the desktop, which reads the operator's own file
in place, an upload puts cleartext private keys on the server's disk until the vault
is locked. `RuntimeDirectory=minter` in the unit gives `/run/minter` and removes it
on stop.

### Tunnel

From a laptop, SSH is still the local path:

```bash
ssh -N -T -o ExitOnForwardFailure=yes \
    -o ServerAliveInterval=30 -o ServerAliveCountMax=6 \
    -L 127.0.0.1:7777:127.0.0.1:7777 minter@your.server
# then open http://127.0.0.1:7777
```

`ServerAliveInterval` matters: the event stream is long-lived and a mint request can stay
open for minutes. `http://127.0.0.1` counts as a browser secure context, so no TLS is
needed for WebAudio and the rest of the shim.

**From a phone** use Tailscale Serve, not a public bind. The process stays on
loopback; only the tailnet sees it, over HTTPS. The same loopback-only rule
applies: `tailscale serve` proxies to `127.0.0.1:7777` from the same host, so
add the tailnet hostname with its port (`host:port`) to `MINTER_ALLOWED_HOSTS`.
Never `tailscale funnel`.

Dropping the tunnel or the Tailscale link does **not** abort a running mint —
command work is detached from the connection. It does stop the UI's activity
heartbeat, so the idle-lock timer will eventually fire; the watchdog refuses to
lock while a run is in flight.

## Known limitations

**A reopened page shows a running mint as *ready*.** Close the tab mid-mint,
reopen it, and the task card offers **Start** even though the run is alive on the
server. This is new territory: a Tauri window cannot outlive its run, so the UI
was never written for it.

The run itself is unaffected — it keeps going, keeps emitting events, and still
exports to `results/`. (Verified: the mint log keeps ticking and `mint_running`
stays `true` across a tab close.) And `app.js` renders no Stop button in that
state, so the operator was left with a mint they could not cancel from the UI.

`app.js` now asks the server instead of assuming. `run_mint` carries the task id,
`mint_status` hands it back, and a page that finds a run in flight it did not
start **adopts** it: the task card returns to *running*, Stop works, and the
event stream is re-attached. When the run ends, the card is released and the log
says where the summary went — that outcome belongs to the request that started
the run, which no longer has a page listening. Rows from before the reload are
not replayed; the run's log file has the full trail.

What was never at risk:

- Pressing **Start** is refused by the busy guard — one money path at a time,
  process-wide. It cannot launch a second run.
- The idle-lock watchdog deliberately refuses to lock the vault while a run is in
  flight, so a long phase wait does not have its keys pulled out from under it.

A run with no task card behind it — a raw mint, or a task deleted meanwhile —
adopts as Stop-only: the log says so, and the button works.

## Manual verification

The automated suites cover the server and the shim's logic. These are the checks
that need a human, in order of what they would catch.

**1. The page (5 minutes, any machine).** Start the server and open it in a
browser — no tunnel needed locally.

```bash
cargo run --release                  # from the tree root; http://127.0.0.1:7777
```

**Use `--release`.** The vault is PBKDF2-HMAC-SHA256 at 600k iterations; in a
debug build one unlock or key import takes **~20 seconds** (measured), which
looks like a hang. The binary prints a warning when built without optimization.

With devtools open (F12):

- The **Console must be empty**. `window.__TAURI__ is undefined` means the shim
  tag was not injected or did not parse; a CSP violation means the header and
  the page disagree.
- The **status strip** must fill in ("No vault" / "Locked", wallet count, RPC).
  If it renders blanks, `UiStatus` field casing has drifted — `app.js` reads
  `s.vault_label`, not `s.vaultLabel`.
- The **Network tab** should show `POST /api/get_status` repeating, and one
  `GET /api/events` that stays open (pending) rather than completing.
- Click through the pages (Tasks, Scatter, OS Buy, Flip Offer, Raw Mint,
  Wallets, Settings, …). Unimplemented commands would surface as toasts; there
  should be none.
- On Wallets, use the key-file picker: the browser's own file dialog opens, and
  the import field fills with the filename you chose.

**2. The Linux build.** Follow [Building](#building) on the target box. The
build itself is the test; `ldd` on the binary should find no OpenSSL.

**3. A live drop.** Copy `keys.vault` over, unlock in the browser, and run a
**dry-run** mint first:

- rows appear in the task table *as they happen* (that is the event stream —
  if they only appear at the end, SSE is not reaching the page)
- Stop actually stops it
- kill the SSH tunnel mid-run, reconnect: the run finished on its own and
  `results/` holds the export
- close the tab, wait out `idle_lock_minutes`, and confirm
  `journalctl -u minter-server` logs the auto-lock

**4. OS Buy (needs an OpenSea API key in Settings).** Pin a buyer ★. Scan a
live Robinhood slug. The board must fill; Live should tick without the page
going idle. A sale in the activity column is a real `SALE` with a price, not
a listing that left the top 50. A buy from an unpinned wallet must be
refused.

**5. Flip Offer.** Pin a Flip wallet ★, Refresh NFTs, pick one collection.
The offer line is **per NFT** in the bid token (WETH or USDG), and the dollar
quote for USDG is about $1 per token, not × ETH. Clicking a card selects
that token; Sell without a selection is refused. Approve once, then a dry
look at the confirm dialog should list the token ids you clicked.
