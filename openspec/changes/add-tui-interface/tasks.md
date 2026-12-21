# Tasks

> Предусловие: сначала применить change `fix-core-bugs-and-errors` (используются `ErrorDetail`, `Credentials`/`Zeroizing<String>`, `MAX_AUTH_ATTEMPTS = 3`, `tokio/signal` и кооперативная отмена `watch<bool>`).

## 1. Событийное ядро и контракт обратной связи (`src/events.rs`)

- [x] 1.1 Создать `src/events.rs` с `RunEvent`, `EventSink`, `StderrEventSink`, `SilentEventSink`, `ChannelEventSink` (раздельный non-blocking прогресс через `try_send` и гарантированный control-канал), `Interaction` (`NonInteractive`), `CancelSignal` и `RunContext`; покрыть юнит-тестами неподверженности дедлоку при медленном потребителе.
- [x] 1.2 Добавить `run_with_context` в `src/lib.rs`, оставив `run` / `run_with` / `run_with_transport` обратно совместимыми обёртками с `StderrEventSink` + `NonInteractive`; открыть `pub` для `setup::verify_login` (`src/setup.rs:571`), `setup::run_setup_with` (`125`) и `doctor::run_doctor_with` (`src/doctor.rs:102`).
- [x] 1.3 Перевести `eprintln!` в `src/pipeline.rs`, `src/credentials.rs:178`, `src/config.rs:464` и прямой вывод `io::stderr()` в `fetch::ProgressCtx::emit` (`src/fetch.rs:217`) на `EventSink`; координировать `Interaction::prompt_credentials` под `session.refresh_lock`, чтобы параллельные книги запрашивали пароль один раз. Подтвердить прохождением `cargo test` без изменения вывода CLI/JSON/JSONL.

## 2. Опциональный TUI MVP (`feature = "tui"`)

- [x] 2.1 Добавить `ratatui` (без default-features, `crossterm`) и `crossterm` (`event-stream`) как опциональные зависимости за feature `tui` (`default = []`) в `Cargo.toml`; проверить `cargo check` (без `tui`, без `ratatui`/`crossterm` в дереве) и `cargo check --features tui` против MSRV `rust-version = "1.88"`.
- [x] 2.2 Добавить подкоманду `tui` и флаги `--tui`, `--no-tui`, `--report-file <PATH>` в `src/cli.rs` и реализовать правила авто-fallback в `src/main.rs` (не-TTY, `TERM=dumb`, `--report json|jsonl`, `--dry-run`, `--check`, `setup`, `doctor`; явный `--tui` без TTY → exit `2`). Покрыть тестами выбора режима.
- [x] 2.3 Реализовать `src/tui/mod.rs` (`TerminalGuard` + idempotent panic hook через `AtomicBool`, `tokio::select!` по `EventStream`, событиям и тику 100мс, обработка первого/второго `Ctrl+C` и `q` с ожиданием активного сохранения) и `src/tui/state.rs` (чистый reducer `AppState::apply` + `TuiInteraction` через `oneshot`).
- [x] 2.4 Реализовать MVP-экраны: `src/tui/ui/queue.rs` (таблица очереди, прогресс, счётчики, статус сессии), `src/tui/ui/log.rs` (кольцевой буфер 2000 записей + фильтр `All/Warn/Error`) и `src/tui/ui/auth_modal.rs` (маска `•••••`, `Zeroizing<String>`, причина отказа, счётчик `1/3`, опция сохранения, `Enter`/`Esc`); добавить headless-тесты reducer и рендера через `ratatui::backend::TestBackend`.
- [x] 2.5 Добавить на экран «Очередь» модалку новой загрузки (`n` / `Enter`): ввод ID книги, нескольких ID через пробел или поискового запроса, запуск pipeline с очисткой прошлых результатов, отмена по `Esc`; покрыть тестами разбор запросов, reducer и рендер `TestBackend`.

## 3. Расширение TUI v0.3

- [x] 3.1 Реализовать `src/tui/ui/errors.rs` (список `failed` книг и `query_errors` с деталями `ErrorDetail`, выборочный `r` и массовый `R` retry для `Retryable`-ошибок) и покрыть тестом reducer для сценария retry.
- [x] 3.2 Реализовать `src/tui/ui/doctor.rs` (запуск `doctor::run_doctor_with` по клавише `d`, отображение `DoctorReport` с заделом под колонку статуса зеркал) и `src/tui/ui/settings.rs` (редактирование настроек с `config::mask_proxy`, проверкой через `setup::verify_login` и сохранением через `settings::save_file_config`).
- [x] 3.3 Реализовать запись JSON/JSONL-отчёта в `--report-file <PATH>` при активном TUI (не затрагивая `stdout`), обновить `README.md` (сборка `--features tui`, горячие клавиши, fallback) и проверить сохранение файла отчёта тестом.

## 4. Итоговая интеграционная проверка

- [x] 4.1 Запустить `cargo check --all-targets`, `cargo test`, `cargo clippy --all-targets` **без** `tui`, а затем с `--features tui`, подтвердив отсутствие warnings и зелёные `TestBackend`-тесты.
- [x] 4.2 Выполнить ручную проверку в терминале (Windows Terminal/PowerShell или Linux TTY): запуск `flibusta-rs tui`, переключение вкладок `1..5`/`Tab`, модалка неверного пароля (без утечки в лог), `Ctrl+C` (восстановление терминала) и проверка fallback при пайпе (`| cat`).
