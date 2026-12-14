# MNTD port — Phase 0 inventory

Дата: 2026-09-27. Фактический checkout: `main` @ `f1b7d85a230520a975728e5b619f6305bd49`
(совпадает с ориентиром промта). Working tree чистый, кроме неотслеживаемого
самого файла промта. Чужих незакоммиченных изменений нет.

Решения заказчика по scope (зафиксированы до начала работ):

- Эта сессия: **фазы 0–2** промта (inventory → strategy engine → стратегии).
- **Адаптеры платформ (Art Blocks, Blever, Free.xyz, GenesisPad, Transient Labs
  и др.) — пропущены**: нет captures/fixtures, fixture-first нарушать нельзя.
- **Dry-run дефолты сохраняем как есть** (см. расхождение R1 ниже): текущие
  safe-дефолты (raw/sweep/forward по умолчанию dry) не ослабляются.

## Baseline checks (до первой правки)

| Проверка | Результат | Примечание |
|---|---|---|
| `cargo fmt --check` | exit 1 | **Pre-existing**: diff в `crates/minter-license/src/client.rs` (форматирование). Не трогаем: промт запрещает смешивать format-whole-codebase с функциональным diff. Новый код пишем fmt-clean. |
| `cargo check --workspace` | exit 0 | |
| `cargo test --workspace` | exit 0 | 504 passed / 0 failed: 372 (minter-core) + 31 (minter-license) + 101 (bin minter-server). |
| `cargo clippy --workspace -- -D warnings` | exit 0 | |
| `node tests/chart_ingest.mjs` | 7/7 | Node v22.14.0 (системный Node 12 не поддерживает optional chaining — тесты требуют Node ≥ 18). |
| `node tests/shim_contract.mjs` | 16/16 | Node v22.14.0 + внешний XHR-polyfill (`/tmp/opencode/xhr-polyfill.js`, вне репо: в Node нет глобального `XMLHttpRequest`, который использует `assets/tauri-shim.js:57`). Сервер поднят изолированно: `MINTER_BIND=127.0.0.1:7791 MINTER_UPLOAD_DIR=…/uploads ./target/debug/minter-server` с cwd вне репо. Production vault/config не используются. |

Команда shim-проверки (воспроизводимая):

```bash
MINTER_BIND=127.0.0.1:7791 MINTER_UPLOAD_DIR=/tmp/opencode/minter-test/uploads \
  target/debug/minter-server &   # cwd = /tmp/opencode/minter-test
BASE=http://127.0.0.1:7791 node --require /tmp/opencode/xhr-polyfill.js tests/shim_contract.mjs
```

## Матрица feature → status → evidence → gap

| Функция | Status | Evidence (file:symbol) | Gap |
|---|---|---|---|
| OpenSea SeaDrop mint, SIWE, eligibility, phases, calldata | Есть | `mint.rs::run_opensea_mint` (mint.rs:3406); `opensea.rs`; `auth_cache.rs`; `batch.rs` (eligibility) | — |
| OpenSea listings/Buy/offers/Flip, market terminal | Есть | `os_market.rs`, `os_seaport.rs`, `os_flip.rs` | — |
| Scatter public mint | Есть | `scatter.rs`, `scatter_mint.rs` (T-5s resample: scatter_mint.rs:604,784) | — |
| Raw mint/sniper, ABI discovery, per-wallet params | Есть | `raw_mint.rs:33` (`wallet_params`), `:37` (`normalize_wallet_params`), `:60` (`params_for_wallet`); `raw_sniper.rs:632` (`run_raw_sniper`); `abi.rs` | `PREP_LEAD_SECS` захардкожен (raw_sniper.rs:34) → станет `Scheduled.pre_sign_lead_sec` |
| Scheduled / pre-sign | Частично | `mint.rs` at_time-ветка (mint.rs:3568, 3957+); raw_sniper pre-sign/clock-fire | Общего engine нет → фаза 1–2 |
| Multi-RPC fanout | Есть | `rpc.rs:757` (`send_raw_transaction_until`), `:805` (`send_raw_transaction_report`, JoinSet fanout: rpc.rs:823), `wait_for_any_receipt` (rpc.rs:1008) | cross-path contract tests → фаза 2 |
| Flashbots | Частично | `flashbots.rs:94` (mainnet gate), `:204` (`eth_callBundle`), `:225` (`eth_sendBundle`) | Не единая стратегия → фаза 2 |
| Universal simulate-first | Частично | `MintOptions.skip_preflight` (api.rs:3378); локальные probe-ветки mint.rs | Нет общей `SimulationPolicy` → фаза 2 |
| Controlled spam loop | Нет | — | caps/budget/nonce policy → фаза 2 |
| Custom decode/adapt + Thirdweb | Частично | `abi.rs` (discovery), `raw_mint.rs` (per-wallet params) | replay/adapt + Thirdweb detect — фаза 3 (вне сессии) |
| Native balance, ETH Disperse/Sweep, NFT Sweep/Forward | Есть | `api.rs`, `sweep.rs`, `disperse.rs:265`, `disperse_contract.rs:374`, `forward.rs` | — |
| ERC-20/721/1155 checkers; token/NFT distribute/consolidate | Нет | — | фаза 3 (вне сессии) |
| Self-send 0 ETH | Нет | — | фаза 3 (вне сессии) |
| Discord per-tx webhook | Нет | `telegram.rs` (существует, kind_enabled: telegram.rs:192) | общий NotificationSink — позже |
| Captcha provider fallback | Нет | — | вне сессии, abstraction only |
| OpenSea instant/free-key pool | Нет | — | фаза 4 (вне сессии) |
| Platform adapters (Art Blocks и др.) | Нет | подтверждены только OpenSea/Scatter | **пропущено по решению заказчика** |
| Dry-run прокидка флага | **Есть** | см. R1 ниже | тесты «true не доходит до send» + per-run чекбоксы + docs |

