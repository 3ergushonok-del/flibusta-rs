//! Аудит библиотеки `--check`: оффлайн-проверка наличия и валидности FB2.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    path::Path,
};

use crate::{
    cli::{Cli, ReportFormat},
    pipeline::fatal,
    report::{self, CheckBook, CheckReport, CheckStatus, CheckSummary, ErrorKind},
    resolve, store, validate, ExitCode,
};

/// Разбирает позиционные `QUERY` для `--check` (только ID или ссылки `/b/<id>`).
fn parse_filter_ids(queries: &[String]) -> Result<Vec<u64>, String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::with_capacity(queries.len());
    for raw in queries {
        let id = resolve::parse_book_id(raw)?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn check_one(id: u64, stored: Option<&store::StoredBook>) -> CheckBook {
    match stored {
        Some(stored_book) => {
            // Передаём &Path напрямую, чтобы не потерять не-UTF-8 имена через display().
            let path_str = stored_book.path.display().to_string();
            match validate::check_book_file(&stored_book.path) {
                Ok(()) => CheckBook {
                    id,
                    status: CheckStatus::Present,
                    path: Some(path_str),
                    error: None,
                    error_kind: None,
                },
                Err(error @ validate::ValidateError::Io(_)) => {
                    // Временная I/O-ошибка (блокировка AV/ридером, права) получает
                    // статус `io_error` вместо `invalid`, чтобы `--from-report` не
                    // перекачивал и не перезаписывал потенциально целую книгу.
                    let msg = format!("ошибка чтения (I/O): {error}");
                    eprintln!("предупреждение: книга {id} ({path_str}): {msg}");
                    CheckBook {
                        id,
                        status: CheckStatus::IoError,
                        path: Some(path_str),
                        error: Some(msg),
                        error_kind: Some(ErrorKind::Storage),
                    }
                }
                Err(error) => CheckBook {
                    id,
                    status: CheckStatus::Invalid,
                    path: Some(path_str),
                    error: Some(error.to_string()),
                    error_kind: Some(error.kind()),
                },
            }
        }
        None => CheckBook {
            id,
            status: CheckStatus::Missing,
            path: None,
            error: None,
            error_kind: None,
        },
    }
}

/// Оффлайн-аудит целевой папки библиотеки без чтения сетевой конфигурации.
pub(crate) fn run_check(
    library: &Path,
    cli: &Cli,
    manifest_ids: &[u64],
    output: &mut impl Write,
) -> io::Result<ExitCode> {
    let filter_ids = match parse_filter_ids(&cli.books) {
        Ok(ids) => ids,
        Err(error) => {
            return fatal(
                output,
                cli.report,
                ErrorKind::Validation,
                format!("в режиме --check поддерживаются только числовые id или ссылки /b/<id>: {error}"),
            );
        }
    };

    let target = match store::target_dir(library, cli.dest.as_deref()) {
        Ok(target) => target,
        Err(error) => {
            return fatal(
                output,
                cli.report,
                ErrorKind::Validation,
                format!("ошибка конфигурации: {error}"),
            );
        }
    };
    if !target.is_dir() {
        return fatal(
            output,
            cli.report,
            ErrorKind::Storage,
            format!("библиотека не найдена: {}", target.display()),
        );
    }
    let stored = match store::list_books(&target) {
        Ok(stored) => stored,
        Err(error) => {
            return fatal(
                output,
                cli.report,
                ErrorKind::Storage,
                format!(
                    "не удалось прочитать библиотеку {}: {error}",
                    target.display()
                ),
            );
        }
    };
    let by_id: HashMap<u64, store::StoredBook> = stored.into_iter().collect();
    let expected: Vec<u64> = if cli.from_report.is_some() {
        if filter_ids.is_empty() {
            manifest_ids.to_vec()
        } else {
            // Позиционный фильтр — явный запрос пользователя: проверяем эти id
            // даже если их нет в манифесте (тогда они попадут в missing).
            filter_ids
        }
    } else if !filter_ids.is_empty() {
        filter_ids
    } else {
        let mut ids: Vec<u64> = by_id.keys().copied().collect();
        ids.sort_unstable();
        ids
    };

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8)
        .min(expected.len().max(1));
    let mut books = Vec::with_capacity(expected.len());
    if workers <= 1 || expected.len() <= 2 {
        for &id in &expected {
            books.push(check_one(id, by_id.get(&id)));
        }
    } else {
        let next = std::sync::atomic::AtomicUsize::new(0);
        let mut results: Vec<Option<CheckBook>> = (0..expected.len()).map(|_| None).collect();
        let slots = std::sync::Mutex::new(&mut results);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= expected.len() {
                        break;
                    }
                    let id = expected[idx];
                    let entry = check_one(id, by_id.get(&id));
                    slots.lock().unwrap_or_else(|p| p.into_inner())[idx] = Some(entry);
                });
            }
        });
        books.extend(results.into_iter().flatten());
    }

    let mut present = 0usize;
    let mut missing = 0usize;
    let mut invalid = 0usize;
    let mut io_errors = 0usize;
    for book in &books {
        match book.status {
            CheckStatus::Present => present += 1,
            CheckStatus::Missing => missing += 1,
            CheckStatus::Invalid => invalid += 1,
            CheckStatus::IoError => io_errors += 1,
        }
    }
    let report = CheckReport {
        mode: "check",
        total: books.len(),
        present,
        missing,
        invalid,
        io_errors,
        books,
    };
    let code = report.exit_code();

    if cli.report == ReportFormat::Json {
        serde_json::to_writer_pretty(&mut *output, &report)?;
        writeln!(output)?;
        output.flush()?;
    } else {
        for book in &report.books {
            report::emit_line(output, book)?;
        }
        report::emit_line(
            output,
            &CheckSummary {
                mode: "check",
                total: report.total,
                present: report.present,
                missing: report.missing,
                invalid: report.invalid,
                io_errors: report.io_errors,
            },
        )?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const VALID_FB2: &str = "<FictionBook><description><title-info><author><nickname>A</nickname></author><book-title>T</book-title></title-info></description><body><p>ok</p></body></FictionBook>";

    #[test]
    fn check_filters_by_positional_queries_and_supports_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
        std::fs::write(dir.path().join("B — T [flibusta-43].fb2"), b"broken").unwrap();

        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--check",
            "--report",
            "json",
            "42",
            "/b/44",
            "42",
        ]);
        let mut out = Vec::new();
        let code = run_check(dir.path(), &cli, &[], &mut out).unwrap();
        assert_eq!(code, 1);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["total"], 2);
        assert_eq!(value["present"], 1);
        assert_eq!(value["missing"], 1);
        assert_eq!(value["invalid"], 0);
        assert_eq!(value["books"][0]["id"], 42);
        assert_eq!(value["books"][0]["status"], "present");
        assert_eq!(value["books"][1]["id"], 44);
        assert_eq!(value["books"][1]["status"], "missing");

        // В режиме jsonl выводятся строки книг и финальная строка итога.
        let cli_jsonl = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--check",
            "42",
        ]);
        let mut out_jsonl = Vec::new();
        let code = run_check(dir.path(), &cli_jsonl, &[], &mut out_jsonl).unwrap();
        assert_eq!(code, 0);
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&out_jsonl)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 42);
        assert_eq!(lines[0]["status"], "present");
        assert_eq!(lines[1]["mode"], "check");
        assert_eq!(lines[1]["present"], 1);
    }

    #[test]
    fn check_rejects_non_id_positional_query() {
        let dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--check",
            "--report",
            "json",
            "не книга",
        ]);
        let mut out = Vec::new();
        let code = run_check(dir.path(), &cli, &[], &mut out).unwrap();
        assert_eq!(code, 2);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["mode"], "fatal");
        assert_eq!(value["error_kind"], "validation");
    }

    #[tokio::test]
    async fn check_mode_skips_network_config_validation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--base-url",
            "ftp://invalid-for-http",
            "--proxy",
            "ftp://invalid-proxy",
            "--check",
            "--report",
            "json",
        ]);
        let mut out = Vec::new();
        let code = crate::run_with(cli, "invalid mirror URL", &mut out)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["present"], 1);
    }

    #[cfg(windows)]
    #[test]
    fn check_does_not_mark_locked_file_as_invalid() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("A — T [flibusta-42].fb2");
        std::fs::write(&path, VALID_FB2).unwrap();
        // Эксклюзивная блокировка без share_mode имитирует антивирус/ридер.
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--check",
            "--report",
            "json",
        ]);
        let mut out = Vec::new();
        let code = run_check(dir.path(), &cli, &[], &mut out).unwrap();
        assert_eq!(code, 1);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["invalid"], 0);
        assert_eq!(value["present"], 0);
        assert_eq!(value["io_errors"], 1);
        assert_eq!(value["books"][0]["status"], "io_error");
        assert_eq!(value["books"][0]["error_kind"], "storage");
        assert!(value["books"][0]["error"]
            .as_str()
            .is_some_and(|e| e.contains("I/O")));
    }
}
