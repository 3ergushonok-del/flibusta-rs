# flibusta-rs

Пакетный загрузчик книг в формате FB2 с зеркала Флибусты на Rust (CLI и библиотека).

Работает в **одной HTTP-сессии на весь пакет** вместо повторной авторизации на каждую книгу, поддерживает поиск по ID, автору, циклу и названию, `Range`-докачку, валидацию XML/ZIP, SHA-256 контрольные суммы, машиночитаемые отчёты (`JSONL` / `JSON`) и оффлайн-аудит библиотеки. Для обычного пользователя есть готовые релизные сборки без Rust, мастер первичной настройки `setup` и самодиагностика `doctor`.

---

## Возможности

- **Готовая установка без компилятора**: релизные архивы для Linux x86_64, macOS x86_64/arm64 и Windows x86_64, `SHA256SUMS`, а также `cargo install flibusta-rs`.
- **Мастер настройки `setup`**: логин/пароль (без эха), зеркало, прокси и папка библиотеки; проверка зеркала и входа до сохранения, безопасное хранение пароля в системном keyring (Keychain / Windows Credential Manager / Secret Service) с явным fallback в файл `0600`.
- **Конфиг без флагов**: несекретные настройки в `config.toml`, приоритет «CLI > env > конфиг > значения по умолчанию», полная совместимость со старыми флагами и `~/.flibusta.cred`.
- **Самодиагностика `doctor`**: проверяет конфиг и источники значений, DNS/TCP/TLS/HTTP-доступность зеркала (напрямую или через прокси), Cloudflare, вход и запись в папку библиотеки; текстовый и `--json` вывод, секреты маскируются.
- **Одна сессия на весь запуск и между запусками**: общий cookie-jar, скоординированное переобновление при истечении авторизации и приватный кеш cookie, чтобы повторный запуск не логинился заново, пока сессия Флибусты жива.
- **Универсальные запросы**: числовые ID (`526549`), ссылки (`/b/526549`, `https://.../b/526549/fb2`), поиск по автору (`--author`), циклу (`--cycle`), названию (`--title`) или автоопределение типа запроса.
- **Разрешение неоднозначности (D10)**: детерминированный отбор лучшего издания при совпадении названий с сохранением разных томов.
- **Устойчивость к сбоям сети**: экспоненциальный backoff с джиттером и поддержкой `Retry-After` (потолок 60 с), распознавание Cloudflare-заглушек, раздельные бюджеты попыток и таймаутов.
- **Прокси и безопасность**: поддержка `http`, `https`, `socks5` и `socks5h`, автоматический обход прокси для loopback-адресов (`127.0.0.1`, `localhost`, `::1`), защита от SSRF в редиректах (`Location`) и от path traversal при сохранении файлов. Пароль и userinfo прокси не попадают в stdout/stderr/отчёты; cookie сохраняются только в приватном файле сессии (`0600` на Unix).
- **Целостность и докачка**: буферизация через `.part.staging` и возобновление прерванных загрузок через `book-<id>.part` (`Range: bytes=...`), распаковка `.zip` (stored/deflate) с защитой от zip-bomb, проверка структуры FB2 (UTF-8 / UTF-16 / Windows-1251), атомарная запись через временный файл и расчёт `sha256`.
- **Автоматизация и аудит**: режимы `--dry-run`, `--from-report` (возобновление по отчёту прошлого запуска) и оффлайн-проверка `--check` без сетевых запросов.

---

## Установка

### Готовые сборки без Rust

Каждый релиз `vX.Y.Z` публикует архивы (внутри — бинарник `flibusta-rs`, `LICENSE` и `README.md`) и файл `SHA256SUMS`:

| ОС и архитектура | Файл релиза |
|---|---|
| Linux x86_64 (статический musl) | `flibusta-rs-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz` |
| macOS Intel (x86_64) | `flibusta-rs-vX.Y.Z-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon (arm64) | `flibusta-rs-vX.Y.Z-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `flibusta-rs-vX.Y.Z-x86_64-pc-windows-msvc.zip` |

Скачайте архив и `SHA256SUMS` со страницы релиза и **сверьте контрольную сумму** до запуска.

**Linux:**

