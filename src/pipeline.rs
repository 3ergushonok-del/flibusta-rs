//! Пайплайн выполнения: конфигурация, разрешение запросов, план и закачка.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use fs2::FileExt;
use futures_util::{stream, StreamExt};
use tokio::{
    sync::watch,
    time::{self, Instant},
};
use zeroize::Zeroizing;

use crate::{
    check,
    cli::{Cli, ReportFormat},
    config::{self, Config, ConfigError},
    credentials::{self, CredentialStore, Credentials, KeyringStore},
    errors::{self, ErrorCode, ErrorDetail},
    events::{BookPhase, CancelSignal, EventSink, QueryState, RunContext, RunEvent, RunPhase},
    fetch::{self, Fetcher},
    manifest,
    report::{self, BookReport, ErrorKind, PlanBook, QueryFailure, Summary},
    resolve::{self, Candidate, QueryKind},
    session::{Session, Timeouts},
    store,
    transport::Transport,
    validate, ExitCode,
};

const EXIT_CONFIG: ExitCode = 2;

#[derive(Clone, Copy)]
enum Intent {
    Auto,
    Author,
    Cycle,
    Title,
}

/// Внутренняя структурированная ошибка пайплайна (сохраняет `ErrorKind`
/// для обратной совместимости и `ErrorDetail` для `--report-verbose`).
#[derive(Debug, Clone)]
struct PipeError {
    message: String,
    kind: ErrorKind,
    detail: Box<ErrorDetail>,
}

impl PipeError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let message = message.into();
        let detail = ErrorDetail::from_code(code, message.clone());
        Self {
            message,
            kind: detail.kind,
            detail: Box::new(detail),
        }
    }

    fn with_kind(code: ErrorCode, kind: ErrorKind, message: impl Into<String>) -> Self {
        let message = message.into();
        let mut detail = ErrorDetail::from_code(code, message.clone());
        detail.kind = kind;
        Self {
            message,
            kind,
            detail: Box::new(detail),
        }
    }

    fn from_detail(message: impl Into<String>, detail: ErrorDetail) -> Self {
        Self {
            message: message.into(),
            kind: detail.kind,
            detail: Box::new(detail),
        }
    }

    fn from_io(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }
}

fn validate_error_code(error: &validate::ValidateError) -> ErrorCode {
    match error {
        validate::ValidateError::NotABook => ErrorCode::InvalidBook,
        validate::ValidateError::NoFb2InArchive => ErrorCode::NoFb2InArchive,
        validate::ValidateError::BadArchive(_) => ErrorCode::BadArchive,
        validate::ValidateError::TooLarge => ErrorCode::TooLarge,
        validate::ValidateError::BadFb2(_) => ErrorCode::BadFb2,
        validate::ValidateError::Io(e) => errors::classify_io_error(e).to_error_code(),
    }
}

fn attach_book_detail(
    report: BookReport,
    detail: Option<ErrorDetail>,
    verbose: bool,
) -> BookReport {
    if verbose {
        if let Some(detail) = detail {
            return report.with_detail(detail);
        }
    }
    report
}

fn make_query_failure(raw: String, err: PipeError, verbose: bool) -> QueryFailure {
    let failure = QueryFailure::new(raw, err.message, err.kind);
    if verbose {
        failure.with_detail(*err.detail)
    } else {
        failure
    }
}

/// Ранний фатал (до плана): сообщение в stderr, а при `--report json` —
/// единый JSON {mode:fatal,error_kind,error} в stdout; всегда код 2.
pub(crate) fn fatal(
    output: &mut impl Write,
    format: ReportFormat,
    kind: ErrorKind,
    message: String,
) -> io::Result<ExitCode> {
    eprintln!("{message}");
    emit_hint(kind);
    if format == ReportFormat::Json {
        serde_json::to_writer_pretty(&mut *output, &report::FatalReport::new(kind, message))?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(EXIT_CONFIG)
}

fn clone_query_failures(items: &[QueryFailure]) -> Vec<QueryFailure> {
    items
        .iter()
        .map(|q| QueryFailure {
            query: q.query.clone(),
            error: q.error.clone(),
            error_kind: q.error_kind,
            detail: q.detail.clone(),
        })
        .collect()
}

enum ReportTarget<'a, W: Write> {
    Writer(&'a mut W),
    File(io::BufWriter<std::fs::File>),
}

impl<W: Write> Write for ReportTarget<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Writer(w) => w.write(buf),
            Self::File(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Writer(w) => w.flush(),
            Self::File(f) => f.flush(),
        }
    }
}

fn open_report_target<'a, W: Write>(
    report_file: Option<&Path>,
    output: &'a mut W,
) -> io::Result<ReportTarget<'a, W>> {
    match report_file {
        Some(path) => {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            let file = std::fs::File::create(path)?;
            Ok(ReportTarget::File(io::BufWriter::new(file)))
        }
        None => Ok(ReportTarget::Writer(output)),
    }
}

fn fatal_with_detail(
    output: &mut impl Write,
    format: ReportFormat,
    verbose: bool,
    events: &dyn EventSink,
    err: PipeError,
) -> io::Result<ExitCode> {
    events.emit(RunEvent::Fatal {
        error: (*err.detail).clone(),
    });
    if format == ReportFormat::Json {
        let mut report = report::FatalReport::new(err.kind, err.message);
        if verbose {
            report = report.with_detail(*err.detail);
        }
        serde_json::to_writer_pretty(&mut *output, &report)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(EXIT_CONFIG)
}

fn fatal_validation(
    output: &mut impl Write,
    format: ReportFormat,
    verbose: bool,
    events: &dyn EventSink,
    message: String,
) -> io::Result<ExitCode> {
    fatal_with_detail(
        output,
        format,
        verbose,
        events,
        PipeError::new(ErrorCode::ConfigInvalid, message),
    )
}

fn fatal_storage(
    output: &mut impl Write,
    format: ReportFormat,
    verbose: bool,
    events: &dyn EventSink,
    io_err: &io::Error,
    message: String,
) -> io::Result<ExitCode> {
    let code = errors::classify_io_error(io_err).to_error_code();
    fatal_with_detail(
        output,
        format,
        verbose,
        events,
        PipeError::from_io(code, message),
    )
}

fn plan_book_from_candidate(candidate: &Candidate) -> PlanBook {
    PlanBook {
        id: candidate.id,
        title: candidate.title.clone(),
        author: candidate.author.clone(),
        order: candidate.order,
    }
}

/// Защищённая обёртка учётных данных: пароль затирается при drop и скрывается в Debug.
#[derive(Clone)]
struct CachedCreds {
    username: String,
    password: Zeroizing<String>,
}

impl std::fmt::Debug for CachedCreds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedCreds")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

impl CachedCreds {
    fn from_pair((username, password): (String, String)) -> Self {
        Self {
            username,
            password: Zeroizing::new(password),
        }
    }

    fn as_pair(&self) -> (String, String) {
        (self.username.clone(), (*self.password).clone())
    }

    fn to_credentials(&self) -> Credentials {
        Credentials::new(self.username.clone(), (*self.password).clone())
    }
}

/// Кэшированный однократный результат `config::load_creds`.
enum CredCache {
    Loaded(CachedCreds),
    Failed { message: String, missing: bool },
}

fn load_creds_once<'a>(
    cache: &'a mut Option<CredCache>,
    cfg: &Config,
    keyring: &dyn CredentialStore,
) -> &'a CredCache {
    cache.get_or_insert_with(|| {
        let explicit = cfg.cred_explicit.then_some(cfg.cred.as_path());
        match credentials::load_credentials(explicit, &cfg.cred, keyring) {
            Ok(loaded) => CredCache::Loaded(CachedCreds::from_pair(loaded.into_pair())),
            Err(error) => CredCache::Failed {
                message: format!("ошибка конфигурации: {error}"),
                missing: error.is_missing(),
            },
        }
    })
}

/// Одна конкретная подсказка для типовой ошибки (в stderr, без изменения
/// машинного `error_kind` и формата JSON/JSONL-отчётов).
pub(crate) fn error_hint(kind: ErrorKind) -> Option<&'static str> {
    match kind {
        ErrorKind::Network => Some(
            "проверьте доступность зеркала (DNS/сеть): укажите прокси (--proxy) или другое зеркало (--base-url)",
        ),
        ErrorKind::Cloudflare => Some(
            "зеркало закрыто Cloudflare/защитой: попробуйте рабочий прокси (--proxy) или другое зеркало (--base-url)",
        ),
        ErrorKind::Login => Some(
            "проверьте логин и пароль: выполните flibusta-rs setup или укажите файл через --cred <FILE>",
        ),
        ErrorKind::Storage => Some(
            "проверьте путь библиотеки и права на запись (--library)",
        ),
        ErrorKind::Status | ErrorKind::Validation | ErrorKind::Other => None,
    }
}

