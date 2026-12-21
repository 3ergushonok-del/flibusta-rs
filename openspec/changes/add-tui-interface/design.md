# Design

## Context

См. `proposal.md` — Why. Change `add-tui-interface` строится поверх результатов `fix-core-bugs-and-errors` (типизированный `ErrorDetail`, `Credentials`/`Zeroizing<String>`, лимит `MAX_AUTH_ATTEMPTS = 3`, `tokio/signal` + кооперативная отмена через `watch<bool>`). В текущем v0.2.0 (`67a8ba1`) вывод идёт напрямую через `eprintln!` (`src/pipeline.rs:51,122,130,345,360,397,524,903,919,1116`, `src/credentials.rs:178`, `src/config.rs:464`) и `fetch::ProgressCtx::emit` (`src/fetch.rs:217`). MSRV проекта: `rust-version = "1.88"`.

## Goals / Non-Goals

**Goals:**
- Полностью отвязать ядро от прямого `stderr` через `src/events.rs`, сохранив идентичное поведение CLI/JSON/JSONL.
- Добавить опциональный `ratatui` + `crossterm` TUI под feature `tui` (`default = []`) с чистым разделением MVP и v0.3.
- Переиспользовать существующие функции `doctor.rs`, `setup.rs`, `settings.rs`, `config::mask_proxy` и `manifest.rs` без дублирования.

**Non-Goals:**
- Реализация `MirrorPool` и circuit breaker (вкладка Doctor в v0.3 оставляет место в таблице под будущий статус зеркал, но сама маршрутизация и смена origin остаются вне рамок этого change).
- Поддержка мыши или сложных тем оформления в MVP.
- Отказ от CLI-режима: TUI остаётся строго опциональным.

## Decisions

### 1. Выбор `ratatui` + `crossterm` за feature `tui`
- **Решение:**
  ```toml
  [features]
  default = []
  tui = ["dep:ratatui", "dep:crossterm"]

  [dependencies]
  ratatui = { version = "0.29", optional = true, default-features = false, features = ["crossterm"] }
  crossterm = { version = "0.28", optional = true, features = ["event-stream"] }
  ```
  (Версии сверить против MSRV `rust-version = "1.88"` при реализации; `tokio/signal` уже включён в базовый `tokio` в change `fix-core-bugs-and-errors`.)
- **Почему:** не раздувает дефолтный бинарник; хорошо интегрируется с `tokio` через `crossterm::event::EventStream`; даёт таблицы, модалки, скрытый ввод пароля и `TestBackend` для headless-тестов.
- **Альтернативы:** `indicatif` не покрывает модалки/setup/doctor/retry; `cursive` тяжелее и хуже стыкуется с async `tokio`.

### 2. Разделение каналов прогресса и управляющих событий (`src/events.rs`)
- **Решение:** `RunEvent` покрывает `PhaseChanged`, `QueryProgress`, `PlanReady`, `ExistingCheck`, `DownloadProgress`, `DownloadState`, `RetryScheduled`, `BookFinished(BookReport)`, `AuthStatus`, `Warning`, `Fatal`, `Finished(Summary)`. В `ChannelEventSink`:
  - частые `DownloadProgress` отправляются через bounded канал (`try_send`, не блокируя воркеры);
  - критичные события состояния/завершения/ошибок — через гарантированный канал (`unbounded_channel` либо отдельный control-channel).
- **Почему:** исключает дедлок при торможении рендера и гарантирует, что UI никогда не потеряет финальный `BookFinished` или `Fatal`.

### 3. `Interaction` trait и адаптер `SetupPrompt`
- **Решение:** ввести `#[async_trait] pub trait Interaction: Send + Sync` с `prompt_credentials(reason, current_user, attempt, max_attempts) -> Option<Credentials>` и `confirm_save_credentials(target) -> bool`.
  - `NonInteractive` (CLI/CI/JSON): возвращает `None` / `false`.
  - `TuiInteraction`: отправляет `UiRequest::NeedCredentials` в UI и ждёт `tokio::sync::oneshot::Receiver<Option<Credentials>>`.
  - В `src/setup.rs` открыть `pub` для `verify_login` (`571`) и `run_setup_with` (`125`), в `src/doctor.rs` — для `run_doctor_with` (`102`); поверх `UiRequest` реализовать адаптер для `SetupPrompt` (`src/setup.rs:33-36`).