```bash
VERSION=0.2.0
ARCHIVE=flibusta-rs-v${VERSION}-x86_64-unknown-linux-musl.tar.gz
curl -LO "https://github.com/3ergushonok-del/flibusta-rs/releases/download/v${VERSION}/${ARCHIVE}"
curl -LO "https://github.com/3ergushonok-del/flibusta-rs/releases/download/v${VERSION}/SHA256SUMS"
grep " ${ARCHIVE}$" SHA256SUMS | sha256sum -c -
tar -xzf "$ARCHIVE"
install -d "$HOME/.local/bin"
install -m 755 flibusta-rs "$HOME/.local/bin/flibusta-rs"
export PATH="$HOME/.local/bin:$PATH"   # можно добавить в ~/.bashrc или ~/.zshrc
flibusta-rs --version
```

**macOS:**

```bash
VERSION=0.2.0
# Для Apple Silicon используйте aarch64-apple-darwin, для Intel — x86_64-apple-darwin.
ARCHIVE=flibusta-rs-v${VERSION}-aarch64-apple-darwin.tar.gz
curl -LO "https://github.com/3ergushonok-del/flibusta-rs/releases/download/v${VERSION}/${ARCHIVE}"
curl -LO "https://github.com/3ergushonok-del/flibusta-rs/releases/download/v${VERSION}/SHA256SUMS"
grep " ${ARCHIVE}$" SHA256SUMS | shasum -a 256 -c -
tar -xzf "$ARCHIVE"
install -d "$HOME/.local/bin"
install -m 755 flibusta-rs "$HOME/.local/bin/flibusta-rs"
export PATH="$HOME/.local/bin:$PATH"
flibusta-rs --version
# Если Gatekeeper заблокировал скачанный из браузера файл:
# xattr -d com.apple.quarantine "$HOME/.local/bin/flibusta-rs"
```

**Windows (PowerShell):**

```powershell
$Version = "0.2.0"
$Archive = "flibusta-rs-v$Version-x86_64-pc-windows-msvc.zip"
$Base = "https://github.com/3ergushonok-del/flibusta-rs/releases/download/v$Version"
Invoke-WebRequest "$Base/$Archive" -OutFile $Archive
Invoke-WebRequest "$Base/SHA256SUMS" -OutFile SHA256SUMS
$expected = (Select-String -Path SHA256SUMS -Pattern ([regex]::Escape($Archive) + '$')).Line.Split()[0]
$actual = (Get-FileHash $Archive -Algorithm SHA256).Hash.ToLower()
if ($actual -ne $expected.ToLower()) { throw "SHA-256 не совпадает" }
Expand-Archive $Archive -DestinationPath "$env:LOCALAPPDATA\Programs\flibusta-rs" -Force
# Добавьте каталог в PATH (для текущего пользователя) и откройте новый терминал:
$bin = "$env:LOCALAPPDATA\Programs\flibusta-rs"
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ($userPath -notlike "*$bin*") {
    [Environment]::SetEnvironmentVariable("Path", "$userPath;$bin", "User")
}
& "$bin\flibusta-rs.exe" --version
```

На Windows сборка не подписана: SmartScreen может показать предупреждение — файл можно запустить через «Подробнее → Выполнить в любом случае», предварительно сверив SHA-256. На macOS неподписанный бинарник может потребовать `xattr -d com.apple.quarantine`. Подпись/нотаризация — отдельная задача вне текущего релиза.

**Другие платформы** (Linux arm64, Windows arm64 и т.п.) готовых сборок не имеют. Используйте `cargo install` или сборку из исходников ниже либо запуск через `cargo` на машине с Rust.

### Cargo и сборка из исходников

Требуется Rust **1.88+** (см. `rust-version` в `Cargo.toml`).

```bash
# Установка опубликованной версии (версия совпадает с последним релизом)
cargo install flibusta-rs --version 0.2.0 --locked

# Либо из репозитория
git clone https://github.com/3ergushonok-del/flibusta-rs.git
cd flibusta-rs
cargo build --release --locked
cargo install --path . --locked
```

Собранный бинарник: `target/release/flibusta-rs` (на Windows — `target\release\flibusta-rs.exe`).

