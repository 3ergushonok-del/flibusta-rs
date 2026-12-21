//! Библиотека пакетного загрузчика книг с зеркала Флибусты.
//!
//! Бинарник `flibusta-rs` — тонкая обёртка: парсит аргументы и вызывает
//! [`run`]. Ядро ([`run_with`] / [`run_with_transport`]) принимает готовый
//! [`Cli`], базовый URL зеркала, опциональный [`Transport`] и writer отчёта,
//! поэтому транспортный слой заменяется моком в тестах и при встраивании.

pub mod cli;
pub mod config;
pub mod credentials;
pub mod doctor;
pub mod errors;
pub mod events;
pub mod fetch;
pub mod manifest;
pub mod report;
pub mod resolve;
pub mod session;
pub mod settings;
pub mod setup;
pub mod store;
pub mod transport;
#[cfg(feature = "tui")]
pub mod tui;
pub mod validate;

mod check;
mod pipeline;

#[cfg(test)]
mod tests;

pub use cli::{Cli, Command, CredentialStoreKind, DoctorArgs, ReportFormat, SetupArgs};
pub use config::{Config, SettingSource, SettingSources};
pub use credentials::{
    CredentialError, CredentialSource, CredentialStore, CredentialWarning, Credentials, FileStore,
    KeyringStore, LoadedCredentials, MemoryStore,
};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorConfigView, DoctorReport};
pub use events::{
    AuthFailureReason, BookPhase, CancelController, CancelSignal, ChannelEventSink, EventReceiver,
    EventSink, Interaction, NonInteractive, QueryState, RunContext, RunEvent, RunPhase,
    SilentEventSink, StderrEventSink,
};
pub use manifest::{ManifestBook, ParsedReport};
pub use report::{
    BookReport, CheckBook, CheckReport, CheckStatus, ErrorKind, PlanBook, QueryFailure, Status,
    Summary,
};
pub use settings::FileConfig;
pub use transport::{
    ChunkStream, HttpTransport, MockTransport, ResponseMeta, StreamResponse, TextResponse,
    Transport, TransportError,
};

use std::{
    io::{self, Write},
    sync::Arc,
};

/// Код возврата запуска (0 — успех, 1 — частичный провал, 2 — конфигурация).
pub type ExitCode = i32;

/// Точка входа библиотеки: запуск с разобранным CLI, отчёт — в stdout,
/// зеркало и прокси берутся из CLI/env/конфигурации по умолчанию.
pub async fn run(cli: Cli) -> io::Result<ExitCode> {
    run_with_transport_inner(cli, session::BASE, None, &mut io::stdout(), false).await
}

/// Ядро запуска с явным базовым URL и получателем отчёта (тесты, embedders).
/// Для подкоманд `setup` и `doctor` переданные `base` и `transport` не
/// применяются — используйте флаги CLI или вызывайте `setup::run_setup` /
/// `doctor::run_doctor` напрямую.
pub async fn run_with(cli: Cli, base: &str, output: &mut impl Write) -> io::Result<ExitCode> {
    run_with_transport_inner(cli, base, None, output, true).await
}

/// Ядро запуска с явным базовым URL, инъекцией [`Transport`] и получателем отчёта.
/// Для подкоманд `setup` и `doctor` переданные `base` и `transport` не
/// применяются — используйте флаги CLI или вызывайте `setup::run_setup` /
/// `doctor::run_doctor` напрямую.
pub async fn run_with_transport(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
) -> io::Result<ExitCode> {
    run_with_transport_inner(cli, base, transport, output, true).await
}

/// Ядро запуска с явным [`RunContext`] (`EventSink`, `Interaction`, `CancelSignal`).
pub async fn run_with_context(
    cli: &Cli,
    base: Option<&str>,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    ctx: &RunContext,
) -> io::Result<ExitCode> {
    pipeline::run_with_transport_context(cli, base, transport, output, ctx).await
}

/// Определяет, нужно ли запускать интерактивный TUI для переданных аргументов и терминала.
///
/// Возвращает `Err(...)` (exit code `2`), если пользователь явно указал `--tui`
/// или подкоманду `tui`, но терминал недоступен (не TTY или `TERM=dumb`), либо
/// `--tui` передан вместе с несовместимой подкомандой `setup`/`doctor`.
pub fn should_use_tui(
    cli: &Cli,
    stdin_is_tty: bool,
    stdout_is_tty: bool,
    term: Option<&str>,
) -> Result<bool, String> {
    let tty_ok = stdin_is_tty
        && stdout_is_tty
        && !term.is_some_and(|t| t.trim().eq_ignore_ascii_case("dumb"));
    if let Some(command) = &cli.command {
        return match command {
            cli::Command::Tui => {
                if tty_ok {
                    Ok(true)
                } else {
                    Err("ошибка: подкоманда tui требует интерактивный терминал (TTY; для CLI используйте --no-tui)".to_string())
                }
            }
            cli::Command::Setup(_) | cli::Command::Doctor(_) => {
                if cli.tui {
                    Err(
                        "ошибка: флаг --tui не поддерживается подкомандами setup/doctor"
                            .to_string(),
                    )
                } else {
                    Ok(false)
                }
            }
        };
    }
    if cli.tui {
        if tty_ok {
            return Ok(true);
        }
        return Err("ошибка: флаг --tui требует интерактивный терминал (TTY; уберите --tui или добавьте --no-tui)".to_string());
    }
    if cli.no_tui || cli.dry_run || cli.check || cli.report == ReportFormat::Json {
        return Ok(false);
    }
    Ok(tty_ok)
}

