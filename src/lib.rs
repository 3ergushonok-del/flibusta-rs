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
pub mod fetch;
pub mod manifest;
pub mod report;
pub mod resolve;
pub mod session;
pub mod settings;
pub mod setup;
pub mod store;
pub mod transport;
pub mod validate;

mod check;
mod pipeline;

#[cfg(test)]
mod tests;

pub use cli::{Cli, Command, CredentialStoreKind, DoctorArgs, ReportFormat, SetupArgs};
pub use config::{Config, SettingSource, SettingSources};
pub use credentials::{
    CredentialError, CredentialSource, CredentialStore, FileStore, KeyringStore, LoadedCredentials,
    MemoryStore,
};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorConfigView, DoctorReport};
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
pub async fn run_with(cli: Cli, base: &str, output: &mut impl Write) -> io::Result<ExitCode> {
    run_with_transport_inner(cli, base, None, output, true).await
}

/// Ядро запуска с явным базовым URL, инъекцией [`Transport`] и получателем отчёта.
pub async fn run_with_transport(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
) -> io::Result<ExitCode> {
    run_with_transport_inner(cli, base, transport, output, true).await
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
        };
    }
    pipeline::run_with_transport(cli, base, transport, output, base_is_explicit).await
}