Процесс выпуска для мейнтейнеров (версия, тег, CI, crates.io, секреты) описан в [docs/RELEASING.md](docs/RELEASING.md).

---

## Первый запуск

После установки запустите мастер — он спросит логин и пароль (ввод пароля не отображается), предложит текущие значения зеркала, прокси и папки библиотеки, проверит доступность зеркала и вход и только после успеха сохранит настройки:

```bash
flibusta-rs setup
```

Неинтерактивный вариант (для скриптов; пароль передаётся одной строкой в stdin и не попадает в аргументы процесса):

```bash
printf '%s\n' "$FLIBUSTA_PASSWORD" | flibusta-rs setup \
  --username my_login --password-stdin \
  --base-url https://flibusta.is \
  --library "$HOME/Books"

# Автоматизация без сетевой проверки (формат значений всё равно валидируется)
printf '%s\n' "$FLIBUSTA_PASSWORD" | flibusta-rs setup \
  --username my_login --password-stdin --library "$HOME/Books" --no-verify
```

Повторный `setup` сохраняет незатронутые настройки: можно изменить только прокси (или только папку/зеркало), логин, пароль и остальные значения останутся прежними. Если обязательных данных нет и терминал недоступен, команда завершается ошибкой и ничего не записывает. Пароль никогда не печатается в stdout/stderr.

Где хранится пароль:

- По умолчанию — в системном хранилище: macOS Keychain, Windows Credential Manager, Linux Secret Service (keyring).
- Если системное хранилище недоступно, в интерактивном режиме мастер **явно спросит разрешение** записать пароль в `~/.flibusta.cred` с правами `0600`; в неинтерактивном режиме нужно явно указать `--credential-store file` (иначе команда завершится ошибкой, не меняя настройки).
- Уже существующий `~/.flibusta.cred` и флаг `--cred <FILE>` продолжают работать без миграции. Приоритет источников: `--cred <FILE>` > сохранённый в keyring пароль > `~/.flibusta.cred`.

Проверьте окружение после настройки:

```bash
flibusta-rs doctor
flibusta-rs 526549
```

---

## Конфигурация

Несекретные настройки (зеркало, прокси, папка библиотеки) `setup` сохраняет в `config.toml`. Пароль Флибусты в этом файле не хранится, но там может быть прокси с логином/паролем, поэтому файл создаётся атомарно с правами `0600` на Unix.

Путь по умолчанию (через `ProjectDirs`, организация `3ergushonok`, приложение `flibusta-rs`):

- Linux: `$XDG_CONFIG_HOME/flibusta-rs/config.toml` или `~/.config/flibusta-rs/config.toml`
- macOS: `~/Library/Application Support/ru.3ergushonok.flibusta-rs/config.toml`
- Windows: `%APPDATA%\3ergushonok\flibusta-rs\config\config.toml`

Другой файл можно указать переменной `FLIBUSTA_CONFIG=/path/to/config.toml`.

Кеш сессии (cookie Флибусты) хранится рядом с `config.toml` или в кеш-каталоге `ProjectDirs`:

- Linux: `$XDG_CACHE_HOME/flibusta-rs/session.cookies` или `~/.cache/flibusta-rs/session.cookies`
- macOS: `~/Library/Caches/ru.3ergushonok.flibusta-rs/session.cookies`
- Windows: `%LOCALAPPDATA%\3ergushonok\flibusta-rs\cache\session.cookies`

Если задан `FLIBUSTA_CONFIG`, файл сессии создаётся рядом с ним (`session.cookies`). Переменная `FLIBUSTA_SESSION_FILE` задаёт путь явно. Файл создаётся атомарно с правами `0600` на Unix; при истечении сессии утилита автоматически выполняет вход заново.

Пример `config.toml`:

```toml
base_url = "https://flibusta.is"
proxy = "socks5://127.0.0.1:1080"
library = "/home/user/Books"
```

Допустимые ключи: `base_url` (`http://` или `https://` без пути/query/fragment/учётных данных), `proxy` (`http://`, `https://`, `socks5://`, `socks5h://`; может содержать логин/пароль) и `library` (непустой путь к папке библиотеки). Неизвестные ключи и значения неверного типа отвергаются с сообщением с указанием файла и ключа; значения и пароли из файла в текст ошибки не попадают.

