# Spec Delta

## Purpose

Определяет единую типизированную классификацию ошибок (сеть, авторизация, капча, HTTP-статусы, валидация, ФС) с сохранением обратной совместимости существующего `ErrorKind`, базовых exit codes и схемы JSON/JSONL-отчёта.

## ADDED Requirements

### Requirement: Typed error layer preserving backward-compatible `ErrorKind`
Система SHALL предоставлять гранулярную структуру `ErrorDetail` (`code`, `kind`, `category`, `message`, `hint`, опциональные `http_status`, `retry_after_ms`, `source_kind`), отображаемую в существующий `ErrorKind` без удаления и переименования его текущих вариантов.

#### Scenario: Legacy report mode stays compatible
- **WHEN** пользователь запускает утилиту с `--report json` или `--report jsonl` без `--report-verbose`
- **THEN** формат `BookReport` MUST не содержать поле `hint`, а существующие поля и значения `ErrorKind` остаются без изменений

#### Scenario: Verbose report exposes typed error details
- **WHEN** пользователь запускает утилиту с `--report json --report-verbose` (или `jsonl`) и происходит ошибка
- **THEN** запись ошибки SHALL включать объект `detail` с `code`, `category` (`retryable` / `user_action_required` / `skip_book` / `fatal`) и человекочитаемой подсказкой `hint`

### Requirement: Preserve underlying network, session, and I/O error types
Сетевой слой MUST сохранять причину сбоя (таймаут, connect, DNS, TLS, redirect-block, decode, truncation) и отделять файловые `io::Error` от сетевых ошибок, без схлопывания в строку. Диагностика `doctor` SHALL классифицировать сетевые ошибки по типизированным полям, а не поиском подстрок.

#### Scenario: Download fails due to DNS or TLS error
- **WHEN** запрос завершается ошибкой DNS или TLS-рукопожатия
- **THEN** ошибка SHALL классифицироваться соответственно как `DnsResolution` или `TlsError`, а `doctor` выводит точную причину и рекомендацию

#### Scenario: Login refresh fails with transient network or 503 error
- **WHEN** `Session::refresh` падает из-за сетевого обрыва или HTTP `503`
- **THEN** ошибка MUST сохранять исходную категорию и не схлопываться в `WrongCredentials`

### Requirement: Separate HTTP 403, Cloudflare, Captcha, 429, and 503
Система SHALL различать обычный HTTP `403` (`Forbidden`), Cloudflare challenge (`CloudflareChallenge`), капчу (`CaptchaRequired`: Turnstile/reCAPTCHA/hCaptcha/Drupal image captcha), ограничение частоты `429` (`RateLimited` с учётом `Retry-After`) и `503` (`ServerError`).

#### Scenario: Plain HTTP 403 without Cloudflare markers
- **WHEN** сервер отвечает `403` без признаков Cloudflare-защиты или капчи
- **THEN** ошибка MUST классифицироваться как `Forbidden`, а не `CloudflareChallenge`

#### Scenario: Captcha challenge on login or download
- **WHEN** ответ содержит маркеры Turnstile, reCAPTCHA, hCaptcha или image captcha
- **THEN** ошибка SHALL классифицироваться как `CaptchaRequired` (`user_action_required`) с нулём авто-повторов

#### Scenario: HTTP 429 with Retry-After header
- **WHEN** сервер возвращает `429` с заголовком `Retry-After` (число секунд или HTTP-date)
- **THEN** система SHALL выдержать паузу `max(backoff, Retry-After)` с верхним пределом 60 секунд

### Requirement: Consistent fatal reporting and single hint output
При критической ошибке запуска загрузок (`exit code 2`) утилита MUST выводить подсказку ровно один раз и в режиме `--report json` печатать `FatalReport` вместо `DownloadReport`.

#### Scenario: Fatal start_downloads failure in JSON mode
- **WHEN** `start_downloads` завершается фатальной ошибкой конфигурации/авторизации при `--report json`
- **THEN** в `stdout` SHALL выводиться `FatalReport` с кодом выхода `2`, а подсказка в `stderr` не дублируется