## Контрольные факты промта — сверка с HEAD

Все подтверждены, кроме R1:

- `rpc.rs::send_raw_transaction_report` — параллельный fanout через JoinSet — **да** (rpc.rs:805,823).
- `send_raw_transaction_until` — bounded waves, `already known`/`nonce too low` → receipt reconciliation по локальному hash — **да** (rpc.rs:757).
- `MintOptions` в `api.rs` (api.rs:3365, поле `dry_run`: api.rs:3368), раннер `mint.rs::run_opensea_mint` — **да**.
- `raw_mint.rs`: `wallet_params`/`normalize_wallet_params`/`params_for_wallet` — **да**.
- `raw_sniper.rs::run_raw_sniper` pre-sign/clock-fire, `PREP_LEAD_SECS` захардкожен — **да** (raw_sniper.rs:34).
- `flashbots.rs`: mainnet gate + `eth_callBundle` + `eth_sendBundle` — **да**.
- Отдельных реализаций self-send, Discord webhook, controlled spam, decode/adapt, proxy checker, OpenSea key pool — **не найдено** (подтверждено).

### R1 — расхождение: dry-run НЕ захардкожен в false

Промт (и его «контрольные факты») утверждает: production-команды
Mint/Raw/Sweep/Forward хардкодят `dry_run: false` (`commands/mint.rs:53,238`).
Фактический HEAD `f1b7d85` это опровергает:

- `src/commands/mint.rs:22` — `input.dry_run.unwrap_or(session.dry_run)`;
- `src/commands/raw.rs:19,69` — `input.dry_run.unwrap_or(true)`;
- `src/commands/funds.rs:17,45,106` — `unwrap_or(true)` (sweep/forward/disperse-пути), `:75` — `unwrap_or(false)` (wallet_balances-читалка);
- DTO: `src/dto.rs` — `dry_run: Option<bool>` во всех run-инпутах;
- session-тоггл: `commands/settings.rs:214` (`set_dry_run`), чекбокс `set-dry` в `ui/index.html:1645`;
- live-confirm gate: `src/host.rs:50`.

Вывод: задача «прокинуть флаг» уже выполнена в HEAD, причём безопаснее промта
(raw/sweep/forward по умолчанию dry). По решению заказчика дефолты сохраняются;
добавляются только недостающие тесты и документация. Промт сам предупреждает,
что его аудит мог видеть снимок с незакоммиченными удалениями dry-run, и не
является source of truth.

## Границы этой сессии

- In-scope: strategy types + caps + ledger + event bus (фаза 1), engine с
  standard/simulate + monitor + spam + scheduled + Flashbots-стратегией поверх
  существующих rpc.rs/flashbots.rs primitives (фаза 2), parity/contract тесты,
  dry-run тесты, документация.
- Out-of-scope: wallet tools (checkers/self-send/distribute), Custom Contract
  decode/adapt, Thirdweb, OpenSea key service, адаптеры платформ, Discord sink,
  captcha. UI-интеграция strategies — минимальная (engine подключается за
  feature-флагом, production-пути не переводятся на engine до parity-приёмки).

## Дополнение после фаз 1–2 (та же сессия)

- Фазы 1–2 реализованы: `crates/minter-core/src/strategy/`
  (types/budget/events/engine/bundle), commit `03c6c78`.
- Dry-run (решение R1 «сохранить safe-дефолты»): добавлен per-run чекбокс
  «Dry run (next start)» для задач OpenSea/Scatter (раньше карточка шлёт
  захардкоженный `dryRun:false`), тесты-гейты
  `dry_run_gates.rs` (dry → 0 send; LIVE → broadcast+receipt), раздел в
  README.ru.md и правка deploy/FUNCTIONS.ru.md. Дефолты не тронуты:
  raw/sweep/forward/disperse по умолчанию dry, задачи — LIVE по умолчанию.

## Дополнение после фаз 2.5–6 (сессия 3)

Baseline сессии: `main @ 54f8f30`, baseline gates: cargo test 554/0,
clippy clean, fmt — pre-existing diff только в чужих файлах (при местном
toolchain `cargo fmt --check` показывает 170 pre-existing hunks в 33 чужих
файлах — репозиторий форматировался другой версией rustfmt; новые файлы
сессии fmt-clean).