### Приоритет настроек

| Параметр | Приоритет 1 (CLI) | Приоритет 2 (env) | Приоритет 3 (config.toml) | Значение по умолчанию |
|---|---|---|---|---|
| Зеркало | `--base-url <URL>` | `FLIBUSTA_BASE_URL` | `base_url` | `https://flibusta.is` |
| Прокси (статика/клиент) | `--proxy <URL>` | `FLIBUSTA_PROXY` | `proxy` | — (без прокси) |
| Библиотека | `--library <DIR>` | `FLIBUSTA_LIBRARY` | `library` | `~/Books` |
| Конфиг | — | `FLIBUSTA_CONFIG` | — | путь ProjectDirs |
| Учётные данные | `--cred <FILE>` | — | keyring → `~/.flibusta.cred` | — |

Особенности:
- Допустимые схемы прокси: `http`, `https`, `socks5`, `socks5h`. Значение прокси (включая логин/пароль) никогда не выводится в `stderr`, `stdout`, диагностику и отчёты; в выводе `doctor`/`setup` прокси показывается как `схема://хост:порт`.
- Если эффективный базовый URL указывает на loopback (`127.0.0.1`, `localhost`, `::1`), прокси автоматически отключается.
- `--proxy ""` или `proxy = ""` в `config.toml` отключает прокси; пустые `FLIBUSTA_PROXY`/`FLIBUSTA_LIBRARY` считаются незаданными (действуют config/значения по умолчанию).
- Флаги `--base-url`, `--proxy`, `--library`, `--cred` и формат отчётов не изменились по сравнению с 0.1.x.

### Учётные данные

Старый формат `~/.flibusta.cred` (или файл из `--cred <FILE>`) продолжает поддерживаться:

```ini
FLIBUSTA_USER=your_login
FLIBUSTA_PASS=your_password
```

На Linux/macOS рекомендуется ограничить права файла (`chmod 600 ~/.flibusta.cred`); при слишком открытых правах выводится предупреждение. Авторизация нужна только при поиске по тексту и скачивании отсутствующих книг; режимы `--check` и `--dry-run` по ID, а также повторный запуск для книг, уже сохранённых в библиотеке по `[flibusta-ID]`, работают без учётных данных.

---

## Быстрый старт и примеры

### Скачивание по ID и ссылкам

```bash
# Одна книга в подпапку библиотеки
flibusta-rs 526549 --dest "Архив Буресвета"

# Ссылка или путь /b/<id>
flibusta-rs https://flibusta.is/b/526549/fb2

# Пакетная загрузка с указанием параллельности и перезаписи
flibusta-rs 463175 555156 637558 --dest "Архив Буресвета" --jobs 4
flibusta-rs 526549 --force
```

> Если название книги совпадает с `setup` или `doctor`, `clap` трактует слово как подкоманду. Чтобы скачать книгу с таким названием, используйте явный разделитель: `flibusta-rs --title -- setup` (аналогично для `doctor`).

### Поиск по названию, автору и циклу

Без флагов `--title` / `--author` / `--cycle` текстовый запрос проверяется последовательно как **автор -> цикл -> название**:

```bash
# Явный поиск по названию
flibusta-rs "Пепел и сталь" --title

# Книги автора с лимитом выборки
flibusta-rs "Брендон Сандерсон" --author --max-books 10

# Весь цикл (до 100 книг при разрешении лимита)
flibusta-rs "Архив Буресвета" --cycle --max-books 100 --allow-many --dest "Архив Буресвета"
```

Если запрос превышает `--max-books` без флага `--allow-many`, он завершается ошибкой `query_error` только для этого запроса — остальные запросы пакета продолжают обрабатываться.

### План без скачивания (`--dry-run`)

```bash
flibusta-rs "Архив Буресвета" --cycle --dry-run
```

Человекочитаемый план печатается в `stderr`, а JSON-объект плана (`mode`, `total`, `books`, `query_errors`) — в `stdout`.

### Возобновление по отчёту (`--from-report`)

