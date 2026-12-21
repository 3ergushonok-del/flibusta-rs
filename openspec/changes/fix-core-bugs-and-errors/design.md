# Design

## Context

См. `proposal.md` — Why. Текущая кодовая база `flibusta-rs` v0.2.0 (`67a8ba1`) проходит `cargo check`, `cargo clippy` и 226 тестов, однако ошибки схлопываются в строки (`TransportError::Network(String)`, `FetchError::Login(String)`), `doctor::network_failure` парсит подстроки, `store.rs` держит глобальный `.flibusta.lock` на всю запись, `tokio/signal` отсутствует в `Cargo.toml:14`, а `setup`/`credentials` содержат дефекты сохранения конфига и проглатывания ошибок keyring. MSRV проекта: `rust-version = "1.88"`.

## Goals / Non-Goals

**Goals:**
- Закрыть все подтверждённые High и ключевые Medium-баги без ломки существующего `ErrorKind`, базовых exit codes (`0/1/2`) и базовой схемы JSON/JSONL-отчёта (`src/pipeline.rs:1414-1437`).
- Построить типизированный фундамент (`src/errors.rs`, `Zeroizing<String>`, `watch<bool>` отмена), на который напрямую обопрётся change `add-tui-interface`.
- Закрыть слепые зоны тестов в `src/tests.rs` и `tests/cli_smoke.rs`.

**Non-Goals:**
- `MirrorPool`, circuit breaker и `mirrors` в `config.toml` (follow-up change).
- Расширенные exit codes (`--extended-exit-codes`) — оставлены на follow-up.
- TUI-интерфейс и `EventSink` (`add-tui-interface`).
- Замена `xml-rs` на `quick-xml` (остаётся опциональной задачей производительности, не блокирует этот change).

## Decisions

### 1. Гранулярный слой `ErrorDetail` поверх `ErrorKind`
- **Решение:** ввести `src/errors.rs` с `ErrorCategory` (`Retryable`, `UserActionRequired`, `SkipBook`, `Fatal`), `ErrorCode` и `ErrorDetail`. Существующий `ErrorKind` (`src/report.rs:18-27`) остаётся публичным и вычисляется проекцией из `ErrorCode`.
- **Почему:** сохраняется 100% обратная совместимость со скриптами и тестом `typical_errors_have_hints_and_keep_machine_report_shape` (`src/pipeline.rs:1414-1437`). Подробный объект `detail` отдаётся только при новом аддитивном флаге `--report-verbose`.
- **Альтернатива:** расширить сам `ErrorKind` — отклонено, т.к. ломает стабильные строковые значения в машинном отчёте.

### 2. Типизация `TransportError`, `SessionError`, `FetchError`
- **Решение:** заменить `TransportError::Network(String)` на структуру с `NetErrorKind` (`Dns`, `Tls`, `ConnectTimeout`, `ReadTimeout`, `Reset`, `Proxy`, `Redirect`, `Decode`, `Body`, `Other`), выводимую из `reqwest::Error::is_*` и downcast'а `io::Error`/TLS-причин; добавить отдельный вариант `TransportError::Io(io::ErrorKind, Option<i32>, String)`. В `FetchError` заменить `Login(String)` на `Login(SessionError)`. В `SessionError` разделить `Status(403)` (`Forbidden`), `Cloudflare(403)` и `Captcha(StatusCode)`, хранить `retry_after: Option<Duration>`.
- **Почему:** позволяет убрать substring-эвристику из `src/doctor.rs:358-385`, гарантирует, что сетевые сбои/503 при логине не превращаются в `WrongCredentials`, и даёт единую точку для retry-бюджетов.

### 3. SSRF fail-closed и единая политика прокси
- **Решение:** в `static_redirect_policy` и `is_allowed_redirect_target_async` заменить `.unwrap_or(true)` на fail-closed (`false`). Проверять схему в `same_host_and_port` (запрет HTTPS→HTTP), включить `.https_only(...)` там, где старт был с `https://`, дополнить `is_disallowed_ipv6` (`64:ff9b:1::/48`, `fec0::/10`, `0100::/64`, `2001:2::/48`). Выделять блокировку редиректа в `TransportError::BlockedRedirect` / `FetchError::BlockedRedirect`, чтобы `download_book` не ретраил её и `fetch_static` не уходил на `client(false)` через прокси.
- **Альтернатива:** ставить `SafeDnsResolver` на прокси-клиент — недостаточно при SOCKS/HTTP-прокси с удалённым DNS, поэтому критично именно не падать в proxy-fallback на `BlockedRedirect`.

### 4. Проверка `206` resume и защита `.part`
- **Решение:** передавать прочитанный `base_len` внутрь `receive_to_part` (устранить повторный `part_len`, закрыв TOCTOU). При `206` проверять сигнатуру не-книги/HTML/капчи на отдельном буфере первых байт **нового потока**, а не объединённого с головой старого `.part`. В `receive_fresh` в ветке `Err(error)` перед `commit_fresh` добавить проверку `part_len(part_path).await <= count`. Для `Content-Range` проверять `end - start + 1` для открытых `*/` и `end == total - 1` для неполных диапазонов; при `count > expected` вызывать `set_len(base_len)`.