pub(crate) fn emit_hint(kind: ErrorKind) {
    if let Some(hint) = error_hint(kind) {
        eprintln!("подсказка: {hint}");
    }
}

fn build_session(
    cfg: &Config,
    deferred_base_error: Option<&ConfigError>,
    timeouts: Timeouts,
    transport: Option<&Arc<dyn Transport>>,
) -> Result<Session, PipeError> {
    if let Some(err) = deferred_base_error {
        return Err(PipeError::new(
            ErrorCode::ConfigInvalid,
            format!("ошибка конфигурации: {err}"),
        ));
    }
    let result =
        match transport {
            Some(custom) => Session::with_transport(&cfg.base_url, timeouts, Arc::clone(custom)),
            None => Session::new_with_proxy(&cfg.base_url, timeouts, cfg.proxy.as_deref()).map(
                |session| match crate::session::default_cookie_file() {
                    Some(path) => session.with_cookie_file(path),
                    None => session,
                },
            ),
        };
    result.map_err(|error| {
        PipeError::from_detail(
            format!("ошибка конфигурации: {error}"),
            error.error_detail(),
        )
    })
}

async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    while cancel.changed().await.is_ok() {
        if *cancel.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// Основная точка входа пайплайна с явным [`RunContext`] (события, взаимодействие, отмена).
#[allow(dead_code)]
pub async fn run_with_transport_context(
    cli: &Cli,
    base: Option<&str>,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    ctx: &RunContext,
) -> io::Result<ExitCode> {
    let base_is_explicit = base.is_some();
    let base = base.unwrap_or(crate::session::BASE);
    run_with_transport_context_inner(cli, base, transport, output, base_is_explicit, ctx).await
}

pub(crate) async fn run_with_transport(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    base_is_explicit: bool,
) -> io::Result<ExitCode> {
    let (cancel_ctrl, cancel_signal) = CancelSignal::channel();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_ctrl.cancel();
        }
    });
    let ctx = RunContext::cli().with_cancel(cancel_signal);
    let result =
        run_with_transport_context_inner(&cli, base, transport, output, base_is_explicit, &ctx)
            .await;
    signal_task.abort();
    result
}

#[allow(dead_code)]
pub(crate) async fn run_with_transport_cancel(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    base_is_explicit: bool,
    cancel_rx: watch::Receiver<bool>,
) -> io::Result<ExitCode> {
    let ctx = RunContext::cli().with_cancel(CancelSignal::from(cancel_rx));
    run_with_transport_context_inner(&cli, base, transport, output, base_is_explicit, &ctx).await
}