```bash
# Повторить только failed-книги и неразрешённые query_errors
flibusta-rs --from-report prev.jsonl

# Скачать все книги из прошлого отчёта (JSONL или JSON)
flibusta-rs --from-report prev.json --from-report-all
```

### Оффлайн-аудит библиотеки (`--check`)

```bash
# Проверить все FB2-файлы в библиотеке рекурсивно
flibusta-rs --check

# Проверить конкретные ID (или ссылки /b/<id>)
flibusta-rs --check 526549 /b/463175

# Проверить все ID из прошлого отчёта
flibusta-rs --check --from-report prev.jsonl --report json
```

Режим `--check` не обращается к сети и не требует валидной сетевой конфигурации (`FLIBUSTA_PROXY`), а при наличии отсутствующих (`missing`) или повреждённых (`invalid`) книг возвращает код `1`.

---

## Диагностика и FAQ

### `flibusta-rs doctor`

Команда ничего не скачивает и не меняет библиотеку: проверяет конфиг и источники значений, доступность зеркала (DNS/TCP/TLS/HTTP, Cloudflare, прокси), авторизацию (если есть учётные данные) и запись в папку библиотеки (короткая пробная запись временного файла с удалением).

```bash
flibusta-rs doctor
```

Пример текстового вывода (значения ваши):

```text
[ok] config: конфигурация корректна (источники: зеркало=config, прокси=config, библиотека=config)
[ok] network: зеркало https://flibusta.is через прокси socks5://127.0.0.1:1080 доступно
[ok] auth: вход выполнен (системное хранилище (keyring))
[ok] library: папка библиотеки доступна для записи: /home/user/Books
конфигурация:
  зеркало: https://flibusta.is
  прокси: socks5://127.0.0.1:1080
  библиотека: /home/user/Books
  учётные данные: keyring
```

Машиночитаемый вывод для скриптов:

```bash
flibusta-rs doctor --json
```

```json
{
  "ok": true,
  "checks": [
    {"id": "config", "status": "ok", "summary": "конфигурация корректна (источники: зеркало=config, прокси=config, библиотека=config)", "hint": null},
    {"id": "network", "status": "ok", "summary": "зеркало https://flibusta.is через прокси socks5://127.0.0.1:1080 доступно", "hint": null},
    {"id": "auth", "status": "ok", "summary": "вход выполнен (системное хранилище (keyring))", "hint": null},
    {"id": "library", "status": "ok", "summary": "папка библиотеки доступна для записи: /home/user/Books", "hint": null}
  ],
  "config": {
    "base_url": "https://flibusta.is",
    "proxy": "socks5://127.0.0.1:1080",
    "library": "/home/user/Books",
    "credential_source": "keyring"
  }
}
```

Статусы проверок: `ok` — всё хорошо, `fail` — блокирующая проблема (итоговый `ok: false`, код возврата `1`), `skip` — проверка не выполнялась (например, нет учётных данных или сеть недоступна). При любом `fail` `doctor` завершается ненулевым кодом; `doctor --json` всегда печатает валидный JSON. Прокси в выводе всегда маскируется до `схема://хост:порт`, пароли и cookie не выводятся. `doctor` также принимает `--base-url`, `--proxy`, `--library`, `--cred <FILE>` для разовых проверок.

### FAQ: зеркало, прокси и типовые ошибки