Коммиты: `91d3c59` wiring → `6cbf931` parity-тесты → `fab7649` decode/adapt
→ `60fccb1` wallet tools → `9105bcd` thirdweb fixture-gate → `2c1392b`
os-keys → `5f3975b` os-router → `d4589ee` notifications → `41dc54c` UI →
`docs:` (см. git log).

| Функция | Status | Evidence (file:symbol) | Заметки |
|---|---|---|---|
| StrategyEngine production wiring | Есть | `strategy/wiring.rs` (`ExecutionEngine`, `effective_caps`, `run_strategy_rpc/flashbots/transport`); `api.rs::raw_mint_via_strategy`, `api.rs::raw_sniper_via_strategy`; `mint.rs::engine_mode_from_opts` + engine-pass в dispatcher | legacy-дефолт, откат без миграции; fallback на legacy отсутствует по спецификации |
| Парити intent'ов | Есть | `raw_mint.rs::wallet_calldata` (общий билдер legacy+wiring); `wiring.rs::opensea_intent` (тот же `fetch_calldata_reauth`/`build_public_mint_tx`, что у воркера) | парити by construction + тесты |
| Caps/settings блок | Есть | `strategy/wiring.rs::StrategyExecutionSettings`; `settings.rs::strategy_execution` | ран может только снижать; `0=disabled` для спама не менялось (в types.rs валидация) |
| Decode/adapt | Есть | `custom_contract.rs::decode_source_transaction` / `build_preview` / `adapt_intents` | to/value/input only; typed `UnsupportedWalletBoundCalldata` |
| Thirdweb gate | Есть (detector only) | `custom_contract.rs::load_thirdweb_fixtures` / `detect_thirdweb_in_bytecode` / `THIRDWEB_LIVE_ENABLED=false` | LIVE off: `MissingVerifiedFixture`; фикстуры `tests/fixtures/thirdweb/` |
| Wallet tools | Есть | `wallet_tools.rs` (checkers, preview, intents); `api.rs::run_tool_intents` + 5 публичных методов | всё через engine; bridge/dust/indexer вне scope |
| OpenSea key lifecycle | Есть | `os_keys.rs` (store/import/quarantine/health, issuer parse); `api.rs::opensea_key_*`; миграция в `commands/vault.rs::unlock` | developer import-only; instant только с `opensea_issuer_url` |
| Rate-aware REST router | Есть | `os_router.rs` (`classify`, `reserve`, `OsRest::execute`) | единственная инъекция `x-api-key`; Fulfillment≠Write; fail-closed реестр |
| Notifications | Есть | `notify.rs` (`NotifyHub`, `DiscordSink`, `TelegramSink`); `secret_store.rs` (notify.vault) | dedup по переходу; UNKNOWN молчит |
| UI | Есть | `ui/index.html` (exec-acc/osk-acc/ntf-acc/cdec-card/wtk-card) + app.js phase6-блок | advanced strategy не показывается как доступная |
| Документация | Есть | README.ru.md (7 новых секций), deploy/FUNCTIONS.ru.md, docs/runbook-rollback.ru.md | |

Что осталось legacy в этой сборке: Scatter-минт, monitor/spam/scheduled на
production-командах, Flashbots у OpenSea-mint, auto-forward, снайпер-пресеты
(MintBay/SimpleMint), open-check polling. Каждое — явный отказ до подписи
в strategy-режиме, не скрытый fallback.

## Дополнение после сессии 3 (фиксы issuer по итогам live-верификации)

Baseline: `main @ cc8cf5d`. Коммиты: `e65ba85` issuer cooldown → `4e1b210`
парсер `api_key` → `d0dcd62` UI-сеттер. Тесты: 611 passed / 0 failed,
clippy clean.

Live-факты (проверены реальным POST, ключ не сохранялся): POST
`api.opensea.io/api/v2/auth/keys` → 201; ответ `api_key` (7 дней, RFC3339 с
наносекундами) + `rate_limits` read 600/h · write 30/h · fulfillment 5/m
(трёхклассовая модель роутера совпала 1:1); заголовки issuer
`x-ratelimit-limit: 2`.

| Фикс | Evidence (file:symbol) | Тесты |
|---|---|---|
| Issuer cooldown (локальный отказ без сети, max(reset, retry-after), не укорачивается) | `os_keys.rs::observe_issuer_headers` / `ensure_issuer_allowed` / `issuer_next_allowed_at`; статус `OsKeysReport` | 3 теста (окно исчерпано; 429+укорачивание; истёк) |
| Парсер: `api_key` первичен, `key` fallback | `os_keys.rs::parse_issuer_response` | живая схема + оба написания + конфликт полей |
| Сеттер `set_opensea_issuer_url` (HTTPS-only, пустая строка = сброс) | `os_keys.rs::validate_issuer_url`; `api.rs::set_opensea_issuer_url`; команды + UI | валидатор + живая HTTP-проверка трёх веток |

Отчётливо НЕ сделано (по §4): автовыдача «когда нет валидного ключа»,
тихий фоновый refresh-цикл — issuance только явной командой с typed
`GENERATE`; `EXPIRING_MARGIN_SEC` остаётся индикатором статуса.


