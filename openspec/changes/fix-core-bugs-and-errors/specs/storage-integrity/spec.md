# Spec Delta

## Purpose

Определяет требования к сохранности существующей библиотеки при I/O-сбоях, корректной работе с путями и блокировками файлов на Windows, минимизации времени удержания `.flibusta.lock` и потоковой распаковке ZIP в целевую директорию.

## ADDED Requirements

### Requirement: Distinguish I/O failures from invalid book content
Система MUST отличать ошибки чтения ФС (блокировка файла антивирусом/ридером, `PermissionDenied`) от повреждённого формата книги (битый ZIP/FB2). Временная ошибка чтения SHALL не помечать книгу как невалидную и не вызывать её перезапись.

#### Scenario: Existing valid book temporarily unreadable on Windows
- **WHEN** при проверке существующей библиотеки `check_book_file` возвращает `ValidateError::Io`
- **THEN** книга MUST не попадать в `invalid_existing` и MUST не перезаписываться; ошибка фиксируется как I/O-проблема

#### Scenario: Check command reports I/O error separately from invalid book
- **WHEN** выполняется `--check` и файл книги недоступен для чтения из-за прав или блокировки
- **THEN** отчёт SHALL отражать ошибку доступа/I/O, а не статус невалидной книги, чтобы `--from-report` не перекачивал целый файл

### Requirement: Windows-safe paths and short retries for locked files
Генерация имени файла MUST учитывать ограничение Windows `MAX_PATH` (260 символов) относительно длины пути целевой папки, а публикация файла и коллизия `persist_noclobber` SHALL выполнять короткие ретраи при временных блокировках (`ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`).

#### Scenario: Long library path on Windows
- **WHEN** книга с длинным названием сохраняется в директорию длиной > 25 символов на Windows без `LongPathsEnabled`
- **THEN** итоговый путь MUST укладываться в безопасный предел (за счёт усечения `label` по границе UTF-8) либо явно сообщать `PathTooLong`

#### Scenario: Antivirus briefly holds target file during rename
- **WHEN** `persist` / `persist_noclobber` падает с `ERROR_SHARING_VIOLATION` (32) или `ERROR_LOCK_VIOLATION` (33)
- **THEN** система SHALL выполнить до 3 коротких повторных попыток (150мс, 400мс, 1000мс) перед возвратом ошибки `FileLocked`

### Requirement: Narrow directory lock scope and target-dir ZIP staging
Глобальная блокировка `.flibusta.lock` MUST удерживаться только на короткую фазу проверки индекса/`find_existing`, атомарного `persist` и обновления индекса. Распаковка ZIP SHALL выполняться во временный файл внутри `target_dir`, а не в системный `%TEMP%`, с буфером копирования/хэширования не менее 64 КБ.

#### Scenario: Concurrent downloads write to library
- **WHEN** несколько задач (`--jobs N`) одновременно завершают загрузку разных книг
- **THEN** копирование, вычисление SHA-256 и `sync_all` временного файла MUST выполняться без удержания `.flibusta.lock`

#### Scenario: Validating and saving a ZIP archive
- **WHEN** скачана книга в ZIP-архиве
- **THEN** распаковка `.fb2` SHALL происходить в `target_dir` без записи во временную папку ОС `%TEMP%` и без лишнего прохода копирования

### Requirement: Fast lookup before stat and truncated-file guard
Поиск существующей книги MUST фильтровать кандидатов по `book_id` в имени файла до вызова `symlink_metadata`. Индексный `hint.path`, усечённый до 0 байт между сканированием и сохранением, MUST не считаться валидной существующей книгой.

#### Scenario: Book exists truncated to zero bytes
- **WHEN** файл из индекса был усечён до 0 байт между `scan` и `save_inner`
- **THEN** система MUST не пропускать запись, а корректно проверить/восстановить книгу