- **«Зеркало недоступно» / DNS не разрешается / таймаут.** Проверьте интернет и имя зеркала (`--base-url`), затем укажите прокси: `--proxy http://host:port` (или `socks5://...`) либо перезапустите `flibusta-rs setup` и укажите прокси/другое зеркало. Допустимые зеркала проекта — `flibusta.is` и `flibusta.su` (и их поддомены, если зеркало само на них ссылается).
- **Cloudflare / HTTP 403 / «Just a moment…».** Зеркало заблокировано или требует другой маршрут. Полезно сменить прокси или зеркало; обход капчи/Cloudflare не поддерживается. В отчёте ошибка остаётся с `error_kind: "cloudflare"`.
- **«Неверный логин или пароль» (`error_kind: "login"`).** Проверьте данные: `flibusta-rs setup` (интерактивно или с `--password-stdin`) либо укажите файл `--cred /path/file`. Старый `~/.flibusta.cred` продолжает работать; помните, что `--cred` важнее сохранённого в keyring пароля.
- **Нет прав на запись / книга не сохраняется (`error_kind: "storage"`).** Проверьте путь библиотеки и права: `ls -ld <папка>`; укажите другую папку через `--library` или измените `library` в `config.toml` / перезапустите `setup`. `doctor` покажет точный путь и подсказку.
- **Где хранится пароль?** По умолчанию — в системном keyring; `~/.flibusta.cred` — только явный fallback (`--credential-store file` или подтверждение в интерактивном `setup`). В `config.toml` пароль не хранится.
- **Как отключить прокси?** `--proxy ""`, пустой `FLIBUSTA_PROXY` при отсутствии CLI-флага или `proxy = ""` в `config.toml`; в интерактивном `setup` введите `-`.
- **Почему книга не скачалась в уже сохранённом виде?** Повторный запуск находит файл по `[flibusta-ID]` и пропускает загрузку (`status: "exists"`); для перезаписи используйте `--force`.

---

## Справочник флагов CLI

### Основные флаги

| Флаг | По умолчанию | Описание |
|---|---|---|
| `[QUERY]...` | — | ID, ссылки `/b/<id>`, названия, авторы или циклы (необязательны при `--from-report` или `--check`) |
| `--dest <SUBDIR>` | — | Подпапка внутри `--library` (одиночное безопасное имя каталога; создаётся при отсутствии) |
| `--library <DIR>` | `~/Books` | Корневой каталог библиотеки |
| `--cred <FILE>` | `~/.flibusta.cred` | Файл с `FLIBUSTA_USER` и `FLIBUSTA_PASS` (выше keyring и легаси-файла) |
| `--jobs <N>` | `3` | Число одновременных загрузок (`1..=64`) |
| `--force` | `false` | Перезаписывать уже существующие файлы и сбрасывать старые `.part` |
| `--author` / `--cycle` / `--title` | авто | Явная интерпретация текстовых запросов (взаимоисключающие флаги) |
| `--max-books <N>` | `50` | Максимум книг на один запрос (`1..=10000`) |
| `--allow-many` | `false` | Разрешить превышение `--max-books` |
| `--dry-run` | `false` | Построить и вывести план без скачивания файлов |
| `--report <jsonl\|json>` | `jsonl` | Формат вывода отчёта в `stdout` |
| `--from-report <FILE>` | — | Взять задачи и `query_errors` из отчёта прошлого запуска (JSONL или JSON) |
| `--from-report-all` | `false` | С `--from-report`: брать все записи, а не только `failed` |
| `--check` | `false` | Оффлайн-аудит наличия и валидности FB2 |
| `--base-url <URL>` | `https://flibusta.is` | Базовый URL зеркала |
| `--proxy <URL>` | — | URL прокси (`http`, `https`, `socks5`, `socks5h`) |

### Подкоманды

`flibusta-rs setup`:

| Флаг | Описание |
|---|---|
| `--username <LOGIN>` | Логин Флибусты |
| `--password-stdin` | Прочитать пароль из stdin (первая строка) |
| `--base-url <URL>` | Базовый URL зеркала |
| `--proxy <URL>` | URL прокси; пустая строка отключает прокси |
| `--library <DIR>` | Каталог библиотеки |
| `--no-verify` | Сохранить без сетевой проверки (формат значений проверяется) |
| `--credential-store <keyring\|file>` | Куда сохранить пароль (по умолчанию keyring; файл — `~/.flibusta.cred` с правами `0600`) |

`flibusta-rs doctor`:

| Флаг | Описание |
|---|---|
| `--json` | Вывод в JSON (`ok`, `checks[]`, `config`) |
| `--cred <FILE>` | Файл учётных данных для проверки |
| `--base-url <URL>` | Проверить зеркало-переопределение |
| `--proxy <URL>` | Проверить прокси-переопределение |
| `--library <DIR>` | Проверить папку библиотеки-переопределение |

---

## Выбор издания (правило D10)

Когда по названию находится несколько вариантов одного произведения, книги сортируются по убыванию приоритета:

