# Spec Delta

## Purpose

Определяет требования к сетевой безопасности (SSRF, HTTPS, IPv6, DNS), целостности частичной докачки `206`/`.part`, неблокирующему взаимодействию с ФС в async-рантайме и кооперативной отмене загрузок.

## ADDED Requirements

### Requirement: SSRF protection across redirects and proxy fallback
Система MUST блокировать редиректы и обращения к приватным, loopback, link-local и служебным IPv4/IPv6-адресам (включая `64:ff9b:1::/48`, `fec0::/10`, `0100::/64`, `2001:2::/48`) как при прямом соединении, так и при proxy fallback. Ошибка DNS-резолвинга MUST трактоваться как запрет (fail-closed) и не должна приводить к повторам или переходу на прокси.

#### Scenario: Redirect resolves to private IP on direct request
- **WHEN** публичный URL редиректит на домен, резолвящийся в `10.0.0.5` или `169.254.169.254`
- **THEN** запрос SHALL завершаться ошибкой `BlockedRedirect` без повторных попыток и без переключения на прокси

#### Scenario: DNS resolution fails during redirect check
- **WHEN** проверка допустимости редиректа не может разрешить имя хоста
- **THEN** редирект SHALL отклоняться (fail-closed) вместо пропуска

#### Scenario: HTTPS to HTTP downgrade redirect
- **WHEN** HTTPS-запрос получает редирект на `http://` того же хоста (даже на порт 443)
- **THEN** редирект MUST отклоняться как недопустимый

### Requirement: Safe fresh and resumed `.part` downloads
Система SHALL сохранять целостность частичных файлов `.part`: не перезаписывать более крупный `.part` меньшим фрагментом после обрыва, проверять только вновь полученные байты на HTML/капчу при `206` resume, откатывать лишние байты при превышении ожидаемой длины и не допускать TOCTOU-рассинхронизации смещения.

#### Scenario: Interrupted fresh GET with larger existing `.part`
- **WHEN** повторный GET без Range обрывается на 100 КБ при существующем `.part` размером 5 МБ
- **THEN** система MUST сохранить прежний `.part` размером 5 МБ

#### Scenario: HTML or captcha returned on `206` resume
- **WHEN** существующий `.part` имеет размер >= 64 КБ, а ответ `206` возвращает HTML/страницу капчи
- **THEN** система MUST обнаружить не-книжное содержимое во вновь полученных байтах и не портить существующий `.part`

#### Scenario: Partial or open-ended `Content-Range` mismatch
- **WHEN** ответ `206` содержит неполный диапазон (`bytes 100-200/1000` где конец != `total - 1`) или открытый диапазон (`bytes 100-500/*`) с обрезанным телом
- **THEN** система MUST не считать загрузку завершённой и корректно обработать усечение

#### Scenario: Excess bytes written past expected length
- **WHEN** число записанных байт превышает ожидаемую длину ответа `206`
- **THEN** система SHALL усечь `.part` до исходной длины `base_len` и вернуть ошибку `InvalidContentRange` или `TruncatedBody`

### Requirement: Non-blocking store access in async pipeline
Файловые операции сканирования и поиска существующих книг MUST выполняться вне worker-потоков async-рантайма, а при параллельном ожидании лока для перезаписи битой книги второй процесс SHALL повторно проверить состояние файла после освобождения лока.

#### Scenario: Second process waits on overwrite lock
- **WHEN** два процесса одновременно пытаются исправить одну битую книгу
- **THEN** после ожидания лока второй процесс SHALL перепроверить файл и не перекачивать уже валидную книгу

### Requirement: Cooperative cancellation on Ctrl+C
Система MUST обрабатывать `Ctrl+C` (SIGINT) и прекращать постановку новых задач, прерывать backoff/ожидание лока и корректно завершать уже начатые операции сохранения, не допуская записи файла без удерживаемого лока при дропе future.

#### Scenario: User presses Ctrl+C during active download
- **WHEN** пользователь отправляет `Ctrl+C` во время загрузки пакета книг
- **THEN** новые книги MUST не стартовать, активное сохранение SHALL завершиться согласованно (без гонки с `_download_guard`), а процесс вернёт код прерывания без паники и без висящих задач