### 5. Узкий `.flibusta.lock`, ZIP в `target_dir` и Windows `FileLocked`
- **Решение:** перестроить `save_inner` (`src/store.rs:419-491`): создание `NamedTempFile::new_in(target_dir)`, копирование (буфер 64–256 КБ вместо 8 КБ в `HashingWriter`), расчёт SHA-256 и `sync_all` выполняются **без лока**. `.flibusta.lock` берётся только на `find_existing` (с фильтрацией по `id` до `symlink_metadata`) + проверку 0-байтного файла + `persist`/`persist_noclobber` + обновление индекса. Распаковку ZIP (`src/validate.rs:266-279`) выполнять сразу в `NamedTempFile::new_in(target_dir)`. На Windows добавить 3 коротких ретрая (150/400/1000мс) для `raw_os_error() == 32 | 33` и `persist_noclobber`. Ограничить длину имени файла с учётом длины `target_dir` для `MAX_PATH`.

### 6. Разделение `ValidateError::Io` и повреждённых книг
- **Решение:** в `pipeline.rs:464-487` и `check.rs:34-47` матчить `Result<(), ValidateError>` явно: `Err(ValidateError::Io(_))` НЕ добавляет `id` в `invalid_existing` и возвращает отдельную ошибку I/O (`CheckStatus::IoError` или поле `error_kind` в `CheckBook`, без перезаписи файла).

### 7. Кооперативная отмена через `tokio/signal` + `watch<bool>`
- **Решение:** включить `tokio` feature `"signal"` **всегда** в `Cargo.toml` (без `tokio-util`, чтобы не тянуть лишний крейт). Прокидывать `watch::Receiver<bool>` в `pipeline`, backoff sleep и `acquire_download_guard`. Перед выходом по `Ctrl+C` дожидаться уже стартовавших `spawn_blocking(save_candidate)` и не дропать `_download_guard` до завершения записи (передавать guard внутрь `spawn_blocking` либо держать до `JoinHandle::await`).

### 8. `Zeroizing<String>` и исправления `setup`/`credentials`
- **Решение:** добавить крейт `zeroize = { version = "1.8", features = ["derive"] }` (сверить MSRV 1.88). Ввести обёртку `Credentials` (`username: String`, `password: Zeroizing<String>`) с redacted `Debug`. В `credentials::load_credentials` возвращать предупреждение (`CredentialWarning`) при сбое `KeyringStore::load()`. В `setup.rs`:
  - раздельно хранить значения из `config.toml`, env и CLI, чтобы в файл писались только `config.toml` + явные правки пользователя;
  - сохранять существующий `proxy` при loopback `base_url` (с предупреждением в выводе);
  - запоминать текущий источник кредов (`file` / `keyring`) при повторном запуске без `--credential-store`;
  - возвращать ошибку отмены на EOF (`Ctrl-D`) вместо `Ok(current)`;
  - ограничить повтор ввода пароля `MAX_AUTH_ATTEMPTS = 3`;
  - убрать `.trim()` на значении пароля в `src/config.rs:441-442`.
  - в `src/lib.rs:83-114` явно обрабатывать или отклонять (exit `2`) верхнеуровневые `--cred`, `--report json`, `--dry-run` для `setup`/`doctor`.

### 9. Поверхностный фикс сборки, CI и README
- Добавить `[profile.release]` (`lto = "thin"`, `codegen-units = 1`, `strip = true`) в `Cargo.toml`.
- В `.github/workflows/release.yml` поправить запуск smoke-теста `x86_64-apple-darwin` на arm64 runner (пропуск либо Rosetta/x86 runner) и сделать `gh release create` идемпотентным (`gh release view` / `--clobber` при upload).
- Поправить Windows-путь в `README.md:165` (`\config\`).

## Risks / Trade-offs

- **[Risk] Перенос `NamedTempFile` для ZIP в `target_dir` требует места на целевом диске, а не в `%TEMP%`** → Mitigation: при `DiskFull` возвращать типизированный `ErrorCode::DiskFull` с понятным hint'ом; это всё равно безопаснее, чем переполнять `%TEMP%`/tmpfs.
- **[Risk] `tokio/signal` и `zeroize` могут слегка изменить `Cargo.lock` / время сборки** → Mitigation: проверить `cargo check --all-targets` и совместимость с `rust-version = "1.88"`; обе зависимости минимальны.
- **[Risk] Изменение поведения `setup` при loopback + `proxy` может удивить тесты, ожидающие сброс прокси** → Mitigation: обновить затронутые тесты и явно документировать приоритет `proxy` в `setup` (`--proxy ""` для явной очистки).
- **[Risk] Fail-closed на ошибке DNS может чаще прерывать нестабильные редиректы** → Mitigation: обычные сетевые сбои `direct`-запроса до сих пор ретраятся, fail-closed касается только проверки самого редиректа.
- **[Risk] `Keyring` warning в `stderr` при fallback может повлиять на парсинг вывода** → Mitigation: машинные режимы `--report json|jsonl` пишут отчёт в `stdout`, `stderr` остаётся человекочитаемым.

## Migration Plan

1. Реализация разбивается на 4 логических шага (см. `tasks.md`): фундамент `errors.rs` + `TransportError` → сеть/SSRF/`206`/`.part` → хранение/лок/`ValidateError::Io`/`MAX_PATH`/отмена → `credentials`/`setup`/CLI/CI/тесты.
2. На каждом шаге запускаются `cargo check --all-targets`, `cargo test` и `cargo clippy --all-targets`.
3. Откат любого шага безопасен, так как формат `config.toml`, базовые exit codes `0/1/2` и схема `BookReport` без `--report-verbose` не ломаются.
