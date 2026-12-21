# Proposal

## Why

Сейчас `flibusta-rs` v0.2.0 (`67a8ba1`) жёстко связан с выводом в `stderr` (`eprintln!` в `pipeline.rs`, `credentials.rs`, `config.rs` и прямой `io::stderr()` в `fetch::ProgressCtx::emit`) и не имеет канала обратной связи для интерактивного повторного ввода пароля или просмотра деталей ошибок. Для удобной интерактивной работы с очередью загрузок, живым прогрессом, повторным вводом пароля, диагностикой и настройками требуется отвязать ядро от терминального вывода и добавить опциональный TUI-интерфейс поверх существующих функций библиотеки.

## What Changes

- **Событийное ядро (`src/events.rs`):**
  - Ввести `RunEvent`, `EventSink` (`StderrEventSink`, `SilentEventSink`, `ChannelEventSink`), `Interaction` (`NonInteractive`, `TuiInteraction`) и `RunContext`.
  - Перевести `pipeline::run_with_transport`, `fetch::ProgressCtx` и сообщения в `credentials.rs`/`config.rs` на `EventSink` без дублирования логики между CLI, JSON/JSONL и TUI.
  - Добавить неблокирующую обёртку `run_with_context` в `src/lib.rs`; существующие `run` / `run_with` / `run_with_transport` остаются совместимыми обёртками с `StderrEventSink` и `NonInteractive`.
  - Открыть `pub` для `setup::verify_login` (`src/setup.rs:571`), `setup::run_setup_with` (`src/setup.rs:125`) и `doctor::run_doctor_with` (`src/doctor.rs:102`) с передачей `EventSink`, чтобы TUI переиспользовал существующую бизнес-логику.
- **Опциональный TUI (`src/tui/`, Cargo feature `tui`):**
  - Добавить `ratatui` и `crossterm` (`event-stream`) за feature-флагом `tui` (`default = []`), чтобы минимальный CLI/CI-бинарник не увеличивался.
  - Добавить подкоманду `flibusta-rs tui` и флаги `--tui`, `--no-tui`, `--report-file <PATH>` в `src/cli.rs`.
  - Реализовать автоматический fallback в CLI при отсутствии TTY, `TERM=dumb`, а также запрет автозапуска TUI при `--report json|jsonl`, `--dry-run`, `--check`, `setup`, `doctor`.
  - Реализовать `TerminalGuard` (raw mode / alt-screen / hide cursor) с idempotent panic hook для гарантированного восстановления терминала и graceful shutdown по `Ctrl+C` / `q` (через `watch<bool>` из `fix-core-bugs-and-errors`).
- **Экраны TUI (MVP → v0.3):**
  - **MVP:** Очередь и прогресс загрузок (таблица книг, общий progress bar, счётчики, статус сессии), Лог событий (кольцевой буфер с фильтром `All/Warn/Error`), Модалка безопасного ввода логина/пароля (маска `••••`, `Zeroizing<String>`, счётчик попыток, координация через `session.refresh_lock`).
  - **v0.3:** Ошибки и выборочный retry (`r`/`R`), Doctor и статус проверок (`d`), Настройки / Setup (переиспользование `setup::verify_login` и `settings::save_file_config`), `--report-file`, headless-тесты через `ratatui::backend::TestBackend`.
- **Зависимость от `fix-core-bugs-and-errors`:** TUI использует `ErrorDetail` (`src/errors.rs`), `Zeroizing<String>`/`Credentials`, лимит `MAX_AUTH_ATTEMPTS = 3`, кооперативную отмену (`tokio/signal` + `watch<bool>`) и безопасную остановку `save_candidate`.
- **Вне рамок этого change:** `MirrorPool` и circuit breaker (экран Doctor в v0.3 проектируется с заделом под статус зеркал, но логика пула зеркал и смены origin вынесена в отдельный будущий change).

## Capabilities

### New Capabilities
- `event-stream`: Единый контракт событий `RunEvent` / `EventSink`, интерфейс интерактивных запросов `Interaction` и `RunContext`, позволяющий CLI, JSON/JSONL и TUI работать поверх одного ядра.
- `tui-dashboard`: Опциональный терминальный интерфейс на `ratatui` + `crossterm` под feature `tui` с безопасным `TerminalGuard`/panic hook, авто-fallback в CLI, экранами очереди, лога, модалки re-auth (MVP), а также ошибок/retry, `doctor` и `setup` (v0.3).

### Modified Capabilities
<!-- Зависит от базовых контрактов change fix-core-bugs-and-errors; существующих файлов в openspec/specs/ нет. -->

## Impact

- **Затрагиваемые файлы:** `Cargo.toml`, `src/events.rs` (новый), `src/tui/` (новые модули под `#[cfg(feature = "tui")]`), `src/lib.rs`, `src/main.rs`, `src/cli.rs`, `src/pipeline.rs`, `src/fetch.rs`, `src/credentials.rs`, `src/config.rs`, `src/setup.rs`, `src/doctor.rs`, `README.md`.
- **Зависимости:** опциональные `ratatui` (без default-features, только `crossterm`) и `crossterm` (`event-stream`) за feature `tui`, с проверкой совместимости с MSRV `rust-version = "1.88"`.
- **Обратная совместимость:** без feature `tui` поведение и размер минимального бинарника не меняются; скрипты с `--report json|jsonl` и не-TTY не затрагиваются.