async fn run_with_transport_context_inner(
    cli: &Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    base_is_explicit: bool,
    ctx: &RunContext,
) -> io::Result<ExitCode> {
    let events = ctx.events.as_ref();
    let mut cancel_rx = ctx
        .cancel
        .as_watch()
        .unwrap_or_else(|| watch::channel(false).1);
    let verbose = cli.report_verbose;
    events.emit(RunEvent::PhaseChanged(RunPhase::Config));
    let intent = if cli.author {
        Intent::Author
    } else if cli.cycle {
        Intent::Cycle
    } else if cli.title {
        Intent::Title
    } else {
        Intent::Auto
    };
    if !(1..=64).contains(&cli.jobs) {
        return fatal_validation(
            output,
            cli.report,
            verbose,
            events,
            format!(
                "ошибка: --jobs должен быть от 1 до 64, получено {}",
                cli.jobs
            ),
        );
    }
    if !(1..=10_000).contains(&cli.max_books) {
        return fatal_validation(
            output,
            cli.report,
            verbose,
            events,
            format!(
                "ошибка: --max-books должен быть от 1 до 10000, получено {}",
                cli.max_books
            ),
        );
    }
    if cli.books.is_empty() && cli.from_report.is_none() && !cli.check {
        return fatal_validation(
            output,
            cli.report,
            verbose,
            events,
            "ошибка: нужен QUERY, --from-report или --check".to_string(),
        );
    }

    let mut manifest_candidates = Vec::new();
    let mut manifest_queries: Vec<String> = Vec::new();
    let mut manifest_ids: Vec<u64> = Vec::new();
    if let Some(report_path) = &cli.from_report {
        match manifest::load_report(report_path) {
            Ok(parsed) => {
                manifest_candidates = manifest::select_for_download(&parsed, cli.from_report_all);
                manifest_ids = manifest::all_book_ids(&parsed);
                manifest_queries = parsed.query_errors;
            }
            Err(error) => {
                return fatal_validation(
                    output,
                    cli.report,
                    verbose,
                    events,
                    format!(
                        "ошибка: не удалось прочитать отчёт {}: {error}",
                        report_path.display()
                    ),
                );
            }
        }
    }

    // Открываем `--report-file` ПОСЛЕ чтения `--from-report`, чтобы не усечь вход.
    let mut report_out = match open_report_target(cli.report_file.as_deref(), output) {
        Ok(target) => target,
        Err(error) => {
            return fatal_storage(
                output,
                cli.report,
                verbose,
                events,
                &error,
                format!("не удалось создать файл отчёта: {error}"),
            );
        }
    };

    // Аудит --check полностью оффлайновый: не валидируем URL и прокси.
    if cli.check {
        let library = match config::library_dir_configured(cli.library.as_deref()) {
            Ok(library) => library,
            Err(error) => {
                return fatal_validation(
                    &mut report_out,
                    cli.report,
                    verbose,
                    events,
                    format!("ошибка конфигурации: {error}"),
                );
            }
        };
        let code = check::run_check(&library, cli, &manifest_ids, &mut report_out)?;
        report_out.flush()?;
        events.emit(RunEvent::PhaseChanged(RunPhase::Done));
        return Ok(code);
    }

    // Зеркало/прокси: CLI > env > дефолт; невалидный URL из CLI/env —
    // ранний фатал до любой сетевой активности (значение прокси в вывод не попадает).
    let mut cfg = match Config::from_options(
        cli.cred.clone(),
        cli.library.clone(),
        cli.base_url.as_deref(),
        cli.proxy.as_deref(),
    ) {
        Ok(cfg) => cfg,
        Err(error) => {
            return fatal_validation(
                &mut report_out,
                cli.report,
                verbose,
                events,
                format!("ошибка конфигурации: {error}"),
            );
        }
    };

    // Явный CLI или непустой FLIBUSTA_BASE_URL переопределяет базовый URL аргумента;
    // иначе нормализуем переданный `base` и синхронизируем с `cfg.base_url`.
    // Невалидный `base` (например, в оффлайн-тестах) откладываем до реального сетевого шага.
    let has_explicit_base = cli.base_url.is_some()
        || std::env::var("FLIBUSTA_BASE_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    let mut deferred_base_error: Option<ConfigError> = None;
    if !has_explicit_base && base_is_explicit {
        match config::normalize_base_url(base) {
            Ok(normalized) => cfg.base_url = normalized,
            Err(error) => deferred_base_error = Some(error),
        }
        // Тестовый/локальный base приходит аргументом, а не через Config: снимаем
        // унаследованный из окружения прокси для loopback-адреса.
        if config::is_loopback_base(&cfg.base_url) {
            cfg.proxy = None;
        }
    }

    // Подпапка проверяется до плана и dry-run: иначе `--dry-run` принимает
    // `--dest ..`, а реальный запуск падает уже после разрешения запросов.
    let target = match store::target_dir(&cfg.library, cli.dest.as_deref()) {
        Ok(target) => target,
        Err(error) => {
            return fatal_validation(
                &mut report_out,
                cli.report,
                verbose,
                events,
                format!("ошибка конфигурации: {error}"),
            );
        }
    };

    let mut seen_queries = HashSet::new();
    let raw_queries: Vec<String> = cli
        .books
        .iter()
        .cloned()
        .chain(manifest_queries)
        .filter(|q| seen_queries.insert(q.trim().to_string()))
        .collect();
    let queries = raw_queries
        .iter()
        .map(|query| resolve::classify(query))
        .collect::<Vec<_>>();

    let timeouts = Timeouts::default();
    let keyring = KeyringStore;
    let mut session = None;
    let mut planned = Vec::new();
    let mut seen = HashSet::new();
    for candidate in manifest_candidates {
        if seen.insert(candidate.id) {
            planned.push(candidate);
        }
    }
    let mut query_errors = Vec::new();
    let mut cached_creds: Option<CredCache> = None;
    let mut resolve_login_tried = false;

    if !raw_queries.is_empty() {
        events.emit(RunEvent::PhaseChanged(RunPhase::Resolving));
    }

    for (raw, query) in raw_queries.iter().zip(queries) {
        if *cancel_rx.borrow() {
            break;
        }
        events.emit(RunEvent::QueryProgress {
            query: raw.clone(),
            state: QueryState::Resolving,
        });
        let result = match query {
            QueryKind::Id(id) => Ok(vec![Candidate {
                id,
                title: String::new(),
                author: None,
                order: None,
            }]),
            QueryKind::Text(text) if text.is_empty() => {
                Err(PipeError::new(ErrorCode::ConfigInvalid, "пустой запрос"))
            }
            QueryKind::Text(text) => {
                if session.is_none() {
                    match build_session(
                        &cfg,
                        deferred_base_error.as_ref(),
                        timeouts,
                        transport.as_ref(),
                    ) {
                        Ok(client) => session = Some(client),
                        Err(err) => {
                            return fatal_with_detail(
                                &mut report_out,
                                cli.report,
                                verbose,
                                events,
                                err,
                            );
                        }
                    }
                }
                if !resolve_login_tried {
                    resolve_login_tried = true;
                    match load_creds_once(&mut cached_creds, &cfg, &keyring) {
                        CredCache::Loaded(creds) => {
                            let pair = creds.as_pair();
                            let client = session.as_ref().expect("session just initialized");
                            tokio::select! {
                                _ = wait_cancelled(&mut cancel_rx) => break,
                                res = client.refresh(0, &pair) => {
                                    if let Err(error) = res {
                                        events.emit(RunEvent::Warning {
                                            code: error.error_code(),
                                            message: format!(
                                                "не удалось авторизоваться перед поиском ({error}); поиск продолжится, сессия обновится при необходимости"
                                            ),
                                            hint: None,
                                        });
                                    }
                                }
                            }
                        }
                        CredCache::Failed { message, missing } => {
                            if cli.cred.is_some() {
                                let code = if *missing {
                                    ErrorCode::CredentialsMissing
                                } else {
                                    ErrorCode::WrongCredentials
                                };
                                return fatal_with_detail(
                                    &mut report_out,
                                    cli.report,
                                    verbose,
                                    events,
                                    PipeError::new(code, message.clone()),
                                );
                            }
                            if !missing {
                                events.emit(RunEvent::Warning {
                                    code: ErrorCode::WrongCredentials,
                                    message: message.clone(),
                                    hint: None,
                                });
                            }
                        }
                    }
                }
                let resolve_pair = match cached_creds.as_ref() {
                    Some(CredCache::Loaded(creds)) => Some(creds.as_pair()),
                    _ => None,
                };
                tokio::select! {
                    _ = wait_cancelled(&mut cancel_rx) => break,
                    res = resolve_text(
                        session.as_ref().expect("session just initialized"),
                        resolve_pair.as_ref(),
                        &text,
                        intent,
                        events,
                    ) => res,
                }
            }
        };

        // Превышение --max-books по одному запросу — только его query_error:
        // остальные запросы пакета продолжают разрешаться и качаться.
        let err = match result {
            Ok(books) if books.is_empty() => PipeError::with_kind(
                ErrorCode::QueryNotFound,
                ErrorKind::Status,
                "ничего не найдено",
            ),
            Ok(books) if books.len() > cli.max_books && !cli.allow_many => PipeError::new(
                ErrorCode::TooManyBooks,
                format!(
                    "найдено {} книг при пределе {} — уточните запрос или добавьте --allow-many",
                    books.len(),
                    cli.max_books
                ),
            ),
            Ok(books) => {
                let count = books.len();
                planned.extend(books.into_iter().filter(|book| seen.insert(book.id)));
                events.emit(RunEvent::QueryProgress {
                    query: raw.clone(),
                    state: QueryState::Resolved { count },
                });
                continue;
            }
            Err(error) => error,
        };
        events.emit(RunEvent::QueryProgress {
            query: raw.clone(),
            state: QueryState::Failed {
                error: err.message.clone(),
                code: Some(err.detail.code),
            },
        });
        query_errors.push(make_query_failure(raw.clone(), err, verbose));
    }

    if *cancel_rx.borrow() && planned.is_empty() {
        return fatal_with_detail(
            &mut report_out,
            cli.report,
            verbose,
            events,
            PipeError::new(ErrorCode::Cancelled, "операция отменена пользователем"),
        );
    }

    let plan_books: Vec<PlanBook> = planned.iter().map(plan_book_from_candidate).collect();
    if cli.dry_run {
        events.emit(RunEvent::PlanReady {
            books: plan_books.clone(),
            query_errors: clone_query_failures(&query_errors),
        });
        let plan = report::Plan {
            mode: "plan",
            total: plan_books.len(),
            books: &plan_books,
            query_errors: &query_errors,
        };
        if cli.report == ReportFormat::Json {
            serde_json::to_writer_pretty(&mut report_out, &plan)?;
            writeln!(report_out)?;
            report_out.flush()?;
        } else {
            report::emit_line(&mut report_out, &plan)?;
        }
        let code = if planned.is_empty() {
            if cli.from_report.is_some() && query_errors.is_empty() {
                0
            } else {
                EXIT_CONFIG
            }
        } else {
            i32::from(!query_errors.is_empty())
        };
        events.emit(RunEvent::PhaseChanged(RunPhase::Done));
        return Ok(code);
    }

    events.emit(RunEvent::PlanReady {
        books: plan_books,
        query_errors: clone_query_failures(&query_errors),
    });

    if planned.is_empty() {
        let summary = write_summary(&mut report_out, cli.report, &[], &query_errors, 0)?;
        events.emit(RunEvent::Finished(summary));
        events.emit(RunEvent::PhaseChanged(RunPhase::Done));
        if cli.from_report.is_some() && query_errors.is_empty() {
            return Ok(summary.exit_code());
        }
        return Ok(EXIT_CONFIG);
    }

    events.emit(RunEvent::PhaseChanged(RunPhase::CheckingExisting));
    let scan_target = target.clone();
    let mut existing_map = match tokio::task::spawn_blocking(move || store::scan(&scan_target))
        .await
        .map_err(io::Error::other)
        .and_then(|r| r)
    {
        Ok(index) => index,
        Err(e) => {
            return fatal_storage(
                &mut report_out,
                cli.report,
                verbose,
                events,
                &e,
                format!("не удалось прочитать библиотеку {}: {e}", target.display()),
            );
        }
    };

    // Повреждённый, но непустой файл с нужным id не должен маскироваться под
    // status=exists: такие id исключаем из индекса и перекачиваем с --force.
    // Временная ошибка чтения (ValidateError::Io) НЕ считается повреждением!
    let mut invalid_existing = HashSet::new();
    if !cli.force {
        let checks: Vec<(u64, PathBuf)> = planned
            .iter()
            .filter_map(|candidate| {
                existing_map
                    .get(&candidate.id)
                    .map(|book| (candidate.id, book.path.clone()))
            })
            .collect();
        let mut check_stream = stream::iter(checks.into_iter().map(|(id, path)| async move {
            let status = tokio::task::spawn_blocking(move || classify_existing_file(&path))
                .await
                .unwrap_or(ExistingCheck::Invalid);
            (id, status)
        }))
        .buffer_unordered(cli.jobs.min(planned.len()).max(1));
        while let Some((id, status)) = check_stream.next().await {
            match status {
                ExistingCheck::Valid => {
                    events.emit(RunEvent::ExistingCheck {
                        id,
                        valid: true,
                        reason: None,
                    });
                }
                ExistingCheck::Invalid => {
                    existing_map.remove(&id);
                    invalid_existing.insert(id);
                    events.emit(RunEvent::ExistingCheck {
                        id,
                        valid: false,
                        reason: Some("повреждён или пуст".into()),
                    });
                }
                ExistingCheck::IoError(msg) => {
                    events.emit(RunEvent::ExistingCheck {
                        id,
                        valid: false,
                        reason: Some(msg.clone()),
                    });
                    events.emit(RunEvent::Warning {
                        code: ErrorCode::StorageIo,
                        message: format!(
                            "книга {id} временно недоступна для проверки ({msg}); файл оставлен без перезаписи"
                        ),
                        hint: None,
                    });
                }
            }
        }
    }
    let invalid_existing = Arc::new(invalid_existing);
    let existing = Arc::new(std::sync::Mutex::new(existing_map));
    let needs_download = cli.force || {
        let guard = existing.lock().unwrap_or_else(|p| p.into_inner());
        planned.iter().any(|book| !guard.contains_key(&book.id))
    };
    if needs_download && session.is_none() {
        match build_session(
            &cfg,
            deferred_base_error.as_ref(),
            timeouts,
            transport.as_ref(),
        ) {
            Ok(client) => session = Some(client),
            Err(err) => {
                return fatal_with_detail(&mut report_out, cli.report, verbose, events, err);
            }
        }
    }

    let downloads = if let Some(session) = session.as_ref().filter(|_| needs_download) {
        events.emit(RunEvent::PhaseChanged(RunPhase::Auth));
        // Сбрасываем кэш сбоя логина, если он возник на фазе поиска.
        session.clear_refresh_error();
        Some(
            start_downloads(
                session,
                &cfg,
                &mut cached_creds,
                transport.as_ref(),
                &keyring,
                ctx,
                &mut cancel_rx,
            )
            .await,
        )
    } else {
        None
    };
    let fatal_error = matches!(downloads, Some(Err(_)));
    if let Some(Err(err)) = &downloads {
        events.emit(RunEvent::AuthStatus {
            ok: false,
            source: None,
            error: Some((*err.detail).clone()),
        });
        if cli.report == ReportFormat::Json {
            return fatal_with_detail(&mut report_out, cli.report, verbose, events, err.clone());
        }
        events.emit(RunEvent::Fatal {
            error: (*err.detail).clone(),
        });
    } else if matches!(downloads, Some(Ok(_))) {
        events.emit(RunEvent::AuthStatus {
            ok: true,
            source: None,
            error: None,
        });
    }

    events.emit(RunEvent::PhaseChanged(RunPhase::Downloading));
    let concurrency = cli.jobs.min(planned.len());
    let session = session.as_ref();
    let downloads = &downloads;
    let target = &target;
    let force = cli.force;
    let total_planned = planned.len();
    let mut results = stream::iter(
        planned
            .into_iter()
            .enumerate()
            .map(|(position, candidate)| {
                let existing = Arc::clone(&existing);
                let invalid_existing = Arc::clone(&invalid_existing);
                let cancel = cancel_rx.clone();
                let ctx_events = Arc::clone(&ctx.events);
                async move {
                    if *cancel.borrow() {
                        return None;
                    }
                    let known = if force {
                        None
                    } else {
                        existing
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&candidate.id)
                    };
                    if let Some(book) = known {
                        let report = BookReport::exists(
                            candidate.id,
                            book.path.display().to_string(),
                            book.bytes,
                            0,
                        );
                        return Some((report, None));
                    }
                    let (creds, fetcher) = match downloads {
                        Some(Ok(downloads)) => downloads,
                        Some(Err(err)) => {
                            let detail = (*err.detail).clone();
                            let report = attach_book_detail(
                                BookReport::failed_with_kind(
                                    candidate.id,
                                    err.message.clone(),
                                    err.kind,
                                    0,
                                ),
                                Some(detail.clone()),
                                verbose,
                            );
                            return Some((report, Some(detail)));
                        }
                        None => unreachable!("all books have already been saved"),
                    };
                    let overwrite_existing = force || invalid_existing.contains(&candidate.id);
                    let pair = creds.as_pair();
                    let (report, hint_detail) = download_candidate(
                        session.expect("session required for downloads"),
                        fetcher,
                        &pair,
                        target,
                        candidate,
                        force,
                        overwrite_existing,
                        existing,
                        position + 1,
                        total_planned,
                        verbose,
                        ctx_events,
                        cancel,
                    )
                    .await;
                    Some((report, hint_detail))
                }
            }),
    )
    .buffered(concurrency);
    let mut books = Vec::new();
    // In JSON Lines mode, emit results immediately in plan order.
    while let Some(maybe_book) = results.next().await {
        let Some((book, hint_detail)) = maybe_book else {
            continue;
        };
        if cli.report == ReportFormat::Jsonl {
            report::emit_line(&mut report_out, &book)?;
        }
        // На `fatal_error` подсказка уже отправлена через `RunEvent::Fatal`.
        let mut event_book = book.clone();
        if !fatal_error && event_book.detail.is_none() {
            if let Some(detail) = hint_detail {
                event_book = event_book.with_detail(detail);
            }
        }
        events.emit(RunEvent::BookFinished(event_book));
        books.push(book);
    }

    let login_count = session.map_or(0, Session::generation);
    let summary = write_summary(
        &mut report_out,
        cli.report,
        &books,
        &query_errors,
        login_count,
    )?;
    events.emit(RunEvent::Finished(summary));
    events.emit(RunEvent::PhaseChanged(RunPhase::Done));
    Ok(if fatal_error {
        EXIT_CONFIG
    } else {
        summary.exit_code()
    })
}

