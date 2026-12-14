# Fixtures: правила происхождения и redaction

Промт требует fixture-first для всего внешнего (платформы, приватные API,
Thirdweb, адаптеры). Правила:

1. **Источник**: только реальные captures — официальная документация,
   наблюдённые запросы/ответы, верифицированные ABI, успешные tx+receipt.
   Ничего не конструируется по названию платформы или скриншоту UI.
2. **Provenance**: каждый fixture сопровождается записью вида
   `kind, captured_at (дата), source (URL/commit/экспорт), sha256(file)`.
   Файл считается fixtures только при наличии такой записи.
3. **Redaction — обязательно до коммита**:
   - private keys, raw signed tx, подписи — никогда;
   - cookies, bearer, API keys, CAPTCHA tokens — никогда;
   - RPC/proxy URLs — только scheme+host (path/query/userinfo вырезаются);
   - персональные данные (email, nickname) — вырезаются.
4. **Денежные тесты**: только локальные mock JSON-RPC / записанные HTTP-фикстуры.
   Production-тесты не ходят на third-party APIs, не тратят реальные средства.
5. **Синтетические mock-данные** (не captures) допустимы для unit/contract
   тестов самого движка: генерируются в коде тестов, в `docs/mntd-port/fixtures/`
   не складываются и provenance не требуют.

## Текущее состояние

В этой сессии (фазы 0–2) внешних fixtures не требуется: strategy engine
тестируется против локальных mock JSON-RPC серверов (паттерн `spawn_mock` из
`rpc.rs:1177`) и синтетических TxIntent. Внешние адаптеры — пропущены по
решению заказчика; когда появятся captures, они лягут сюда по правилам выше.
