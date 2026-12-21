//! Command-line interface.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Пакетный загрузчик книг с зеркала Флибусты.
///
/// Одна сессия на весь пакет, ретраи с экспоненциальной паузой,
/// раздельные таймауты, проверка целостности и JSON-отчёт.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "flibusta-rs",
    version,
    about,
    subcommand_precedence_over_arg = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Запросы: id книги, название, имя автора или название цикла.
    /// Необязательны при `--from-report` и `--check` (валидируется в runtime).
    #[arg(value_name = "QUERY")]
    pub books: Vec<String>,

    /// Целевая подпапка внутри библиотеки (создаётся при отсутствии)
    #[arg(long, value_name = "SUBDIR")]
    pub dest: Option<String>,

    /// Сколько книг качать одновременно
    #[arg(long, value_name = "N", default_value_t = 3, value_parser = parse_jobs)]
    pub jobs: usize,

    /// Перезаписывать уже существующие файлы
    #[arg(long)]
    pub force: bool,

    /// Только показать план, ничего не качать
    #[arg(long)]
    pub dry_run: bool,

    /// Трактовать запрос как имя автора
    #[arg(long, conflicts_with_all = ["cycle", "title"])]
    pub author: bool,

    /// Трактовать запрос как название цикла
    #[arg(long, conflicts_with_all = ["author", "title"])]
    pub cycle: bool,

    /// Трактовать запрос как название книги
    #[arg(long, conflicts_with_all = ["author", "cycle"])]
    pub title: bool,

    /// Предел количества книг из одного запроса
    #[arg(long, value_name = "N", default_value_t = 50, value_parser = parse_max_books)]
    pub max_books: usize,

    /// Разрешить превышение --max-books
    #[arg(long)]
    pub allow_many: bool,

    /// Формат отчёта: jsonl (поток) или json (одним объектом)
    #[arg(long, value_name = "FORMAT", default_value = "jsonl")]
    pub report: ReportFormat,

    /// Включать подробный объект `detail` (код, категория, подсказка) в ошибки отчёта
    #[arg(long)]
    pub report_verbose: bool,

    /// Каталог библиотеки (переопределяет значение по умолчанию)
    #[arg(long, value_name = "DIR")]
    pub library: Option<PathBuf>,

    /// Файл с учётными данными
    #[arg(long, value_name = "FILE")]
    pub cred: Option<PathBuf>,

    /// Базовый URL зеркала (приоритет выше FLIBUSTA_BASE_URL и значения по умолчанию)
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// URL прокси для статики (приоритет выше FLIBUSTA_PROXY).
    /// Значение никогда не попадает в логи и отчёт.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Файл отчёта прошлого запуска (JSONL или JSON): качать только книги
    /// со статусом failed и повторно разрешать его query_errors
    #[arg(long, value_name = "FILE")]
    pub from_report: Option<PathBuf>,

    /// С --from-report брать все книги отчёта, а не только failed
    #[arg(long, requires = "from_report")]
    pub from_report_all: bool,

    /// Аудит библиотеки без сети: проверить наличие и валидность книг
    /// из --from-report (все id) или из всех файлов целевой папки
    #[arg(long)]
    pub check: bool,

    /// Принудительно запустить интерактивный TUI-интерфейс (ошибка 2 без TTY)
    #[arg(long, conflicts_with = "no_tui")]
    pub tui: bool,

    /// Отключить автозапуск TUI и работать в классическом CLI-режиме
    #[arg(long, conflicts_with = "tui")]
    pub no_tui: bool,

    /// Сохранить JSON/JSONL-отчёт в файл (удобно при активном TUI)
    #[arg(long, value_name = "FILE")]
    pub report_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Мастер первичной настройки: логин, пароль, зеркало, прокси и папка библиотеки
    Setup(SetupArgs),
    /// Самодиагностика: конфиг, зеркало/прокси, авторизация и запись в библиотеку
    Doctor(DoctorArgs),
    /// Интерактивный TUI-интерфейс (требует сборки с `--features tui`)
    Tui,
}

#[derive(Debug, Clone, Args)]
pub struct SetupArgs {
    /// Логин Флибусты
    #[arg(long, value_name = "LOGIN")]
    pub username: Option<String>,

    /// Прочитать пароль из stdin (первая строка, без запроса с терминала)
    #[arg(long)]
    pub password_stdin: bool,