#[derive(Debug, PartialEq, Eq)]
enum ExistingCheck {
    Valid,
    Invalid,
    IoError(String),
}

fn classify_existing_file(path: &Path) -> ExistingCheck {
    match validate::check_book_file(path) {
        Ok(()) => ExistingCheck::Valid,
        Err(validate::ValidateError::Io(e)) => ExistingCheck::IoError(e.to_string()),
        Err(_) => ExistingCheck::Invalid,
    }
}

async fn start_downloads(
    session: &Session,
    cfg: &Config,
    cached_creds: &mut Option<CredCache>,
    transport: Option<&Arc<dyn Transport>>,
    keyring: &dyn CredentialStore,
    ctx: &RunContext,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(CachedCreds, Fetcher), PipeError> {
    let creds = match load_creds_once(cached_creds, cfg, keyring) {
        CredCache::Loaded(creds) => creds.clone(),
        CredCache::Failed { message, missing } => {
            let code = if *missing {
                ErrorCode::CredentialsMissing
            } else {
                ErrorCode::WrongCredentials
            };
            return Err(PipeError::new(code, message.clone()));
        }
    };
    let fetcher = match transport {
        Some(custom) => Fetcher::with_transport(
            Arc::clone(custom),
            cfg.proxy.as_ref().map(|_| Arc::clone(custom)),
            session.timeouts,
        ),
        None => Fetcher::new(cfg.proxy.as_deref(), session.timeouts).map_err(|e| {
            PipeError::new(
                ErrorCode::NetworkOther,
                format!("не удалось создать HTTP-клиент: {}", e.without_url()),
            )
        })?,
    };
    session.update_credentials(creds.to_credentials()).await;
    tokio::select! {
        _ = wait_cancelled(cancel) => {
            return Err(PipeError::new(
                ErrorCode::Cancelled,
                "операция отменена пользователем",
            ));
        }
        res = session.refresh_with_interaction(0, ctx.interaction.as_ref(), 3) => {
            res.map_err(|e| {
                PipeError::from_detail(format!("ошибка авторизации: {e}"), e.error_detail())
            })?;
        }
    }
    Ok((creds, fetcher))
}

#[allow(clippy::too_many_arguments)]
async fn download_candidate(
    session: &Session,
    fetcher: &Fetcher,
    creds: &(String, String),
    target: &Path,
    candidate: Candidate,
    force_redownload: bool,
    overwrite_existing: bool,
    index: Arc<std::sync::Mutex<HashMap<u64, store::StoredBook>>>,
    progress_index: usize,
    progress_total: usize,
    verbose: bool,
    events: Arc<dyn EventSink>,
    mut cancel: watch::Receiver<bool>,
) -> (BookReport, Option<ErrorDetail>) {
    let id = candidate.id;
    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::Queued,
    });
    if *cancel.borrow() {
        let err = PipeError::new(ErrorCode::Cancelled, "операция отменена пользователем");
        let detail = (*err.detail).clone();
        events.emit(RunEvent::DownloadState {
            id,
            state: BookPhase::Done,
        });
        return (
            attach_book_detail(
                BookReport::failed_with_kind(id, err.message, err.kind, 0),
                Some(detail.clone()),
                verbose,
            ),
            Some(detail),
        );
    }
    let deadline = Instant::now() + session.timeouts.per_book;
    // Честный attempts и при таймауте книги: счётчик инкрементится на каждой
    // попытке внутри download_book и переживает отмену по дедлайну.
    let attempt_counter = Arc::new(AtomicU32::new(0));
    // Закачка идёт в book-<id>.part в целевой папке; остаток переживает ретраи и запуски.
    let part_path = fetch::part_path_for(target, id);
    let progress_ctx = fetch::ProgressCtx::new(progress_index, progress_total, id)
        .with_events(Arc::clone(&events));
    progress_ctx.maybe_emit(0, None);
    if let Err(error) = tokio::fs::create_dir_all(target).await {
        let code = errors::classify_io_error(&error).to_error_code();
        let err = PipeError::from_io(code, format!("не удалось создать целевую папку: {error}"));
        let detail = (*err.detail).clone();
        events.emit(RunEvent::DownloadState {
            id,
            state: BookPhase::Done,
        });
        return (
            attach_book_detail(
                BookReport::failed_with_kind(id, err.message, err.kind, 0),
                Some(detail.clone()),
                verbose,
            ),
            Some(detail),
        );
    }
    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::WaitingLock,
    });
    let (download_guard, waited) =
        match acquire_download_guard(target, id, deadline, &mut cancel).await {
            Ok(guard) => guard,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                let err = PipeError::new(ErrorCode::Cancelled, "операция отменена пользователем");
                let detail = (*err.detail).clone();
                events.emit(RunEvent::DownloadState {
                    id,
                    state: BookPhase::Done,
                });
                return (
                    attach_book_detail(
                        BookReport::failed_with_kind(id, err.message, err.kind, 0),
                        Some(detail.clone()),
                        verbose,
                    ),
                    Some(detail),
                );
            }
            Err(error) => {
                let code = if error.kind() == io::ErrorKind::TimedOut {
                    ErrorCode::LockTimeout
                } else {
                    errors::classify_io_error(&error).to_error_code()
                };
                let err = PipeError::from_io(
                    code,
                    format!("не удалось заблокировать загрузку книги: {error}"),
                );
                let detail = (*err.detail).clone();
                events.emit(RunEvent::DownloadState {
                    id,
                    state: BookPhase::Done,
                });
                return (
                    attach_book_detail(
                        BookReport::failed_with_kind(id, err.message, err.kind, 0),
                        Some(detail.clone()),
                        verbose,
                    ),
                    Some(detail),
                );
            }
        };
    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::Locked,
    });
    if waited && !force_redownload {
        let check_target = target.to_path_buf();
        let check_validity = overwrite_existing;
        let existing_valid = tokio::task::spawn_blocking(move || {
            let book = store::find_existing(&check_target, id).ok().flatten()?;
            if book.bytes == 0 {
                return None;
            }
            if check_validity && validate::check_book_file(&book.path).is_err() {
                return None;
            }
            Some(book)
        })
        .await
        .ok()
        .flatten();
        if let Some(book) = existing_valid {
            fetch::remove_download_artifacts(&part_path).await;
            events.emit(RunEvent::DownloadState {
                id,
                state: BookPhase::Done,
            });
            return (
                BookReport::exists(id, book.path.display().to_string(), book.bytes, 0),
                None,
            );
        }
    }
    let had_part_before = if force_redownload {
        false
    } else {
        tokio::fs::metadata(&part_path)
            .await
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
    };
    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::Downloading,
    });
    let download_ctx = fetch::DownloadCtx {
        part_path: &part_path,
        force: force_redownload,
        progress: Some(&progress_ctx),
    };
    let download_result = tokio::select! {
        _ = wait_cancelled(&mut cancel) => {
            let err = PipeError::new(ErrorCode::Cancelled, "операция отменена пользователем");
            let detail = (*err.detail).clone();
            events.emit(RunEvent::DownloadState {
                id,
                state: BookPhase::Done,
            });
            return (
                attach_book_detail(
                    BookReport::failed_with_kind(
                        id,
                        err.message,
                        err.kind,
                        attempt_counter.load(Ordering::Relaxed),
                    ),
                    Some(detail.clone()),
                    verbose,
                ),
                Some(detail),
            );
        }
        res = time::timeout_at(
            deadline,
            fetcher.download_book(
                session,
                id,
                creds,
                &attempt_counter,
                &download_ctx,
            ),
        ) => res,
    };
    let (payload, attempts) = match download_result {
        Ok(Ok(result)) => result,
        Ok(Err((e, attempts))) => {
            if e.kind() == ErrorKind::Validation && !had_part_before {
                // Фатальная для тела закачка (напр. TooLarge/битый ZIP): свежий
                // мусор не нужен. Ранее скачанный .part не трогаем.
                fetch::remove_download_artifacts(&part_path).await;
            }
            let detail = e.error_detail();
            events.emit(RunEvent::DownloadState {
                id,
                state: BookPhase::Done,
            });
            return (
                attach_book_detail(
                    BookReport::failed_with_kind(id, e.to_string(), e.kind(), attempts),
                    Some(detail.clone()),
                    verbose,
                ),
                Some(detail),
            );
        }
        Err(_) => {
            let err = PipeError::new(ErrorCode::ReadTimeout, "превышен общий таймаут книги");
            let detail = (*err.detail).clone();
            events.emit(RunEvent::DownloadState {
                id,
                state: BookPhase::Done,
            });
            return (
                attach_book_detail(
                    BookReport::failed_with_kind(
                        id,
                        err.message,
                        err.kind,
                        attempt_counter.load(Ordering::Relaxed),
                    ),
                    Some(detail.clone()),
                    verbose,
                ),
                Some(detail),
            );
        }
    };

    let downloaded = tokio::fs::metadata(&payload).await.map_or(0, |m| m.len());
    progress_ctx.finish(downloaded, (downloaded > 0).then_some(downloaded));

    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::Validating,
    });
    let target = target.to_path_buf();
    let save_events = Arc::clone(&events);
    // Сохранение (валидация, SHA-256, атомарная публикация) не обрываем по
    // сетевому дедлайну или Ctrl+C и передаём `download_guard` внутрь blocking-задачи,
    // чтобы блокировка удерживалась строго до завершения записи.
    let result = match tokio::task::spawn_blocking(move || {
        save_candidate_with_events(
            target,
            candidate,
            payload,
            overwrite_existing,
            index,
            Some(download_guard),
            Some(save_events.as_ref()),
        )
    })
    .await
    {
        Ok(Ok((store::WriteOutcome::Written(book), sha256))) => (
            BookReport::ok(id, book.path.display().to_string(), book.bytes, attempts)
                .with_sha256(sha256),
            None,
        ),
        Ok(Ok((store::WriteOutcome::Exists(book), _))) => (
            BookReport::exists(id, book.path.display().to_string(), book.bytes, attempts),
            None,
        ),
        Ok(Err(err)) => {
            let detail = (*err.detail).clone();
            (
                attach_book_detail(
                    BookReport::failed_with_kind(id, err.message, err.kind, attempts),
                    Some(detail.clone()),
                    verbose,
                ),
                Some(detail),
            )
        }
        Err(e) => {
            let err = PipeError::new(
                ErrorCode::StorageIo,
                format!("задача записи завершилась с ошибкой: {e}"),
            );
            let detail = (*err.detail).clone();
            (
                attach_book_detail(
                    BookReport::failed_with_kind(id, err.message, err.kind, attempts),
                    Some(detail.clone()),
                    verbose,
                ),
                Some(detail),
            )
        }
    };
    events.emit(RunEvent::DownloadState {
        id,
        state: BookPhase::Done,
    });
    result
}

