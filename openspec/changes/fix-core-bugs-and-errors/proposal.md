# Proposal

## Why

Аудит `flibusta-rs` v0.2.0 (`67a8ba1`) выявил ряд High/Medium-багов в сетевом слое (обход SSRF-блокировки через proxy-fallback, порча и затирание `.part` при докачке, потеря типов ошибок), хранении (ложная перезапись целых книг при I/O-ошибке, глобальный `.flibusta.lock` на всю запись, Windows `MAX_PATH`, временные ZIP в `%TEMP%`, отсутствие безопасной отмены по `Ctrl+C`) и в `setup`/`credentials` (проглатывание ошибок keyring, потеря `proxy` при loopback, запекание env-переменных в `config.toml`, обрезка пробелов в пароле, бесконечный цикл повтора пароля). Без исправления этих дефектов и типизированной классификации ошибок невозможны надёжная работа утилиты на Windows/Linux и безопасное построение TUI поверх ядра.

## What Changes

- **Сетевая безопасность и докачка:**
  - Закрыть SSRF-обход через proxy-fallback (`src/fetch.rs:341,368,520-547`), включить запрет даунгрейда HTTPS→HTTP (`same_host_and_port`), дополнить IPv6 blocklist и заменить fail-open `.unwrap_or(true)` при ошибке DNS на fail-closed.
  - Исправить `receive_fresh` (не затирать более крупный `.part` при обрыве), проверять HTML/капчу на новых байтах при `206` resume, откатывать хвост при `count > expected`, проверять неполные/открытые `Content-Range` (`100-200/1000`, `100-500/*`) и устранить TOCTOU между чтением `existing` и `base_len`.
- **Хранение, валидация и отмена:**
  - Разделить `ValidateError::Io` и невалидный контент книги в `src/pipeline.rs:464-487` и `src/check.rs:34-47`, чтобы временная блокировка/ошибка чтения не приводила к перезаписи целой книги.
  - Сузить `.flibusta.lock` (`src/store.rs:419-491`) до фазы проверки + `persist` + обновления индекса; вынести запись, хэширование и `sync_all` наружу и поднять буфер `HashingWriter` до 64–256 КБ.
  - Учитывать Windows `MAX_PATH` при генерации имён файлов (`src/store.rs:76-80`), добавить короткие ретраи на `FileLocked` (`ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`) и `persist_noclobber`, распаковывать ZIP сразу в `target_dir` вместо `%TEMP%` (`src/validate.rs:266-279`).
  - Вынести синхронные `store::scan` и `store::find_existing` из `async fn` в `spawn_blocking` и добавить фильтрацию по `id` до `symlink_metadata`.
  - Включить `tokio/signal` в базовые зависимости `Cargo.toml` и добавить кооперативную отмену (`watch<bool>`) через `Ctrl+C`, чтобы `save_candidate` не продолжал запись без лока после дропа future.
- **Типизированная классификация ошибок (без ломки `ErrorKind`):**
  - Добавить `src/errors.rs` (`ErrorCode`, `ErrorCategory`, `ErrorDetail`) как нижний слой поверх существующего `ErrorKind` (`src/report.rs:18-27`).
  - Типизировать `TransportError` (`reqwest::Error::is_*` + отдельный `Io`), `FetchError::Login(SessionError)`, разделить HTTP `403` (`Forbidden`), `CloudflareChallenge`, `CaptchaRequired`, `429` (`Retry-After`) и `503`. Убрать substring-парсинг в `src/doctor.rs:358-385`.
  - Устранить дубль `emit_hint` и отдавать `FatalReport` при exit `2` (`src/pipeline.rs:524-606`).
  - Добавить аддитивный флаг `--report-verbose` для вывода опционального поля `detail: Option<ErrorDetail>` без изменения базовой схемы JSON/JSONL-отчёта.
