# Релизы flibusta-rs

Релиз привязан к тегу `vX.Y.Z` и версии в `Cargo.toml`/`Cargo.lock`. Всё собирается
автоматически в GitHub Actions из тега; ручная сборка на машине разработчика не нужна.

## Что публикуется

Релиз `vX.Y.Z` (пример для 0.2.0) содержит:

| Платформа | Ассет |
|---|---|
| Linux x86_64 (статический musl) | `flibusta-rs-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz` |
| macOS Intel | `flibusta-rs-vX.Y.Z-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon | `flibusta-rs-vX.Y.Z-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `flibusta-rs-vX.Y.Z-x86_64-pc-windows-msvc.zip` |
| Контрольные суммы | `SHA256SUMS` (SHA-256 всех четырёх архивов) |

В каждом архиве лежат `flibusta-rs` (`.exe` на Windows), `LICENSE` и `README.md`.
Версия в `flibusta-rs --version` совпадает с тегом; в workflow есть guard, который
сверяет тег с версией `Cargo.toml` через `cargo metadata --no-deps`.

## Workflow

- `.github/workflows/ci.yml` — на push в `main` и pull request: `cargo fmt --all -- --check`,
  `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked` на Linux, macOS
  и Windows; отдельная job на Rust 1.88.0 выполняет `cargo check --locked --all-targets`.
- `.github/workflows/release.yml` — на тег `v*.*.*`:
  1. `guard`: проверяет формат тега, совпадение с версией `Cargo.toml` и наличие успешного
     прогона `ci.yml` для того же коммита (без зелёного CI релиз не собирается).
  2. `build`: matrix по четырём платформам; собирает `cargo build --release --locked`,
     запускает дымовой `flibusta-rs --version`, упаковывает архив с `LICENSE`/`README.md`.
  3. `assets`: скачивает все архивы и генерирует `SHA256SUMS`.
  4. `draft-release`: создаёт **черновик** GitHub Release, прикладывает все ассеты и
     `SHA256SUMS`, генерирует заметки и добавляет блок «Как установить».
  5. `publish` (Environment `release`): публикует крейт `cargo publish --locked` с секретом
     `CARGO_REGISTRY_TOKEN`; только после успеха снимает черновик (`--draft=false`).
     Если публикация в crates.io упала, релиз остаётся черновиком, версия не считается
     выпущенной.

## Чек-лист мейнтейнера

1. Убедиться, что `version` в `Cargo.toml` (и корневой пакет в `Cargo.lock`) поднята до
   `X.Y.Z`; упоминания версии в README/доках актуальны.
2. Локально прогнать:

   ```bash
   cargo fmt --all -- --check
   cargo clippy --locked --all-targets -- -D warnings
   cargo test --locked
   cargo build --release --locked
   cargo publish --dry-run --locked
   ```

   (`cargo publish --dry-run --locked --allow-dirty` — если в рабочем дереве есть
   незакоммиченные изменения; в чистом релизном коммите хватает варианта без `--allow-dirty`.)
3. Закоммитить изменения и запушить в `main`; дождаться зелёного CI на Linux, macOS и
   Windows (и MSRV).
4. Убедиться, что в настройках репозитория создан GitHub Environment `release` с ограничением
   на теги (защищённые ветки/теги) и в него добавлен секрет `CARGO_REGISTRY_TOKEN` (токен
   crates.io с правом публикации; значение не печатать и не коммитить). Доступ к окружению
   должен быть только у релизного workflow по тегу.
5. Поставить тег на проверенный коммит и запушить его:

   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

6. Дождаться завершения `Release` workflow. Проверить:
   - четыре архива и `SHA256SUMS` прикреплены к релизу, контрольные суммы сходятся:
     `sha256sum -c SHA256SUMS` (macOS: `shasum -a 256 -c SHA256SUMS`);
   - заметки релиза содержат блок «Как установить» и авто-генерируемые изменения;
   - `curl -fsSL https://crates.io/api/v1/crates/flibusta-rs` показывает версию `X.Y.Z`;
   - `flibusta-rs --version` из архива печатает `flibusta-rs X.Y.Z`.
7. Приёмка на чистой машине (Linux x86_64 без Rust; по возможности Windows/macOS или ВМ):
   скачать архив, сверить SHA-256, распаковать, выполнить `--version`, `setup` на временном
   `HOME`/конфиге, `doctor`, скачать одну книгу по ID. Результаты записать в заметки
   изменения/релиза.
8. При проблеме в релизе: не перезаписывать тег/версию crates.io (нельзя); исправить и
   выпустить следующую версию, при необходимости сделать `cargo yank --version X.Y.Z`.
   Упавший `Release` workflow можно перезапустить для того же тега — артефакты
   пересоберутся из того же коммита.

## Локальная проверка без публикации

- Guard версии (эквивалент шага workflow):

  ```bash
  TAG=v0.2.0
  VERSION="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "flibusta-rs") | .version')"
  test "${TAG#v}" = "$VERSION"
  ```

- Упаковка и дымовой запуск:

  ```bash
  cargo build --release --locked
  ./target/release/flibusta-rs --version
  ```

- Секреты в workflow: `CARGO_REGISTRY_TOKEN` подставляется только в шаге `cargo publish`
  job'а `publish` (Environment `release`); значение никогда не печатается и не хранится
  в репозитории.