struct DownloadGuard {
    _file: std::fs::File,
}

fn is_lock_contended(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Межпроцессная блокировка на загрузку одного id: `.part`/`.part.staging`
/// имеют предсказуемые имена, поэтому параллельные запуски на одну библиотеку
/// должны сериализоваться, а не писать в общие файлы одновременно.
async fn acquire_download_guard(
    target: &Path,
    id: u64,
    deadline: Instant,
    cancel: &mut watch::Receiver<bool>,
) -> io::Result<(DownloadGuard, bool)> {
    if *cancel.borrow() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "операция отменена",
        ));
    }
    let path = target.join(format!(".flibusta-{id}.download.lock"));
    // Файл намеренно не удаляется в Drop: unlink под другим ожидающим процессом
    // привёл бы к гонке, где третий процесс создаёт новый inode и берёт второй lock.
    let (file, locked) =
        tokio::task::spawn_blocking(move || -> io::Result<(std::fs::File, bool)> {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)?;
            match file.try_lock_exclusive() {
                Ok(()) => Ok((file, true)),
                Err(error) if is_lock_contended(&error) => Ok((file, false)),
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)??;
    if locked {
        return Ok((DownloadGuard { _file: file }, false));
    }
    loop {
        if *cancel.borrow() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "операция отменена",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "не удалось дождаться блокировки загрузки книги",
            ));
        }
        tokio::select! {
            _ = wait_cancelled(cancel) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "операция отменена",
                ));
            }
            _ = time::sleep(Duration::from_millis(50)) => {}
        }
        match file.try_lock_exclusive() {
            Ok(()) => return Ok((DownloadGuard { _file: file }, true)),
            Err(error) if is_lock_contended(&error) => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
fn save_candidate(
    target: PathBuf,
    candidate: Candidate,
    part_path: PathBuf,
    force: bool,
    index: Arc<std::sync::Mutex<HashMap<u64, store::StoredBook>>>,
    download_guard: Option<DownloadGuard>,
) -> Result<(store::WriteOutcome, Option<String>), PipeError> {
    save_candidate_with_events(
        target,
        candidate,
        part_path,
        force,
        index,
        download_guard,
        None,
    )
}

fn save_candidate_with_events(
    target: PathBuf,
    candidate: Candidate,
    part_path: PathBuf,
    force: bool,
    index: Arc<std::sync::Mutex<HashMap<u64, store::StoredBook>>>,
    _download_guard: Option<DownloadGuard>,
    events: Option<&dyn EventSink>,
) -> Result<(store::WriteOutcome, Option<String>), PipeError> {
    let payload = std::fs::File::open(&part_path).map_err(|e| {
        let code = errors::classify_io_error(&e).to_error_code();
        PipeError::from_io(code, format!("не удалось открыть загруженный файл: {e}"))
    })?;
    let staged = match validate::extract_book_in(payload, &target) {
        Ok(staged) => staged,
        Err(e) => {
            // Битый FB2/ZIP удаляем; ошибку чтения (Storage) не считаем порчей
            // и оставляем .part для повторного сохранения без перезагрузки.
            if e.kind() == ErrorKind::Validation {
                fetch::remove_download_artifacts_sync(&part_path);
            }
            return Err(PipeError::new(validate_error_code(&e), e.to_string()));
        }
    };
    let id = candidate.id;
    if let Some(events) = events {
        events.emit(RunEvent::DownloadState {
            id,
            state: BookPhase::Saving,
        });
    }
    let fb2_author = staged.metadata.authors.join(", ");
    let author = if !fb2_author.trim().is_empty() {
        fb2_author
    } else {
        candidate
            .author
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| "Неизвестный автор".into())
    };
    let title = staged
        .metadata
        .title
        .clone()
        .or_else(|| (!candidate.title.trim().is_empty()).then_some(candidate.title))
        .unwrap_or_else(|| format!("book-{id}"));
    // Серия из FB2-метаданных осмысленно используется в имени файла с учётом MAX_PATH.
    let name = store::file_name_in_dir(
        &target,
        id,
        &author,
        &title,
        staged.metadata.sequence.as_ref(),
    )
    .map_err(|e| {
        let code = errors::classify_io_error(&e).to_error_code();
        PipeError::from_io(code, format!("не удалось сформировать имя файла: {e}"))
    })?;
    let (outcome, sha256) = match staged.payload {
        validate::BookPayload::Staged(file) => store::save_staged_indexed_with_sha256(
            &target,
            id,
            &name,
            file.temp,
            file.bytes,
            Some(file.sha256),
            force,
            &index,
        ),
        validate::BookPayload::File(mut file) => {
            let res = store::save_indexed_with_sha256(&target, id, &name, &mut file, force, &index);
            drop(file);
            res
        }
    }
    .map_err(|e| {
        let code = errors::classify_io_error(&e).to_error_code();
        PipeError::from_io(
            code,
            format!("не удалось сохранить {}: {e}", target.join(&name).display()),
        )
    })?;
    // Публикация состоялась (или книга уже была): .part больше не нужен.
    fetch::remove_download_artifacts_sync(&part_path);
    let written = matches!(outcome, store::WriteOutcome::Written(_));
    Ok((outcome, if written { sha256 } else { None }))
}

