# Runbook: strategy engine rollback и opensea-ключи

Короткий операционный справочник по фазам 2.5–6. Полная картина —
README.ru.md (секции «Strategy engine», «OpenSea ключи», «Уведомления»).

## Rollback strategy → legacy

1. Settings → Execution engine (beta) → выберите `legacy` → Apply.
   (API: `set_execution_engine {engine:"legacy"}`.)
2. Перезапуск не обязателен: каждая команда читает режим на старте рана.
   Незавершённый ран доедет в том режиме, в котором стартовал — переключение
   посреди рана невозможно (команда отказывает при занятом run-slot).
3. `config.json` остаётся с полем `strategy_execution` — это нормально:
   старые сборки его игнорируют, отккат миграции не требует. Удалить блок
   можно вручную, ничего не сломается.
4. Legacy-пути никуда не делись: Mint/Scatter/Raw/Sweep/Disperse работают
   как до переключателя.

## OpenSea-ключи: миграция и возврат

- При разблокировке vault plaintext-ключ из `opensea_api_key` автоматически
  уезжает в `opensea_keys.vault` (import → verify → очистка plaintext в
  config). Отката к plaintext НЕТ и не нужно: чтобы «вернуть как было»,
  просто вставьте ключ заново в Settings → Connection (plaintext-поле
  по-прежнему работает как fallback, пока хранилище пусто).
- Ключ в quarantine (401/403): кнопка Health в Settings → OpenSea keys.
  Вернуть из quarantine иначе нельзя — это задумано.
- Удалить ключ: кнопка Delete + ввод DELETE. Секрет не возвращается никогда
  (ни UI, ни API, ни логи).

## Уведомления

- Выключить Discord: Settings → Notifications → Clear (webhook стирается из
  `notify.vault`).
- Пер-тк Telegram: галка «Telegram per-tx events» (opt-in, по умолчанию выкл).
- Ошибка отправки не влияет на транзакции; при 429 сообщение теряется после
  bounded-ретраев — это осознанно.

## Известные ограничения этой сборки

- Strategy-режим НЕ поддерживает: Scatter, Flashbots у OpenSea-mint,
  auto-forward, пресеты снайпера (кроме custom), open-check polling,
  advanced-стратегии (monitor/spam/scheduled) на production-путях.
  Всё это отказывает до подписи с указанием переключиться на legacy.
- Engine исполняет intents последовательно на кошелёк (стандартная parity
  — по полям to/value/data; параллельность воркеров legacy выше).
- Thirdweb LIVE выключен на уровне компиляции (`MissingVerifiedFixture`).
- Instant-выдача ключей требует настроенного `opensea_issuer_url` (Settings
  → OpenSea keys → поле с Save/Disable, или config.json). Окно выдачи ~2
  запросов с IP: при активном issuer-cooldown Generate отказывает локально
  (без сети) и пишет время следующей попытки; статус виден в списке ключей.

## Файлы на диске

| Файл | Что содержит | Права |
|---|---|---|
| `config.json` | + `strategy_execution` (engine + caps), `opensea_issuer_url` | как раньше |
| `opensea_keys.vault` | ключи OpenSea (AES-256-GCM) | 0600 |
| `notify.vault` | Discord webhook (AES-256-GCM) | 0600 |
