# Spec Delta

## Purpose

Определяет единый контракт событий и интерактивной обратной связи между ядром загрузчика, CLI/JSON/JSONL-режимами и опциональным TUI-интерфейсом без дублирования бизнес-логики и без прямой привязки ядра к `stderr`.

## ADDED Requirements

### Requirement: Structured event stream replacing direct stderr output
Ядро утилиты (`pipeline`, `fetch`, `credentials`, `config`) SHALL публиковать прогресс, фазы выполнения, предупреждения, фатальные ошибки и финальную сводку через абстракцию приёмника событий (`EventSink`), а не через прямые вызовы `eprintln!` или запись в `io::stderr()`.

#### Scenario: CLI mode preserves existing stderr output via default sink
- **WHEN** утилита запускается без TUI (стандартный CLI или `--report json|jsonl`)
- **THEN** используется стандартный `StderrEventSink`, воспроизводящий человекочитаемый вывод в `stderr` и оставляющий `stdout` чистым для машинного отчёта

#### Scenario: Slow UI consumer does not deadlock downloads
- **WHEN** TUI-потребитель медленнее потока частых событий прогресса загрузки
- **THEN** публикация прогресса SHALL не блокировать загрузку книг (допускается коалесцирование/дроп промежуточных тиков), а финальные события завершения/ошибки доставляются гарантированно

### Requirement: Decoupled interactive credential and confirmation requests
Ядро SHALL запрашивать повторный ввод логина/пароля и подтверждение сохранения через абстракцию `Interaction`, при этом неинтерактивные режимы используют реализацию, всегда возвращающую отказ (`None` / `false`).

#### Scenario: Wrong password in non-interactive CLI or CI
- **WHEN** при запуске в режиме `NonInteractive` получена ошибка `WrongCredentials`
- **THEN** запрос пароля MUST немедленно вернуть `None`, а процесс завершается с соответствующей ошибкой без зависания

#### Scenario: Concurrent books hit auth failure simultaneously
- **WHEN** несколько параллельных загрузок одновременно сталкиваются с истёкшей сессией или неверным паролем
- **THEN** запрос новых учётных данных через `Interaction` SHALL выполняться один раз на поколение сессии (под `refresh_lock`), а не по разу на каждую книгу

### Requirement: Library entry points support shared context and diagnostics reuse
Библиотечный API SHALL предоставлять точку входа с передачей `EventSink`, `Interaction` и сигнала отмены, сохраняя прежние функции `run` / `run_with` / `run_with_transport` обратно совместимыми. Логика `setup` и `doctor` MUST быть доступна из TUI через публичные функции библиотеки.

#### Scenario: TUI invokes doctor and setup login verification
- **WHEN** пользователь запускает диагностику или проверку учётных данных из TUI
- **THEN** интерфейс SHALL вызывать публичные функции ядра (`run_doctor_with`, `verify_login`, `run_setup_with`) без дублирования HTTP/валидационной логики