fn write_summary(
    output: &mut impl Write,
    format: ReportFormat,
    books: &[BookReport],
    query_errors: &[QueryFailure],
    login_count: u32,
) -> io::Result<Summary> {
    let summary = Summary::from_reports(books, login_count, query_errors.len());
    if format == ReportFormat::Jsonl {
        for error in query_errors {
            report::emit_line(output, error)?;
        }
        report::emit_line(output, &summary)?;
    } else {
        serde_json::to_writer_pretty(
            &mut *output,
            &report::DownloadReport {
                books,
                query_errors,
                summary,
            },
        )?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(summary)
}

/// Разрешает свободный текст в список книг.
type ResolveResult = Result<Vec<Candidate>, PipeError>;

fn is_fatal_resolve_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::Network | ErrorKind::Cloudflare | ErrorKind::Login
    )
}

fn merge_nonfatal_error(saved: &mut Option<PipeError>, next: PipeError) {
    let replace = match saved {
        None => true,
        Some(prev) if matches!(prev.kind, ErrorKind::Validation) => {
            !matches!(next.kind, ErrorKind::Validation)
        }
        Some(_) => false,
    };
    if replace {
        *saved = Some(next);
    }
}

async fn resolve_text(
    session: &Session,
    creds: Option<&(String, String)>,
    text: &str,
    intent: Intent,
    events: &dyn EventSink,
) -> ResolveResult {
    match intent {
        Intent::Author => resolve_author(session, creds, text).await,
        Intent::Cycle => resolve_cycle(session, creds, text).await,
        Intent::Title => resolve_title(session, creds, text, events).await,
        Intent::Auto => {
            // Порядок: автор → цикл → название. Автор самый узкий, название — самый шумный.
            // Неоднозначность автора или цикла (Validation) не роняет цепочку: пробуем
            // дальше, а фатальные Network/Cloudflare/Login останавливают цепочку сразу.
            let mut saved_error: Option<PipeError> = None;
            match resolve_author(session, creds, text).await {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(_) => {}
                Err(error) if is_fatal_resolve_error(error.kind) => return Err(error),
                Err(error) => merge_nonfatal_error(&mut saved_error, error),
            }
            match resolve_cycle(session, creds, text).await {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(_) => {}
                Err(error) if is_fatal_resolve_error(error.kind) => return Err(error),
                Err(error) => merge_nonfatal_error(&mut saved_error, error),
            }
            match resolve_title(session, creds, text, events).await {
                Ok(found) if !found.is_empty() => Ok(found),
                Ok(_) => match saved_error {
                    Some(error) => Err(error),
                    None => Ok(Vec::new()),
                },
                Err(error) if is_fatal_resolve_error(error.kind) => Err(error),
                Err(error) => match saved_error {
                    Some(prev) if !matches!(prev.kind, ErrorKind::Validation) => Err(prev),
                    _ => Err(error),
                },
            }
        }
    }
}

async fn resolve_author(
    session: &Session,
    creds: Option<&(String, String)>,
    name: &str,
) -> ResolveResult {
    let url = resolve::search_authors_url(name);
    let html = session
        .get_text_search(&url, creds)
        .await
        .map_err(|e| PipeError::from_detail(e.to_string(), e.error_detail()))?;
    let authors = resolve::parse_authors(&html);
    if authors.is_empty() {
        return Ok(Vec::new());
    }
    // Выбираем точное совпадение имени, иначе — единственного кандидата.
    let normalized = resolve::normalized_text(name);
    let mut exact = authors
        .iter()
        .filter(|author| resolve::normalized_text(&author.name) == normalized);
    let target = exact
        .next()
        .filter(|_| exact.next().is_none())
        .or_else(|| (authors.len() == 1).then(|| &authors[0]));

    let Some(target) = target else {
        let list: Vec<String> = authors
            .iter()
            .take(8)
            .map(|a| format!("  [/a/{}] {}", a.id, a.name))
            .collect();
        return Err(PipeError::new(
            ErrorCode::QueryAmbiguous,
            format!("несколько авторов, уточни:\n{}", list.join("\n")),
        ));
    };

    let page = session
        .get_text_search(&resolve::author_url(target.id), creds)
        .await
        .map_err(|e| PipeError::from_detail(e.to_string(), e.error_detail()))?;
    // parse_author_page ограничивает сбор блоком произведений и схлопывает
    // издания одного названия по D10 (разные тома сохраняются).
    let mut books = resolve::parse_author_page(&page);
    for b in &mut books {
        b.author = Some(target.name.clone());
    }
    Ok(books)
}

