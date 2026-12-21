# Spec Delta

## Purpose

Определяет безопасное хранение и проверку учётных данных, видимость сбоев keyring, ограничение числа попыток ввода пароля и корректное поведение `setup`, `config.toml`, `doctor` и верхнеуровневых CLI-флагов.

## ADDED Requirements

### Requirement: Surface keyring load errors instead of swallowing them
При загрузке учётных данных сбой `KeyringStore::load()` (повреждённый формат, заблокированный keyring, отсутствие Secret Service) MUST не проглатываться молча: причина фиксируется как предупреждение при fallback на legacy-файл либо возвращается в ошибке при отсутствии файла.

#### Scenario: Keyring locked with no legacy credentials file
- **WHEN** keyring возвращает `KeyringUnavailable`, а `~/.flibusta.cred` отсутствует
- **THEN** пользователь SHALL получить сообщение о недоступности keyring и подсказку про `--credential-store file`, а не `Missing("~/.flibusta.cred")`

#### Scenario: Keyring corrupt with legacy file present
- **WHEN** keyring возвращает `KeyringFormat`, а legacy-файл существует
- **THEN** система SHALL явно предупредить о fallback на файл в stderr / `doctor`

### Requirement: Protect passwords in memory and redact debug output
Пароли в памяти (учётные данные, кэш сессии, ввод `setup`) MUST храниться в зануляемом контейнере (`Zeroizing<String>`) и никогда не попадать в `Debug`, логи, отчёты или сообщения об ошибках. Файловый парсер учётных данных MUST сохранять ведущие и хвостовые пробелы пароля.

#### Scenario: Password contains leading or trailing spaces
- **WHEN** пользователь сохраняет пароль `" secret "` в файловое хранилище через `setup`
- **THEN** последующее чтение `parse_creds` SHALL возвращать точный пароль `" secret "` без `.trim()`

#### Scenario: Error or debug formatting of credentials
- **WHEN** структура учётных данных форматируется через `Debug` или формируется сообщение об ошибке входа
- **THEN** значение пароля MUST быть заменено на `[REDACTED]` или отсутствовать

### Requirement: Bounded auth retries and clean EOF handling in setup
Интерактивный ввод пароля в `setup` MUST ограничиваться `MAX_AUTH_ATTEMPTS = 3` попытками при `WrongCredentials` и немедленно завершаться при EOF (`Ctrl-D`), а `--password-stdin` на интерактивном TTY SHALL либо отклоняться с ошибкой, либо читать пароль без эха.

#### Scenario: Three consecutive wrong passwords in setup
- **WHEN** пользователь трижды вводит неверный пароль в интерактивном `setup`
- **THEN** `setup` MUST завершиться с кодом ошибки вместо бесконечного цикла

#### Scenario: EOF during base_url, proxy, or library prompt
- **WHEN** пользователь нажимает `Ctrl-D` (EOF) при ответе на вопрос `setup`
- **THEN** `setup` MUST прервать работу с ненулевым кодом без сохранения конфига и пароля

### Requirement: Preserve user config and honor CLI flags reliably
`setup` MUST не удалять `proxy` при loopback `base_url`, не запекать временные `FLIBUSTA_*` env-переменные в `config.toml` и сохранять текущее хранилище кредов при повторном запуске без `--credential-store`. Верхнеуровневые флаги (`--cred`, `--report json`, `--dry-run`) для `setup`/`doctor`, UTF-8 BOM в `config.toml` и `--check` без `--library` SHALL обрабатываться корректно.

#### Scenario: Re-running setup to update proxy without credential-store
- **WHEN** креды уже сохранены в `~/.flibusta.cred`, и пользователь запускает `setup --proxy http://new:3128 --no-verify`
- **THEN** `setup` MUST не копировать пароль в keyring и не падать при недоступном keyring

#### Scenario: Temporary env variable set during setup
- **WHEN** в окружении задана `FLIBUSTA_PROXY`, а пользователь запускает `setup --library /books`
- **THEN** `config.toml` SHALL сохранять прежний `proxy` из файла (или пустой), а не временное значение из env

#### Scenario: Setup with loopback base_url and configured proxy
- **WHEN** в конфиге настроен `proxy`, а пользователь запускает `setup --base-url http://127.0.0.1:8080`
- **THEN** `setup` MUST не стирать `proxy` молча (либо явно предупредить/сохранить настройку)

#### Scenario: Top-level flags passed with setup or doctor
- **WHEN** пользователь вызывает `--cred /path setup`, `--report json doctor` или `--dry-run setup`
- **THEN** утилита MUST либо применить флаг по назначению, либо явно отклонить несовместимую комбинацию с кодом `2`, но не игнорировать молча

#### Scenario: Config file with UTF-8 BOM or check without library
- **WHEN** `config.toml` начинается с UTF-8 BOM или запускается `--check --library /books` при невалидных сетевых ключах
- **THEN** BOM SHALL корректно игнорироваться, а `--check` без необходимости сети не должен падать на сетевых ключах