- **Почему:** переиспользует существующие проверки без ломки CLI и позволяет координировать запрос пароля под `session.refresh_lock`.

### 4. Совместимость `lib.rs` и правила выбора режима в `main.rs`
- **Решение:** добавить `RunContext { events: Arc<dyn EventSink>, interaction: Arc<dyn Interaction>, cancel: CancelSignal }` и `run_with_context(...)` в `src/lib.rs`. Старые `run` / `run_with` / `run_with_transport` становятся тонкими обёртками с `StderrEventSink` + `NonInteractive`.
- В `src/cli.rs` добавить подкоманду `tui` и флаги `--tui`, `--no-tui`, `--report-file <PATH>`.
- Правило автовыбора: не включать TUI автоматически при `!stdin.is_terminal() || !stdout.is_terminal() || TERM == "dumb"`, а также при `--report json|jsonl`, `--dry-run`, `--check`, `setup`, `doctor`. При явном `--tui` без TTY — ошибка `2`.

### 5. Архитектура задач и безопасность терминала (`src/tui/`)
- **Решение:**
  - `Task A (UI)`: `tokio::select!` по `crossterm::event::EventStream`, каналу событий/запросов и `interval(Duration::from_millis(100))` (10 FPS, 0% busy-wait).
  - `Task B (Pipeline)`: `tokio::spawn` с `RunContext`.
  - `Task C (Signal)`: `tokio::signal::ctrl_c()` → `cancel_tx.send(true)`.
  - `TerminalGuard` (EnterAlternateScreen, enable_raw_mode, HideCursor) с idempotent `restore()` (`AtomicBool`) в `Drop` и `std::panic::set_hook`, который всегда восстанавливает терминал до вызова старого хука.
  - Чистый reducer `AppState::apply(&mut self, event: RunEvent)` без I/O, что позволяет тестировать UI-логику и рендер через `ratatui::backend::TestBackend`.

### 6. Поэтапная структура модулей TUI
- **MVP:** `src/tui/mod.rs` (guard, event loop), `src/tui/state.rs` (owned `AppState` + reducer), `src/tui/ui/queue.rs`, `src/tui/ui/log.rs`, `src/tui/ui/auth_modal.rs`.
- **v0.3:** `src/tui/ui/errors.rs` (retry `r`/`R`), `src/tui/ui/doctor.rs` (`DoctorReport` + место под статус зеркал), `src/tui/ui/settings.rs` (`config::mask_proxy`, `setup::verify_login`, `settings::save_file_config`), `--report-file`.

## Risks / Trade-offs

- **[Risk] Зависимость `crossterm` event-stream + Windows console quirks** → Mitigation: тестировать `TerminalGuard`, ввод пароля и `Ctrl+C` как в Windows Terminal/PowerShell, так и на Linux/macOS TTY; предусмотреть `--no-tui` как аварийный обход.
- **[Risk] Случайная утечка пароля через `AppState`, лог событий или panic** → Mitigation: хранить пароль в модалке только в `Zeroizing<String>`, очищать буфер сразу после отправки/отмены, не логировать содержимое ввода и не включать его в `RunEvent`.
- **[Risk] Потеря машинного вывода при активном TUI** → Mitigation: при TUI не писать отчёт в `stdout` (alt-screen); для сохранения отчёта предоставить `--report-file <PATH>`.
- **[Risk] Смена MSRV или рост времени сборки** → Mitigation: TUI изолирован за `feature = "tui"`, дефолтный профиль сборки и CI без `tui` не затрагиваются.

## Migration Plan

1. **Этап 1 (без UI):** внедрить `src/events.rs`, перевести `pipeline.rs`/`fetch.rs`/`credentials.rs`/`config.rs` на `EventSink` и открыть `pub` для `setup`/`doctor` — все существующие CLI-тесты обязаны оставаться зелёными.
2. **Этап 2 (TUI MVP):** подключить feature `tui`, `TerminalGuard`/panic hook, экраны Очередь + Лог + модалка re-auth.
3. **Этап 3 (TUI v0.3):** экраны Ошибки/Retry, Doctor, Настройки/Setup, `--report-file`, headless `TestBackend`-тесты и обновление `README.md`.
4. Откат: отключение feature `tui` или использование `--no-tui` мгновенно возвращает классический CLI.