- **Учётные данные, `setup` и CLI:**
  - Перестать проглатывать ошибки `KeyringStore::load()` (`src/credentials.rs:391-414`) и сохранять предупреждение о fallback.
  - Хранить пароли в `Zeroizing<String>` с redacted `Debug`, ввести лимит `MAX_AUTH_ATTEMPTS = 3` в `src/setup.rs:286-330`.
  - Исправить `setup`: не удалять `proxy` при loopback `base_url`, не запекать временные `FLIBUSTA_*` env-переменные в `config.toml`, сохранять текущее хранилище кредов при повторном запуске без `--credential-store`, завершать `setup` при EOF (Ctrl-D), убрать `.trim()` на пароле в `src/config.rs:441-442`.
  - Устранить тихое игнорирование верхнеуровневых флагов (`--cred` для `setup`, `--report json` для `doctor`, `--dry-run` для `setup`, аргументов `base`/`transport` в `run_with*`), поддержать UTF-8 BOM в `config.toml`, не валидировать сетевые ключи при `--check` без `--library`.
- **Документация, CI и тесты:**
  - Поправить Windows-путь в `README.md:165` (`\config\`), сделать `gh release create` идемпотентным и исправить smoke-запуск `x86_64-apple-darwin` в `.github/workflows/release.yml`, добавить `[profile.release]` (`lto = "thin"`, `codegen-units = 1`, `strip = true`).
  - Закрыть ключевые слепые зоны в `src/tests.rs` и `tests/cli_smoke.rs`.
- **Вне рамок этого change (follow-up):** `MirrorPool` / circuit breaker (`mirrors` в конфиге), `--extended-exit-codes` и TUI-интерфейс (вынесен в отдельный change `add-tui-interface`).

## Capabilities

### New Capabilities
- `download-safety`: Защита от SSRF (DNS/proxy/HTTPS-only/IPv6), безопасная докачка `206`/`.part`, неблокирующие вызовы `store` в async-рантайме и кооперативная отмена загрузок по `Ctrl+C`.
- `storage-integrity`: Разделение I/O-ошибок и битого контента книг, безопасные пути Windows `MAX_PATH`, короткие ретраи на `FileLocked`, узкий `.flibusta.lock` и распаковка ZIP в `target_dir`.
- `error-classification`: Типизированная иерархия `ErrorCode` / `ErrorCategory` / `ErrorDetail` поверх `ErrorKind`, разделение `403`/`Cloudflare`/`Captcha`/`429`/`503`, сохранение `SessionError`/`io::Error` и аддитивный `--report-verbose`.
- `credentials-and-setup`: Видимость ошибок keyring, защита паролей через `Zeroizing<String>` и redacted `Debug`, лимит попыток re-auth и корректное поведение `setup`/`config`/CLI-флагов.

### Modified Capabilities
<!-- Спецификации в openspec/specs/ отсутствуют; все контракты фиксируются как новые. -->

## Impact

- **Затрагиваемые файлы:** `Cargo.toml`, `src/errors.rs` (новый), `src/transport.rs`, `src/fetch.rs`, `src/session.rs`, `src/credentials.rs`, `src/store.rs`, `src/validate.rs`, `src/check.rs`, `src/pipeline.rs`, `src/report.rs`, `src/config.rs`, `src/settings.rs`, `src/setup.rs`, `src/doctor.rs`, `src/lib.rs`, `src/cli.rs`, `README.md`, `.github/workflows/release.yml`, `src/tests.rs`, `tests/cli_smoke.rs`.
- **Зависимости:** `tokio` получает feature `"signal"` всегда; добавляется лёгкий крейт `zeroize` (с проверкой совместимости с MSRV `rust-version = "1.88"`).
- **Обратная совместимость:** базовые exit codes `0/1/2` и схема JSON/JSONL-отчёта (`BookReport` без поля `hint`, тест `src/pipeline.rs:1414-1437`) сохраняются; `detail` появляется только при `--report-verbose`.
