//! Библиотека пакетного загрузчика книг с зеркала Флибусты.
//!
//! Бинарник `flibusta-rs` — тонкая обёртка: парсит аргументы и вызывает
//! [`run`]. Ядро ([`run_with`] / [`run_with_transport`]) принимает готовый
//! [`Cli`], базовый URL зеркала, опциональный [`Transport`] и writer отчёта,
//! поэтому транспортный слой заменяется моком в тестах и при встраивании.

pub mod cli;
pub mod config;
pub mod fetch;
pub mod manifest;
pub mod report;
pub mod resolve;
pub mod session;
pub mod store;
pub mod transport;
pub mod validate;

mod check;
mod pipeline;

#[cfg(test)]
mod tests;

pub use cli::{Cli, ReportFormat};
pub use config::Config;
pub use manifest::{ManifestBook, ParsedReport};
pub use report::{
    BookReport, CheckBook, CheckReport, CheckStatus, ErrorKind, PlanBook, QueryFailure, Status,
    Summary,
};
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
    run_with_transport(cli, session::BASE, None, &mut io::stdout()).await
}

/// Ядро запуска с явным базовым URL и получателем отчёта (тесты, embedders).
pub async fn run_with(cli: Cli, base: &str, output: &mut impl Write) -> io::Result<ExitCode> {
    run_with_transport(cli, base, None, output).await
}

/// Ядро запуска с явным базовым URL, инъекцией [`Transport`] и получателем отчёта.
pub async fn run_with_transport(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
) -> io::Result<ExitCode> {
    pipeline::run_with_transport(cli, base, transport, output).await
}
