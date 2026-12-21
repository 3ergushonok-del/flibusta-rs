# Tasks

## 1. Типизированная иерархия ошибок и фундамент (`src/errors.rs`)

- [x] 1.1 Добавить `zeroize` и feature `"signal"` для `tokio` (всегда), а также `[profile.release]` (`lto = "thin"`, `codegen-units = 1`, `strip = true`) в `Cargo.toml`; проверить `cargo check --all-targets` на совместимость с MSRV `rust-version = "1.88"`.
- [x] 1.2 Создать `src/errors.rs` (`ErrorCategory`, `ErrorCode`, `ErrorDetail`, проекция в существующий `ErrorKind`, хелперы `hint` и `classify_io_error` для Win32 `32/33/112/206/3/5` и Unix-кодов) и покрыть юнит-тестами маппинга.
- [x] 1.3 Заменить `TransportError::Network(String)` на типизированный вариант (`NetErrorKind`, `status`, `message`), добавить `TransportError::Io` и `TransportError::BlockedRedirect` в `src/transport.rs`, убрать substring-парсинг из `src/doctor.rs:358-385` и проверить тестами `doctor` на DNS/TLS/timeout.
- [x] 1.4 Добавить аддитивный флаг `--report-verbose` в `src/cli.rs` и опциональное поле `detail: Option<ErrorDetail>` в `src/report.rs` (`skip_serializing_if = "Option::is_none"`), убедившись, что тест `typical_errors_have_hints_and_keep_machine_report_shape` (`src/pipeline.rs:1414-1437`) проходит без изменений, а `--report-verbose` включает `detail`.
- [x] 1.5 Устранить дубль `emit_hint` и возвращать `FatalReport` в `--report json` при критической ошибке `start_downloads` (`src/pipeline.rs:524-606`); проверить тестом JSON-отчёта и stderr при exit code `2`.

## 2. Сеть, SSRF, сессии и безопасная докачка `206`/`.part`

- [x] 2.1 Закрыть SSRF-обход через proxy-fallback (`src/fetch.rs:341,368,520-547,620`): выделять `FetchError::BlockedRedirect` (без ретраев и без перехода на прокси), дополнить `is_disallowed_ipv6` (`64:ff9b:1::/48`, `fec0::/10`, `0100::/64`, `2001:2::/48`), сделать DNS-ошибку в проверке редиректа fail-closed и запретить HTTPS→HTTP даунгрейд в `same_host_and_port`; добавить e2e-тесты редиректов.
- [x] 2.2 Исправить `receive_fresh` (`src/fetch.rs:1255-1265`): в ветке `Err(error)` перед `commit_fresh` проверять `part_len(part_path).await <= count`; добавить тест обрыва повторного GET при более крупном `.part`.
- [x] 2.3 Исправить `receive_append` / `206` resume (`src/fetch.rs:601,1116-1228`): устранить TOCTOU передачей `base_len`, проверять HTML/капчу на вновь полученных байтах (даже при `existing >= 64 КБ`), проверять неполные (`100-200/1000`) и открытые (`100-500/*`) `Content-Range`, откатывать лишний хвост через `set_len(base_len)`; покрыть юнит-тестами.
- [x] 2.4 Разделить HTTP `403` (`Forbidden`), `CloudflareChallenge`, `CaptchaRequired` (Turnstile/reCAPTCHA/hCaptcha/image captcha), `429` (`RateLimited` с `Retry-After` cap 60с) и `503` в `src/session.rs`, `src/fetch.rs` и `src/setup.rs:626-640`; заменить `FetchError::Login(String)` на `Login(SessionError)` и проверить тестами (включая `Retry-After` HTTP-date и 0 авто-повторов на капчу/неверный пароль).

## 3. Хранение, валидация, Windows-совместимость и отмена