1. Точное совпадение нормализованного названия с запросом.
2. Более короткое нормализованное название (отсекаются суффиксы вроде сборников и расширенных изданий).
3. Наличие пометки перевода в квадратных скобках (`[...]`).
4. Более короткое исходное название.
5. Более новый `id` (большее числовое значение).

---

## Хранение файлов, лимиты и докачка

- **Имена файлов**:
  - без серии: `Автор — Название [flibusta-ID].fb2`
  - с серией: `Автор — Название (Цикл · книга N) [flibusta-ID].fb2`
- **Повторные запуски**: при поиске в целевом каталоге файлы сопоставляются по `[flibusta-ID]` (поддерживаются расширения `.fb2` в любом регистре); уже скачанные валидные книги пропускаются без сетевых запросов (`status: "exists"`).
- **Ограничения валидации и архивов**:
  - Максимум на одну HTTP-загрузку: **64 МиБ**.
  - Максимум на распакованный FB2: **128 МиБ**.
  - Для ZIP-архивов: не более **512** записей и **256 МиБ** суммарно распакованных данных; при битом первом `.fb2` проверяется следующий `.fb2` в архиве.
- **Частичные закачки**: данные пишутся через `book-<id>.part.staging` в `book-<id>.part`. При обрыве повторный запуск отправляет `Range: bytes=<offset>-` и дописывает только при `206 Partial Content` с валидным `Content-Range`. После успешной валидации и атомарной публикации `.part` удаляется.

---

## Формат отчёта и коды возврата

`stdout` зарезервирован строго под машиночитаемый отчёт, а прогресс (`[i/N] id <pct>%`), подсказки и предупреждения выводятся в `stderr`.

### Режим загрузки (`jsonl` / `json`)

- **Запись книги**: `id`, `status` (`ok` | `exists` | `failed`), `path`, `bytes`, `attempts`, `sha256` (для `ok`), `error`, `error_kind`.
- **Ошибка запроса**: `query`, `error`, `error_kind`.
- **Сводка (`summary`)**: `total`, `ok`, `exists`, `failed`, `unresolved_queries`, `login_count`.
- **Классы ошибок (`error_kind`)**: `network`, `status`, `cloudflare`, `validation`, `login`, `storage`, `other`.
- **Ранний фатал** (при `--report json`): единый объект `{"mode":"fatal","error_kind":...,"error":...}` в `stdout`.
- В человекочитаемый вывод (`stderr`) для типовых ошибок добавляется одна подсказка (проверить прокси/зеркало, выполнить `setup`/указать `--cred`, проверить права на библиотеку); поля отчёта и `error_kind` при этом не меняются.

### Режим аудита (`--check`)

- Записи по книгам с полями `id`, `status` (`present` | `missing` | `invalid`), `path`, `error`.
- Итоговая сводка с полями `mode: "check"`, `total`, `present`, `missing`, `invalid`.

### Коды возврата

| Код | Значение |
|---|---|
| `0` | Все книги скачаны или уже присутствуют, план построен, либо при `--check` все книги `present`; `setup`/`doctor` успешны |
| `1` | Частичный сбой: есть ошибки поиска/загрузки, либо `--check` обнаружил `missing`/`invalid` книги, либо `doctor` нашёл `fail` |
| `2` | Ошибка конфигурации/CLI, пустой план (ни один запрос не разрешился), отказ авторизации при необходимости входа или ошибка `setup` |

---

## Библиотечный API и архитектура

Крейт можно встраивать в другие Rust-программы и тестировать без реальной сети через трейт `Transport`:

- `flibusta_rs::run(cli)` — запуск с дефолтным зеркалом и выводом в `stdout`.
- `flibusta_rs::run_with(cli, base, output)` — запуск с явным `base` и произвольным `impl Write`.
- `flibusta_rs::run_with_transport(cli, base, transport, output)` — запуск с внедрением `Option<Arc<dyn Transport>>` (например, `MockTransport`).
- `settings::FileConfig`, `credentials::CredentialStore` (`KeyringStore`, `FileStore`, `MemoryStore`), `doctor::run_doctor`, `setup::run_setup` — конфигурация, хранилище секретов и подкоманды для встраивания/тестов.

### Структура модулей