fn check_incompatible_subcommand_flags(
    cli: &Cli,
    subcommand: &str,
    allow_report_json: bool,
) -> Option<String> {
    let mut bad = Vec::new();
    if cli.dry_run {
        bad.push("--dry-run");
    }
    if cli.force {
        bad.push("--force");
    }
    if cli.check {
        bad.push("--check");
    }
    if cli.from_report.is_some() {
        bad.push("--from-report");
    }
    if cli.from_report_all {
        bad.push("--from-report-all");
    }
    if cli.dest.is_some() {
        bad.push("--dest");
    }
    if cli.author {
        bad.push("--author");
    }
    if cli.cycle {
        bad.push("--cycle");
    }
    if cli.title {
        bad.push("--title");
    }
    if cli.allow_many {
        bad.push("--allow-many");
    }
    if cli.report_verbose {
        bad.push("--report-verbose");
    }
    if cli.tui {
        bad.push("--tui");
    }
    if cli.no_tui {
        bad.push("--no-tui");
    }
    if cli.report_file.is_some() {
        bad.push("--report-file");
    }
    if !allow_report_json && cli.report == ReportFormat::Json {
        bad.push("--report json");
    }
    if subcommand == "setup" && cli.cred.is_some() {
        bad.push("--cred");
    }
    if !cli.books.is_empty() {
        bad.push("QUERY");
    }
    if bad.is_empty() {
        None
    } else {
        Some(format!(
            "ошибка: флаги {} не поддерживаются подкомандой {subcommand}",
            bad.join(", ")
        ))
    }
}

async fn run_with_transport_inner(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    base_is_explicit: bool,
) -> io::Result<ExitCode> {
    if cli.command.is_some() {
        let command = cli.command.clone().expect("checked above");
        return match command {
            cli::Command::Setup(mut args) => {
                if let Some(msg) = check_incompatible_subcommand_flags(&cli, "setup", false) {
                    eprintln!("{msg}");
                    return Ok(2);
                }
                if args.base_url.is_none() {
                    args.base_url = cli.base_url.clone();
                }
                if args.proxy.is_none() {
                    args.proxy = cli.proxy.clone();
                }
                if args.library.is_none() {
                    args.library = cli.library.clone();
                }
                setup::run_setup(&args, output, &mut io::stderr()).await
            }
            cli::Command::Doctor(mut args) => {
                if let Some(msg) = check_incompatible_subcommand_flags(&cli, "doctor", true) {
                    eprintln!("{msg}");
                    return Ok(2);
                }
                if cli.report == ReportFormat::Json {
                    args.json = true;
                }
                if args.cred.is_none() {
                    args.cred = cli.cred.clone();
                }
                if args.base_url.is_none() {
                    args.base_url = cli.base_url.clone();
                }
                if args.proxy.is_none() {
                    args.proxy = cli.proxy.clone();
                }
                if args.library.is_none() {
                    args.library = cli.library.clone();
                }
                doctor::run_doctor(&args, output).await
            }
            cli::Command::Tui => {
                #[cfg(feature = "tui")]
                {
                    let base_opt = base_is_explicit.then(|| base.to_string());
                    tui::run_tui(cli, base_opt, transport).await
                }
                #[cfg(not(feature = "tui"))]
                {
                    eprintln!(
                        "ошибка: бинарник собран без поддержки TUI (пересоберите с --features tui)"
                    );
                    Ok(2)
                }
            }
        };
    }
    pipeline::run_with_transport(cli, base, transport, output, base_is_explicit).await
}

#[cfg(test)]
mod tui_mode_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn should_use_tui_respects_tty_term_and_flags() {
        let normal = Cli::parse_from(["flibusta-rs", "42"]);
        assert_eq!(
            should_use_tui(&normal, true, true, Some("xterm-256color")),
            Ok(true)
        );
        assert_eq!(
            should_use_tui(&normal, false, true, Some("xterm")),
            Ok(false)
        );
        assert_eq!(
            should_use_tui(&normal, true, false, Some("xterm")),
            Ok(false)
        );
        assert_eq!(should_use_tui(&normal, true, true, Some("dumb")), Ok(false));

        let no_tui = Cli::parse_from(["flibusta-rs", "--no-tui", "42"]);
        assert_eq!(
            should_use_tui(&no_tui, true, true, Some("xterm")),
            Ok(false)
        );

        let json = Cli::parse_from(["flibusta-rs", "--report", "json", "42"]);
        assert_eq!(should_use_tui(&json, true, true, Some("xterm")), Ok(false));

        let dry = Cli::parse_from(["flibusta-rs", "--dry-run", "42"]);
        assert_eq!(should_use_tui(&dry, true, true, Some("xterm")), Ok(false));

        let check = Cli::parse_from(["flibusta-rs", "--check"]);
        assert_eq!(should_use_tui(&check, true, true, Some("xterm")), Ok(false));

        let doctor = Cli::parse_from(["flibusta-rs", "doctor"]);
        assert_eq!(
            should_use_tui(&doctor, true, true, Some("xterm")),
            Ok(false)
        );

        let setup = Cli::parse_from(["flibusta-rs", "setup"]);
        assert_eq!(should_use_tui(&setup, true, true, Some("xterm")), Ok(false));

        let explicit_tui = Cli::parse_from(["flibusta-rs", "--tui", "42"]);
        assert_eq!(
            should_use_tui(&explicit_tui, true, true, Some("xterm")),
            Ok(true)
        );
        assert!(should_use_tui(&explicit_tui, false, true, Some("xterm")).is_err());
        assert!(should_use_tui(&explicit_tui, true, true, Some("dumb")).is_err());

        let tui_cmd = Cli::parse_from(["flibusta-rs", "tui"]);
        assert_eq!(
            should_use_tui(&tui_cmd, true, true, Some("xterm")),
            Ok(true)
        );
        assert!(should_use_tui(&tui_cmd, true, false, Some("xterm")).is_err());
    }
}