- [x] 3.1 Разделить `ValidateError::Io` и невалидный контент книги в `src/pipeline.rs:464-487` и `src/check.rs:34-47`, чтобы временная ошибка чтения не добавляла `id` в `invalid_existing` и не перезаписывала целый файл; проверить тестами `--check` и pipeline.
- [x] 3.2 Сузить `.flibusta.lock` в `src/store.rs:419-491` (вынести создание temp, копирование с буфером 64–256 КБ, SHA-256 и `sync_all` за пределы лока), фильтровать по `id` до `symlink_metadata` в `find_existing` (`275-289`), защитить от усечённого до 0 байт `hint.path` (`444-452`) и перепроверять файл после ожидания overwrite-лока (`src/pipeline.rs:682-689`).
- [x] 3.3 Перенести временную распаковку ZIP в `NamedTempFile::new_in(target_dir)` (`src/validate.rs:266-279`), ограничить длину имени файла с учётом Windows `MAX_PATH` (`src/store.rs:76-80`) и добавить до 3 коротких ретраев (150/400/1000мс) при `ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION` и коллизии `persist_noclobber` (`src/store.rs:483-487`); покрыть юнит-тестами.
- [x] 3.4 Вынести синхронные `store::scan` и `store::find_existing` из `async fn` (`src/pipeline.rs:449,683`) в `spawn_blocking` и внедрить кооперативную отмену (`watch<bool>` + `tokio::signal::ctrl_c()`), пробросив сигнал в backoff и `acquire_download_guard` и удерживая `_download_guard` до завершения `spawn_blocking(save_candidate)` (`src/pipeline.rs:741-744`); проверить тестом отмены.

## 4. Учётные данные, `setup`, CLI, CI и документация

- [x] 4.1 Перестать проглатывать ошибки `KeyringStore::load()` (`src/credentials.rs:391-414`), возвращая предупреждение о fallback при наличии legacy-файла и точную ошибку keyring при его отсутствии; обернуть пароли в `Credentials` с `Zeroizing<String>` и redacted `Debug` (`"[REDACTED]"`) и проверить юнит-тестами.
- [x] 4.2 Исправить `setup` и `config`: не удалять `proxy` при loopback `base_url` (`src/setup.rs:247-249`), не запекать временные `FLIBUSTA_*` env-переменные в `config.toml` (`132-140`), сохранять текущее хранилище кредов при повторном запуске без `--credential-store` (`149-154,334-408`), завершать `setup` при EOF (`495-557`), ограничить повтор пароля `MAX_AUTH_ATTEMPTS = 3` (`286-330`), проверить `--password-stdin` на TTY (`94-105`), убрать `.trim()` пароля в `src/config.rs:441-442`, поддержать UTF-8 BOM и не валидировать сетевые ключи при `--check` без `--library`.
- [x] 4.3 Исправить тихое игнорирование верхнеуровневых флагов (`--cred` для `setup`, `--report json` для `doctor`, `--dry-run` для `setup`, аргументов `base`/`transport` в `run_with*` в `src/lib.rs:83-114`) и обновить `src/tests.rs` (`run_with_isolated_env` должен чистить `FLIBUSTA_LIBRARY`/`FLIBUSTA_CONFIG`) и `tests/cli_smoke.rs` (сброс `APPDATA`/`LOCALAPPDATA`, повторный `setup` без кредов, loopback+proxy, env-изоляция, текстовый `doctor`, пробелы в пароле).
- [x] 4.4 Исправить Windows-путь в `README.md:165` (`\config\`), убрать конфликт smoke-теста `x86_64-apple-darwin` на arm64 runner и сделать `gh release create` идемпотентным в `.github/workflows/release.yml:71-108,196-200`; проверить валидность YAML.

## 5. Итоговая интеграционная проверка

- [x] 5.1 Запустить `cargo check --all-targets`, `cargo test` и `cargo clippy --all-targets` и подтвердить exit code `0`, `0 warnings` и прохождение всех новых и существующих тестов.
- [x] 5.2 Проверить вручную или в `tests/cli_smoke.rs` сценарии: неверный пароль в `setup` (3 попытки → exit != 0), `--report json --report-verbose` vs обычный `--report json`, `doctor` при недоступном keyring и `Ctrl+C` во время загрузки.