async fn resolve_cycle(
    session: &Session,
    creds: Option<&(String, String)>,
    name: &str,
) -> ResolveResult {
    let url = resolve::search_cycles_url(name);
    let html = session
        .get_text_search(&url, creds)
        .await
        .map_err(|e| PipeError::from_detail(e.to_string(), e.error_detail()))?;
    let cycles = resolve::parse_cycles(&html);
    if cycles.is_empty() {
        return Ok(Vec::new());
    }
    let normalized = resolve::normalized_text(name);
    let mut exact = cycles
        .iter()
        .filter(|cycle| resolve::normalized_text(&cycle.name) == normalized);
    let target = exact
        .next()
        .filter(|_| exact.next().is_none())
        .or_else(|| {
            let mut matching = cycles
                .iter()
                .filter(|cycle| resolve::normalized_text(&cycle.name).contains(&normalized));
            matching.next().filter(|_| matching.next().is_none())
        })
        .or_else(|| (cycles.len() == 1).then(|| &cycles[0]));

    let Some(target) = target else {
        let list: Vec<String> = cycles
            .iter()
            .take(8)
            .map(|c| {
                format!(
                    "  [/sequence/{}] {}{}",
                    c.id,
                    c.name,
                    c.book_count
                        .map(|n| format!(" ({n} книг)"))
                        .unwrap_or_default()
                )
            })
            .collect();
        return Err(PipeError::new(
            ErrorCode::QueryAmbiguous,
            format!("несколько циклов, уточни:\n{}", list.join("\n")),
        ));
    };

    let page = session
        .get_text_search(&resolve::cycle_url(target.id), creds)
        .await
        .map_err(|e| PipeError::from_detail(e.to_string(), e.error_detail()))?;
    let books = resolve::parse_sequence_page(&page);
    Ok(resolve::dedupe_by_title(books))
}

