//! Тонкий бинарник: парсинг аргументов, выбор режима (CLI / TUI) и вызов библиотеки.

use std::{
    io::{self, IsTerminal},
    process::ExitCode,
};

use clap::Parser;
use flibusta_rs::{run, should_use_tui, Cli, Command};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let term = std::env::var("TERM").ok();
    let use_tui = match should_use_tui(
        &cli,
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        term.as_deref(),
    ) {
        Ok(value) => value,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };

    let explicit_tui = cli.tui || matches!(cli.command, Some(Command::Tui));
    let result = if use_tui {
        #[cfg(feature = "tui")]
        {
            flibusta_rs::tui::run_tui(cli, None, None).await
        }
        #[cfg(not(feature = "tui"))]
        {
            if explicit_tui {
                eprintln!(
                    "ошибка: бинарник собран без поддержки TUI (пересоберите с --features tui)"
                );
                return ExitCode::from(2);
            }
            run(cli).await
        }
    } else {
        let _ = explicit_tui;
        run(cli).await
    };

    let code = match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ошибка записи отчёта: {e}");
            1
        }
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
