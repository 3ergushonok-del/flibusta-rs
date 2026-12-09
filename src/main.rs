//! Тонкий бинарник: парсинг аргументов и вызов библиотеки.

use std::process::ExitCode;

use clap::Parser;
use flibusta_rs::{run, Cli};

#[tokio::main]
async fn main() -> ExitCode {
    let code = match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ошибка записи отчёта: {e}");
            1
        }
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