async fn resolve_title(
    session: &Session,
    creds: Option<&(String, String)>,
    title: &str,
    events: &dyn EventSink,
) -> ResolveResult {
    let url = resolve::search_books_url(title);
    let html = session
        .get_text_search(&url, creds)
        .await
        .map_err(|e| PipeError::from_detail(e.to_string(), e.error_detail()))?;
    let books = resolve::parse_books(&html);
    if books.is_empty() {
        return Ok(Vec::new());
    }
    // Один запрос = одна книга: берём лучшее издание и сообщаем об отброшенных.
    let (best, rest) = resolve::pick_best(&books, Some(title)).expect("непустой список");
    if !rest.is_empty() {
        let dropped: Vec<String> = rest
            .iter()
            .take(5)
            .map(|c| format!("  [{}] {}", c.id, c.title))
            .collect();
        events.emit(RunEvent::Warning {
            code: ErrorCode::Unknown,
            message: format!(
                "выбрано издание [{}] {}, отброшено {}: \n{}",
                best.id,
                best.title,
                rest.len(),
                dropped.join("\n")
            ),
            hint: None,
        });
    }
    Ok(vec![best])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{
        MockTransport, ResponseMeta, StreamResponse, TextResponse, TransportError,
    };
    use async_trait::async_trait;
    use clap::Parser;
    use std::sync::atomic::AtomicUsize;

    const VALID_FB2: &[u8] = b"<FictionBook><description><title-info><author><nickname>MockAuthor</nickname></author><book-title>MockTitle</book-title></title-info></description><body><p>ok</p></body></FictionBook>";

    #[tokio::test]
    async fn run_with_transport_downloads_via_mock_transport() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred");
        std::fs::write(&cred, "FLIBUSTA_USER=u\nFLIBUSTA_PASS=p\n").unwrap();

        let transport = MockTransport::new()
            .with_text(
                "http://mock.local/p/login",
                200,
                b"<a href=\"/user/logout\">out</a>".to_vec(),
            )
            .with_file("http://mock.local/b/42/download", VALID_FB2.to_vec());

        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--cred",
            cred.to_str().unwrap(),
            "--report",
            "json",
            "42",
        ]);
        let mut out = Vec::new();
        let code = run_with_transport(
            cli,
            "http://mock.local/",
            Some(Arc::new(transport)),
            &mut out,
            true,
        )
        .await
        .unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["summary"]["ok"], 1);
        assert_eq!(value["books"][0]["id"], 42);
    }

    #[tokio::test]
    async fn programmatic_cli_validates_jobs_and_max_books_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--report",
            "json",
            "42",
        ]);
        cli.jobs = 65;
        let mut out = Vec::new();
        let code = run_with_transport(cli, "http://mock.local", None, &mut out, true)
            .await
            .unwrap();
        assert_eq!(code, 2);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["error_kind"], "validation");

        let mut cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--report",
            "json",
            "42",
        ]);
        cli.max_books = 10_001;
        out.clear();
        let code = run_with_transport(cli, "http://mock.local", None, &mut out, true)
            .await
            .unwrap();
        assert_eq!(code, 2);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["error_kind"], "validation");
    }

    #[tokio::test]
    async fn explicit_cred_error_is_not_swallowed_in_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let missing_cred = dir.path().join("explicit-missing.cred");
        let transport = MockTransport::new();
        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--cred",
            missing_cred.to_str().unwrap(),
            "--report",
            "json",
            "--dry-run",
            "Книга",
        ]);
        let mut out = Vec::new();
        let code = run_with_transport(
            cli,
            "http://mock.local",
            Some(Arc::new(transport)),
            &mut out,
            true,
        )
        .await
        .unwrap();
        assert_eq!(code, 2);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["mode"], "fatal");
        assert_eq!(value["error_kind"], "login");
    }

    struct AutoErrorTransport {
        author_cloudflare: bool,
        non_author_calls: AtomicUsize,
    }

    #[async_trait]
    impl Transport for AutoErrorTransport {
        async fn get_text(
            &self,
            url: &str,
            _max_bytes: usize,
        ) -> Result<TextResponse, TransportError> {
            let mut headers = HashMap::new();
            let (status, body) = if url.contains("cha=on") {
                if self.author_cloudflare {
                    headers.insert("cf-ray".into(), "ray".into());
                    (403, b"Just a moment... cloudflare".to_vec())
                } else {
                    (
                        200,
                        b"<h3>\xD0\x9D\xD0\xB0\xD0\xB9\xD0\xB4\xD0\xB5\xD0\xBD\xD0\xBD\xD1\x8B\xD0\xB5 \xD0\xBF\xD0\xB8\xD1\x81\xD0\xB0\xD1\x82\xD0\xB5\xD0\xBB\xD0\xB8</h3><ul><li><a href=\"/a/1\">A</a></li><li><a href=\"/a/2\">B</a></li></ul>".to_vec(),
                    )
                }
            } else {
                self.non_author_calls.fetch_add(1, Ordering::SeqCst);
                if url.contains("chs=on") {
                    (200, b"<html></html>".to_vec())
                } else {
                    headers.insert("cf-ray".into(), "ray".into());
                    (403, b"Just a moment... cloudflare".to_vec())
                }
            };
            Ok(TextResponse {
                meta: ResponseMeta {
                    status,
                    headers,
                    final_url: url.to_string(),
                    content_length: None,
                },
                body,
            })
        }

        async fn post_form_text(
            &self,
            _url: &str,
            _form: &[(String, String)],
            _max_bytes: usize,
        ) -> Result<TextResponse, TransportError> {
            unreachable!()
        }

        async fn get_stream(
            &self,
            _url: &str,
            _headers: &[(String, String)],
        ) -> Result<StreamResponse, TransportError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn auto_does_not_mask_cloudflare_with_validation_and_stops_on_fatal() {
        // 1. Ambiguous author (Validation) + Cloudflare on title => must report Cloudflare.
        let t1 = Arc::new(AutoErrorTransport {
            author_cloudflare: false,
            non_author_calls: AtomicUsize::new(0),
        });
        let session =
            Session::with_transport("http://mock.local", Timeouts::default(), t1).unwrap();
        let silent = crate::events::SilentEventSink;
        let err = resolve_text(&session, None, "Запрос", Intent::Auto, &silent)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cloudflare);

        // 2. Cloudflare on author => stops immediately (no cycle/title calls).
        let t2 = Arc::new(AutoErrorTransport {
            author_cloudflare: true,
            non_author_calls: AtomicUsize::new(0),
        });
        let session = Session::with_transport(
            "http://mock.local",
            Timeouts::default(),
            Arc::clone(&t2) as Arc<dyn Transport>,
        )
        .unwrap();
        let err = resolve_text(&session, None, "Запрос", Intent::Auto, &silent)
            .await
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cloudflare);
        assert_eq!(t2.non_author_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn save_candidate_replaces_whitespace_author_and_write_summary_flushes_json() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-99.part");
        std::fs::write(
            &part,
            b"<FictionBook><description><title-info><book-title>Solo</book-title></title-info></description><body><p>x</p></body></FictionBook>",
        )
        .unwrap();
        let index = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (outcome, _) = save_candidate(
            dir.path().to_path_buf(),
            Candidate {
                id: 99,
                title: String::new(),
                author: Some("   ".into()),
                order: None,
            },
            part,
            false,
            index,
            None,
        )
        .unwrap();
        let store::WriteOutcome::Written(saved) = outcome else {
            panic!("expected written outcome");
        };
        let name = saved.path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("Неизвестный автор — Solo"), "{name}");

        struct FlushTracker {
            buf: Vec<u8>,
            flushed: bool,
        }
        impl Write for FlushTracker {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushed = true;
                Ok(())
            }
        }
        let mut tracker = FlushTracker {
            buf: Vec::new(),
            flushed: false,
        };
        write_summary(&mut tracker, ReportFormat::Json, &[], &[], 0).unwrap();
        assert!(tracker.flushed);
    }

    #[tokio::test]
    async fn download_guard_serializes_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (_tx, mut rx) = watch::channel(false);
        let (guard, waited) = acquire_download_guard(dir.path(), 7, deadline, &mut rx)
            .await
            .unwrap();
        assert!(!waited);
        let dir_path = dir.path().to_path_buf();
        let mut rx_waiter = rx.clone();
        let waiter = tokio::spawn(async move {
            acquire_download_guard(
                &dir_path,
                7,
                Instant::now() + Duration::from_secs(5),
                &mut rx_waiter,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiter.is_finished());
        drop(guard);
        let (guard2, waited2) = waiter.await.unwrap().unwrap();
        assert!(waited2);
        drop(guard2);
    }

    #[tokio::test]
    async fn cancel_interrupts_acquire_download_guard() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = watch::channel(false);
        let (guard, _) = acquire_download_guard(
            dir.path(),
            19,
            Instant::now() + Duration::from_secs(10),
            &mut rx,
        )
        .await
        .unwrap();
        let dir_path = dir.path().to_path_buf();
        let mut rx_waiter = rx.clone();
        let waiter = tokio::spawn(async move {
            acquire_download_guard(
                &dir_path,
                19,
                Instant::now() + Duration::from_secs(10),
                &mut rx_waiter,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        tx.send(true).unwrap();
        let err = waiter.await.unwrap().err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        drop(guard);
    }

    #[tokio::test]
    async fn start_downloads_fatal_json_emits_fatal_report_with_optional_detail() {
        let dir = tempfile::tempdir().unwrap();
        let missing_cred = dir.path().join("missing.cred");
        for verbose in [false, true] {
            let transport = MockTransport::new();
            let mut args = vec![
                "flibusta-rs",
                "--library",
                dir.path().to_str().unwrap(),
                "--cred",
                missing_cred.to_str().unwrap(),
                "--report",
                "json",
            ];
            if verbose {
                args.push("--report-verbose");
            }
            args.push("42");
            let cli = Cli::parse_from(args);
            let mut out = Vec::new();
            let code = run_with_transport(
                cli,
                "http://mock.local",
                Some(Arc::new(transport)),
                &mut out,
                true,
            )
            .await
            .unwrap();
            assert_eq!(code, 2);
            let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(value["mode"], "fatal");
            assert_eq!(value["error_kind"], "login");
            assert_eq!(value.get("detail").is_some(), verbose);
            if verbose {
                assert_eq!(value["detail"]["code"], "credentials_missing");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn classify_existing_file_reports_io_error_without_invalidating() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.fb2");
        std::fs::write(&path, VALID_FB2).unwrap();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(matches!(
            classify_existing_file(&path),
            ExistingCheck::IoError(_)
        ));
    }

    #[test]
    fn typical_errors_have_hints_and_keep_machine_report_shape() {
        for (kind, needle) in [
            (ErrorKind::Network, "--proxy"),
            (ErrorKind::Cloudflare, "Cloudflare"),
            (ErrorKind::Login, "setup"),
            (ErrorKind::Storage, "--library"),
        ] {
            let hint = error_hint(kind).expect("hint for typical error");
            assert!(hint.contains(needle), "{kind:?}: {hint}");
        }
        assert!(error_hint(ErrorKind::Validation).is_none());
        assert!(error_hint(ErrorKind::Status).is_none());

        let failed = report::BookReport::failed_with_kind(
            7,
            "заблокировано".into(),
            ErrorKind::Cloudflare,
            2,
        );
        let value: serde_json::Value = serde_json::to_value(&failed).unwrap();
        assert_eq!(value["error_kind"], "cloudflare");
        assert_eq!(value["error"], "заблокировано");
        assert!(value.get("hint").is_none(), "отчёт не меняет схему");
    }

    #[tokio::test]
    async fn run_with_transport_context_emits_channel_events_and_writes_report_file() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred");
        std::fs::write(&cred, "FLIBUSTA_USER=u\nFLIBUSTA_PASS=p\n").unwrap();
        let report_path = dir.path().join("reports").join("out.json");

        let transport = MockTransport::new()
            .with_text(
                "http://mock.local/p/login",
                200,
                b"<a href=\"/user/logout\">out</a>".to_vec(),
            )
            .with_file("http://mock.local/b/42/download", VALID_FB2.to_vec());

        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--cred",
            cred.to_str().unwrap(),
            "--report",
            "json",
            "--report-file",
            report_path.to_str().unwrap(),
            "42",
        ]);
        let (sink, mut rx) = crate::events::ChannelEventSink::channel(16);
        let ctx = RunContext::silent().with_events(Arc::new(sink));
        let mut sink_out = io::sink();
        let code = run_with_transport_context(
            &cli,
            Some("http://mock.local/"),
            Some(Arc::new(transport)),
            &mut sink_out,
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(code, 0);

        let mut saw_phase = false;
        let mut saw_plan = false;
        let mut saw_book = false;
        let mut saw_finished = false;
        while let Some(event) = rx.try_recv() {
            match event {
                RunEvent::PhaseChanged(_) => saw_phase = true,
                RunEvent::PlanReady { books, .. } => {
                    assert_eq!(books.len(), 1);
                    assert_eq!(books[0].id, 42);
                    saw_plan = true;
                }
                RunEvent::BookFinished(report) => {
                    assert_eq!(report.id, 42);
                    assert_eq!(report.status, report::Status::Ok);
                    saw_book = true;
                }
                RunEvent::Finished(summary) => {
                    assert_eq!(summary.ok, 1);
                    saw_finished = true;
                }
                _ => {}
            }
        }
        assert!(saw_phase && saw_plan && saw_book && saw_finished);

        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
        assert_eq!(saved["summary"]["ok"], 1);
        assert_eq!(saved["books"][0]["id"], 42);
    }

    #[tokio::test]
    async fn run_with_transport_context_accepts_silent_sink() {
        let dir = tempfile::tempdir().unwrap();
        let cred = dir.path().join("cred");
        std::fs::write(&cred, "FLIBUSTA_USER=u\nFLIBUSTA_PASS=p\n").unwrap();
        let transport = MockTransport::new()
            .with_text(
                "http://mock.local/p/login",
                200,
                b"<a href=\"/user/logout\">out</a>".to_vec(),
            )
            .with_file("http://mock.local/b/42/download", VALID_FB2.to_vec());
        let cli = Cli::parse_from([
            "flibusta-rs",
            "--library",
            dir.path().to_str().unwrap(),
            "--cred",
            cred.to_str().unwrap(),
            "--report",
            "json",
            "42",
        ]);
        let ctx = RunContext::silent();
        let mut out = Vec::new();
        let code = run_with_transport_context(
            &cli,
            Some("http://mock.local/"),
            Some(Arc::new(transport)),
            &mut out,
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["summary"]["ok"], 1);
    }
}