| Модуль | Ответственность |
|---|---|
| `src/main.rs` | Тонкий CLI-entrypoint (`Cli::parse()` -> `run()`) |
| `src/lib.rs` | Публичный фасад и реэкспорты (`Cli`, `Config`, `Transport`, модели отчёта) |
| `src/cli.rs` | Описание аргументов `clap`, подкоманды `setup`/`doctor` |
| `src/pipeline.rs` | Оркестрация запуска, разрешение запросов, конкурентные закачки с таймаутами, подсказки |
| `src/check.rs` | Оффлайн-аудит `--check` |
| `src/settings.rs` | `FileConfig` (`config.toml`), путь ProjectDirs/`FLIBUSTA_CONFIG`, атомарная запись `0600` |
| `src/config.rs` | Приоритеты CLI > env > config > defaults, валидация URL/путей, маскирование прокси |
| `src/credentials.rs` | `CredentialStore`: keyring, легаси-файл `0600`, in-memory fake; приоритет `--cred` > keyring > файл |
| `src/setup.rs` | Мастер первичной настройки, проверка входа до сохранения, явный fallback в файл |
| `src/doctor.rs` | Самодиагностика конфига/сети/авторизации/библиотеки, JSON и текст |
| `src/transport.rs` | Трейт `Transport`, `HttpTransport` (reqwest), `MockTransport`, декодирование `windows-1251` |
| `src/session.rs` | Сессия, cookie-jar, логин и детектирование Cloudflare |
| `src/resolve.rs` | Классификация запросов, парсеры HTML (поиск, автор, серия) и правило D10 |
| `src/fetch.rs` | Потоковая загрузка, `Range`-resume, `.part.staging`, ретраи, SSRF-фильтр редиректов |
| `src/validate.rs` | Распаковка ZIP с лимитами, проверка FB2 XML и извлечение метаданных |
| `src/store.rs` | Сканирование библиотеки по ID, блокировка `.flibusta.lock`, атомарная публикация |
| `src/manifest.rs` | Разбор JSON / JSONL отчётов прошлых запусков для `--from-report` и `--check` |
| `src/report.rs` | Структуры отчётов (`BookReport`, `CheckReport`, `Plan`, `Summary`, `FatalReport`) |

---

### Интерактивный TUI (`--features tui`)

Опциональный терминальный интерфейс на `ratatui` + `crossterm` выключен по умолчанию, чтобы минимальный CLI-бинарник не увеличивался:

```bash
# Сборка и запуск с поддержкой TUI
cargo build --release --locked --features tui
flibusta-rs tui
flibusta-rs --tui --report-file run.jsonl 526549
```

- При отсутствии TTY (pipe/CI) или `TERM=dumb` утилита автоматически работает в CLI-режиме; явный `--tui` или подкоманда `tui` без TTY завершаются с кодом `2`.
- `--no-tui` принудительно отключает автозапуск TUI; `--report json`, `--dry-run`, `--check`, `setup` и `doctor` никогда не открывают TUI автоматически.
- `--report-file <FILE>` сохраняет JSON/JSONL-отчёт в файл, не затрагивая `stdout` (alt-screen).
- Горячие клавиши: `1..5` / `Tab` / `Shift+Tab` — вкладки (Очередь, Лог, Ошибки, Doctor, Настройки), `n` / `Enter` на вкладке «Очередь» — новая загрузка (введите ID книги, несколько ID через пробел или поисковый запрос), `j`/`k` (`↑`/`↓`) — навигация, `f` — фильтр лога (`All`/`Warn`/`Error`), `r`/`R` — повтор выбранной / всех `Retryable`-ошибок, `d` — запуск `doctor`, `s` — проверка и сохранение настроек, `q` / `Ctrl+C` — корректное завершение (повторный `Ctrl+C` — немедленный выход), `?` — справка.

---

## Тестирование и проверки

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
```

CI (GitHub Actions) выполняет эти проверки на Linux, macOS и Windows; дополнительная job проверяет MSRV Rust 1.88.0. Локально бинарник можно запустить как `cargo run -- ...`, а `setup`/`doctor` на временном конфиге — с `FLIBUSTA_CONFIG=/tmp/config.toml`.

---

## Лицензия

[MIT](LICENSE)
