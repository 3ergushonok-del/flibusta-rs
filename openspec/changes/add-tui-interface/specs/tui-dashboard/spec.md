# Spec Delta

## Purpose

Определяет поведение опционального интерактивного TUI-интерфейса (`ratatui` + `crossterm` под Cargo feature `tui`): безопасное управление терминалом, авто-fallback в CLI, экраны MVP (Очередь, Лог, модалка пароля) и v0.3 (Ошибки/Retry, Doctor, Настройки/Setup).

## ADDED Requirements

### Requirement: Optional `tui` Cargo feature and safe CLI fallback
TUI SHALL собираться за опциональным Cargo feature `tui` (`default = []`), не увеличивая минимальный CLI-бинарник. При отсутствии TTY, `TERM=dumb` или явных флагах машинного вывода/разовых команд утилита MUST безопасно работать в CLI-режиме без входа в alt-screen.

#### Scenario: Building without `tui` feature
- **WHEN** проект собирается с `cargo build` (дефолтные features)
- **THEN** зависимости `ratatui` и `crossterm` MUST не компилироваться и не входить в бинарник

#### Scenario: Automatic fallback when stdout or stdin is not a TTY
- **WHEN** пользователь запускает команду в пайпе/CI или с `TERM=dumb` без явного `--tui`
- **THEN** утилита SHALL автоматически работать в CLI-режиме без инициализации TUI

#### Scenario: Explicit `--tui` without TTY
- **WHEN** пользователь явно передаёт `--tui` при отсутствии TTY
- **THEN** утилита MUST завершиться с кодом `2` и понятным сообщением об ошибке

#### Scenario: Machine report and single-shot subcommands never auto-launch TUI
- **WHEN** переданы `--report json`, `--report jsonl`, `--dry-run`, `--check`, `setup` или `doctor`
- **THEN** TUI MUST не запускаться автоматически; при явном запуске TUI с `--report-file <PATH>` отчёт пишется в файл

### Requirement: Terminal restoration and cooperative graceful shutdown
Вход в TUI SHALL включать raw mode, alternate screen и скрытие курсора через guard с гарантированным восстановлением терминала при нормальном выходе, ошибке или панике. Первое нажатие `Ctrl+C` / `q` MUST инициировать graceful shutdown с ожиданием активного сохранения файла.

#### Scenario: Panic occurs while TUI is active
- **WHEN** внутри TUI-потока возникает `panic!`
- **THEN** idempotent panic hook MUST восстановить raw mode, покинуть alternate screen и вернуть курсор до вывода сообщения о панике

#### Scenario: First and second Ctrl+C in TUI
- **WHEN** пользователь нажимает `Ctrl+C` (или `q`) во время скачивания
- **THEN** по первому сигналу прекращаются новые загрузки и завершается текущее сохранение файла с восстановлением терминала; по второму `Ctrl+C` выполняется немедленный выход с восстановлением терминала

### Requirement: MVP screens — Queue, Event Log, and secure password modal
MVP-версия TUI SHALL предоставлять неблокирующий экран очереди/прогресса загрузок, кольцевой лог событий с фильтрацией и модальное окно повторного ввода логина/пароля с маскированием ввода, хранением в `Zeroizing<String>` и счётчиком попыток (не более 3).

#### Scenario: Live progress updates in queue screen
- **WHEN** скачиваются книги в пакете
- **THEN** экран «Очередь» SHALL отображать список книг, текущий статус, байты/прогресс, активные счётчики (`ok`/`exists`/`failed`/`active`) и статус сессии без блокировки рендера

#### Scenario: Interactive re-auth modal on wrong password
- **WHEN** ядро запрашивает учётные данные из-за `WrongCredentials` или истёкшей сессии
- **THEN** поверх текущего экрана SHALL открыться модалка с маской `•••••`, причиной отказа, счётчиком попыток (`1/3`) и опцией сохранения в keyring/файл; `Enter` отправляет данные, `Esc` отменяет

#### Scenario: Event log filtering
- **WHEN** пользователь переключается на вкладку лога событий и включает фильтр `Warn` или `Error`
- **THEN** отображаются только записи соответствующего уровня из кольцевого буфера (лимит 2000 записей)

### Requirement: Starting a new download from the TUI Queue screen
Экран «Очередь» SHALL позволять пользователю без выхода из TUI ввести ID книги, несколько ID через пробел или поисковый запрос и запустить новую загрузку. Ввод SHALL открываться по `n` или `Enter` на вкладке «Очередь»; `Enter` в модалке запускает пайплайн с введёнными запросами, `Esc` закрывает модалку без запуска.

#### Scenario: User starts a new download from the Queue screen
- **WHEN** пользователь нажимает `n` (или `Enter`) на вкладке «Очередь», вводит один или несколько ID книг либо поисковый запрос и нажимает `Enter`
- **THEN** TUI SHALL сбросить результаты предыдущего запуска, запустить pipeline с введёнными запросами и отображать прогресс, события и ошибки на экранах «Очередь», «Лог» и «Ошибки»

#### Scenario: Empty query or cancellation
- **WHEN** пользователь нажимает `Enter` с пустым вводом или `Esc` в модалке новой загрузки
- **THEN** при пустом вводе модалка SHALL остаться открытой с подсказкой, а по `Esc` SHALL закрыться без запуска загрузки

### Requirement: v0.3 screens — Errors/Retry, Doctor, and Setup/Settings
Релиз v0.3 TUI SHALL расширить интерфейс экранами ошибок с выборочным/массовым повтором (`r`/`R`), диагностики `doctor` (`d`) и редактирования настроек/проверки входа (маскируя прокси и переиспользуя существующий `save_file_config` и `verify_login`).

#### Scenario: Retry failed retryable books from Errors screen
- **WHEN** пользователь нажимает `r` на выбранной ошибке или `R` на вкладке «Ошибки»
- **THEN** TUI SHALL повторно запустить загрузку выбранной книги или всех книг с ошибками, допускающими повтор

#### Scenario: Viewing Doctor report and saving Settings
- **WHEN** пользователь открывает вкладки `Doctor` или `Setup/Settings`
- **THEN** отображаются реальные проверки `DoctorReport` (config, network, auth, library) и форма настроек с маскированным прокси и проверкой входа перед сохранением