    /// Базовый URL зеркала (по умолчанию — текущий или https://flibusta.is)
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// URL прокси (http/https/socks5/socks5h; пустая строка отключает прокси)
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Каталог библиотеки
    #[arg(long, value_name = "DIR")]
    pub library: Option<PathBuf>,

    /// Сохранить настройки без сетевой проверки зеркала и входа
    #[arg(long)]
    pub no_verify: bool,

    /// Куда сохранить пароль: keyring (по умолчанию) или file (~/.flibusta.cred)
    #[arg(long, value_enum, value_name = "STORE")]
    pub credential_store: Option<CredentialStoreKind>,
}

#[derive(Debug, Clone, Args)]
pub struct DoctorArgs {
    /// Вывести отчёт в JSON
    #[arg(long)]
    pub json: bool,

    /// Файл с учётными данными (переопределяет keyring и ~/.flibusta.cred)
    #[arg(long, value_name = "FILE")]
    pub cred: Option<PathBuf>,

    /// Базовый URL зеркала (переопределяет env и config.toml)
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// URL прокси (переопределяет env и config.toml)
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Каталог библиотеки (переопределяет env и config.toml)
    #[arg(long, value_name = "DIR")]
    pub library: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CredentialStoreKind {
    Keyring,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ReportFormat {
    Jsonl,
    Json,
}

fn parse_jobs(value: &str) -> Result<usize, String> {
    let jobs: usize = value
        .parse()
        .map_err(|_| format!("некорректное значение --jobs: {value}"))?;
    if (1..=64).contains(&jobs) {
        Ok(jobs)
    } else {
        Err(format!("--jobs должен быть от 1 до 64, получено {jobs}"))
    }
}

fn parse_max_books(value: &str) -> Result<usize, String> {
    let max_books: usize = value
        .parse()
        .map_err(|_| format!("некорректное значение --max-books: {value}"))?;
    if (1..=10_000).contains(&max_books) {
        Ok(max_books)
    } else {
        Err(format!(
            "--max-books должен быть от 1 до 10000, получено {max_books}"
        ))
    }
}

/// Извлекает числовой id из строки вида "526549" или "/b/526549/fb2".
///
/// Делегирует разбор в [`crate::resolve::parse_book_id`], чтобы правила
/// валидации схемы, хоста и запрета `0` были едиными.
pub fn parse_book_id(raw: &str) -> Result<u64, String> {
    crate::resolve::parse_book_id(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_plain_id() {
        assert_eq!(parse_book_id("526549").unwrap(), 526549);
    }

    #[test]
    fn parses_link_form() {
        assert_eq!(parse_book_id("/b/526549/fb2").unwrap(), 526549);
        assert_eq!(parse_book_id("/b/463175").unwrap(), 463175);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_book_id("").is_err());
        assert!(parse_book_id("abc").is_err());
        assert!(parse_book_id("/b/xyz").is_err());
        assert!(parse_book_id("123abc").is_err());
        assert!(parse_book_id("0").is_err());
        assert!(parse_book_id("/b/0").is_err());
        assert!(parse_book_id("99999999999999999999999999").is_err());
    }

    #[test]
    fn book_id_must_be_anchored() {
        assert_eq!(
            parse_book_id("https://flibusta.is/b/463175").unwrap(),
            463175
        );
        assert_eq!(
            parse_book_id("http://flibusta.su/b/42/fb2?x=1#frag").unwrap(),
            42
        );
        assert_eq!(parse_book_id("//flibusta.is/b/7").unwrap(), 7);
        assert_eq!(parse_book_id("/b/9?download=1").unwrap(), 9);
        // /b/ в середине произвольного текста — не ссылка.
        assert!(parse_book_id("xxx/b/123").is_err());
        assert!(parse_book_id("текст/b/123").is_err());
        assert!(parse_book_id("/b/123abc").is_err());
        assert!(parse_book_id("https://flibusta.is/book/b/123").is_err());
        assert!(parse_book_id("https://flibusta.is/b/").is_err());
        assert!(parse_book_id("foo://flibusta.is/b/123").is_err());
        assert!(parse_book_id("https:///b/123").is_err());
    }

    #[test]
    fn max_books_and_jobs_are_validated() {
        assert!(Cli::try_parse_from(["flibusta-rs", "1", "--max-books", "0"]).is_err());
        assert!(Cli::try_parse_from(["flibusta-rs", "1", "--max-books", "10001"]).is_err());
        assert!(Cli::try_parse_from(["flibusta-rs", "1", "--jobs", "0"]).is_err());
        assert!(Cli::try_parse_from(["flibusta-rs", "1", "--jobs", "65"]).is_err());
        let cli =
            Cli::try_parse_from(["flibusta-rs", "1", "--max-books", "1", "--jobs", "1"]).unwrap();
        assert_eq!(cli.max_books, 1);
        assert_eq!(cli.jobs, 1);
    }
    #[test]
    fn parses_base_url_and_proxy() {
        let cli = Cli::try_parse_from([
            "flibusta-rs",
            "42",
            "--base-url",
            "https://flibusta.su/",
            "--proxy",
            "http://127.0.0.1:3128",
        ])
        .unwrap();
        assert_eq!(cli.base_url.as_deref(), Some("https://flibusta.su/"));
        assert_eq!(cli.proxy.as_deref(), Some("http://127.0.0.1:3128"));
    }
    #[test]
    fn query_is_optional_with_from_report_or_check() {
        assert!(Cli::try_parse_from(["flibusta-rs", "--check"]).is_ok());
        assert!(Cli::try_parse_from(["flibusta-rs", "--from-report", "r.jsonl"]).is_ok());
        assert!(Cli::try_parse_from(["flibusta-rs", "--from-report-all"]).is_err());
    }

    #[test]
    fn parses_setup_and_doctor_subcommands() {
        let cli = Cli::try_parse_from([
            "flibusta-rs",
            "setup",
            "--username",
            "alice",
            "--password-stdin",
            "--library",
            "/tmp/Books",
            "--no-verify",
            "--credential-store",
            "file",
        ])
        .unwrap();
        let Some(Command::Setup(args)) = cli.command else {
            panic!("expected setup subcommand");
        };
        assert_eq!(args.username.as_deref(), Some("alice"));
        assert!(args.password_stdin);
        assert!(args.no_verify);
        assert_eq!(args.credential_store, Some(CredentialStoreKind::File));
        assert_eq!(
            args.library.as_deref(),
            Some(std::path::Path::new("/tmp/Books"))
        );

        let cli = Cli::try_parse_from([
            "flibusta-rs",
            "doctor",
            "--json",
            "--cred",
            "/tmp/c.cred",
            "--proxy",
            "socks5://127.0.0.1:1080",
        ])
        .unwrap();
        let Some(Command::Doctor(args)) = cli.command else {
            panic!("expected doctor subcommand");
        };
        assert!(args.json);
        assert_eq!(
            args.cred.as_deref(),
            Some(std::path::Path::new("/tmp/c.cred"))
        );
        assert_eq!(args.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));

        // Обычные позиционные запросы и старые флаги не изменились.
        let cli = Cli::try_parse_from([
            "flibusta-rs",
            "--title",
            "--library",
            "/tmp/Books",
            "526549",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.books, vec!["526549"]);

        // Документированный способ скачать книгу с названием-подкомандой.
        let cli = Cli::try_parse_from(["flibusta-rs", "--title", "--", "doctor"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.books, vec!["doctor"]);
        assert!(!cli.report_verbose);

        let cli =
            Cli::try_parse_from(["flibusta-rs", "--report", "json", "--report-verbose", "42"])
                .unwrap();
        assert!(cli.report_verbose);
        assert_eq!(cli.report, ReportFormat::Json);
    }

    #[test]
    fn parses_tui_subcommand_and_flags() {
        let cli = Cli::try_parse_from(["flibusta-rs", "tui"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Tui)));
        assert!(!cli.tui);
        assert!(!cli.no_tui);
        assert!(cli.report_file.is_none());

        let cli = Cli::try_parse_from([
            "flibusta-rs",
            "--tui",
            "--report-file",
            "/tmp/out.jsonl",
            "42",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert!(cli.tui);
        assert!(!cli.no_tui);
        assert_eq!(
            cli.report_file.as_deref(),
            Some(std::path::Path::new("/tmp/out.jsonl"))
        );
        assert_eq!(cli.books, vec!["42"]);

        let cli = Cli::try_parse_from(["flibusta-rs", "--no-tui", "42"]).unwrap();
        assert!(!cli.tui);
        assert!(cli.no_tui);

        assert!(Cli::try_parse_from(["flibusta-rs", "--tui", "--no-tui", "42"]).is_err());

        // Заголовок книги "tui" через `--` не трактуется как подкоманда.
        let cli = Cli::try_parse_from(["flibusta-rs", "--title", "--", "tui"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.books, vec!["tui"]);
    }
}
