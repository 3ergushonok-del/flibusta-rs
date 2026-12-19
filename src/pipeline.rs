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
use tokio::time::{self, Instant};

use crate::{
    check,
    cli::{Cli, ReportFormat},
    config::{self, Config, ConfigError},
    credentials::{self, CredentialStore, KeyringStore},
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
        serde_json::to_writer_pretty(
            &mut *output,
            &report::FatalReport {
                mode: "fatal",
                error_kind: kind,
                error: message,
            },
        )?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(EXIT_CONFIG)
}

fn plan_book_from_candidate(candidate: &Candidate) -> PlanBook {
    PlanBook {
        id: candidate.id,
        title: candidate.title.clone(),
        author: candidate.author.clone(),
        order: candidate.order,
    }
}

/// Кэшированный однократный результат `config::load_creds`.
enum CredCache {
    Loaded((String, String)),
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
            Ok(loaded) => CredCache::Loaded(loaded.into_pair()),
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

fn emit_hint_once(kind: ErrorKind, seen: &mut Vec<ErrorKind>) {
    if let Some(hint) = error_hint(kind) {
        if !seen.contains(&kind) {
            seen.push(kind);
            eprintln!("подсказка: {hint}");
        }
    }
}

fn build_session(
    cfg: &Config,
    deferred_base_error: Option<&ConfigError>,
    timeouts: Timeouts,
    transport: Option<&Arc<dyn Transport>>,
) -> Result<Session, (String, ErrorKind)> {
    if let Some(err) = deferred_base_error {
        return Err((format!("ошибка конфигурации: {err}"), ErrorKind::Validation));
    }
    let result = match transport {
        Some(custom) => Session::with_transport(&cfg.base_url, timeouts, Arc::clone(custom)),
        None => Session::new_with_proxy(&cfg.base_url, timeouts, cfg.proxy.as_deref()),
    };
    result.map_err(|error| (format!("ошибка конфигурации: {error}"), error.kind()))
}

pub(crate) async fn run_with_transport(
    cli: Cli,
    base: &str,
    transport: Option<Arc<dyn Transport>>,
    output: &mut impl Write,
    base_is_explicit: bool,
) -> io::Result<ExitCode> {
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
        return fatal(
            output,
            cli.report,
            ErrorKind::Validation,
            format!(
                "ошибка: --jobs должен быть от 1 до 64, получено {}",
                cli.jobs
            ),
        );
    }
    if !(1..=10_000).contains(&cli.max_books) {
        return fatal(
            output,
            cli.report,
            ErrorKind::Validation,
            format!(
                "ошибка: --max-books должен быть от 1 до 10000, получено {}",
                cli.max_books
            ),
        );
    }
    if cli.books.is_empty() && cli.from_report.is_none() && !cli.check {
        return fatal(
            output,
            cli.report,
            ErrorKind::Validation,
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
                return fatal(
                    output,
                    cli.report,
                    ErrorKind::Validation,
                    format!(
                        "ошибка: не удалось прочитать отчёт {}: {error}",
                        report_path.display()
                    ),
                );
            }
        }
    }

    // Аудит --check полностью оффлайновый: не валидируем URL и прокси.
    if cli.check {
        let library = match config::library_dir_configured(cli.library.as_deref()) {
            Ok(library) => library,
            Err(error) => {
                return fatal(
                    output,
                    cli.report,
                    ErrorKind::Validation,
                    format!("ошибка конфигурации: {error}"),
                );
            }
        };
        return check::run_check(&library, &cli, &manifest_ids, output);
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
            return fatal(
                output,
                cli.report,
                ErrorKind::Validation,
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
    if let Err(error) = store::target_dir(&cfg.library, cli.dest.as_deref()) {
        return fatal(
            output,
            cli.report,
            ErrorKind::Validation,
            format!("ошибка конфигурации: {error}"),
        );
    }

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
    let mut hinted_kinds: Vec<ErrorKind> = Vec::new();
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

    for (raw, query) in raw_queries.iter().zip(queries) {
        let result = match query {
            QueryKind::Id(id) => Ok(vec![Candidate {
                id,
                title: String::new(),
                author: None,
                order: None,
            }]),
            QueryKind::Text(text) if text.is_empty() => {
                Err(("пустой запрос".into(), ErrorKind::Validation))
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
                        Err((msg, kind)) => return fatal(output, cli.report, kind, msg),
                    }
                }
                if !resolve_login_tried {
                    resolve_login_tried = true;
                    match load_creds_once(&mut cached_creds, &cfg, &keyring) {
                        CredCache::Loaded(creds) => {
                            let client = session.as_ref().expect("session just initialized");
                            if let Err(error) = client.refresh(0, creds).await {
                                eprintln!(
                                    "предупреждение: не удалось авторизоваться перед поиском ({error}); поиск продолжится, сессия обновится при необходимости"
                                );
                            }
                        }
                        CredCache::Failed { message, missing } => {
                            if cli.cred.is_some() {
                                return fatal(
                                    output,
                                    cli.report,
                                    ErrorKind::Login,
                                    message.clone(),
                                );
                            }
                            if !missing {
                                eprintln!("предупреждение: {message}");
                            }
                        }
                    }
                }
                let resolve_creds = match cached_creds.as_ref() {
                    Some(CredCache::Loaded(creds)) => Some(creds),
                    _ => None,
                };
                resolve_text(
                    session.as_ref().expect("session just initialized"),
                    resolve_creds,
                    &text,
                    intent,
                )
                .await
            }
        };

        // Превышение --max-books по одному запросу — только его query_error:
        // остальные запросы пакета продолжают разрешаться и качаться.
        let (error, kind) = match result {
            Ok(books) if books.is_empty() => ("ничего не найдено".into(), ErrorKind::Status),
            Ok(books) if books.len() > cli.max_books && !cli.allow_many => (
                format!(
                    "найдено {} книг при пределе {} — уточните запрос или добавьте --allow-many",
                    books.len(),
                    cli.max_books
                ),
                ErrorKind::Validation,
            ),
            Ok(books) => {
                planned.extend(books.into_iter().filter(|book| seen.insert(book.id)));
                continue;
            }
            Err(error) => error,
        };
        eprintln!("не удалось разрешить запрос «{raw}»: {error}");
        emit_hint_once(kind, &mut hinted_kinds);
        query_errors.push(QueryFailure::new(raw.clone(), error, kind));
    }

    if cli.dry_run {
        print_plan(&planned);
        let plan_books: Vec<PlanBook> = planned.iter().map(plan_book_from_candidate).collect();
        let plan = report::Plan {
            mode: "plan",
            total: plan_books.len(),
            books: &plan_books,
            query_errors: &query_errors,
        };
        if cli.report == ReportFormat::Json {
            serde_json::to_writer_pretty(&mut *output, &plan)?;
            writeln!(output)?;
            output.flush()?;
        } else {
            report::emit_line(output, &plan)?;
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
        return Ok(code);
    }

    if planned.is_empty() {
        let summary = write_summary(output, cli.report, &[], &query_errors, 0)?;
        if cli.from_report.is_some() && query_errors.is_empty() {
            return Ok(summary.exit_code());
        }
        return Ok(EXIT_CONFIG);
    }

    let target = match store::target_dir(&cfg.library, cli.dest.as_deref()) {
        Ok(target) => target,
        Err(e) => {
            return fatal(
                output,
                cli.report,
                ErrorKind::Validation,
                format!("ошибка конфигурации: {e}"),
            );
        }
    };
    let mut existing_map = match store::scan(&target) {
        Ok(index) => index,
        Err(e) => {
            return fatal(
                output,
                cli.report,
                ErrorKind::Storage,
                format!("не удалось прочитать библиотеку {}: {e}", target.display()),
            );
        }
    };

    // Повреждённый, но непустой файл с нужным id не должен маскироваться под
    // status=exists: такие id исключаем из индекса и перекачиваем с --force.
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
            let valid =
                tokio::task::spawn_blocking(move || validate::check_book_file(&path).is_ok())
                    .await
                    .unwrap_or(false);
            (id, valid)
        }))
        .buffer_unordered(cli.jobs.min(planned.len()).max(1));
        while let Some((id, valid)) = check_stream.next().await {
            if !valid {
                existing_map.remove(&id);
                invalid_existing.insert(id);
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
            Err((msg, kind)) => return fatal(output, cli.report, kind, msg),
        }
    }

    let downloads = if let Some(session) = session.as_ref().filter(|_| needs_download) {
        // Сбрасываем кэш сбоя логина, если он возник на фазе поиска.
        session.clear_refresh_error();
        Some(
            start_downloads(
                session,
                &cfg,
                &mut cached_creds,
                transport.as_ref(),
                &keyring,
            )
            .await,
        )
    } else {
        None
    };
    let fatal_error = matches!(downloads, Some(Err(_)));
    if let Some(Err(error)) = &downloads {
        eprintln!("{}", error.0);
        emit_hint(error.1);
    }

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
                let known = if force {
                    None
                } else {
                    existing
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&candidate.id)
                };
                let existing = Arc::clone(&existing);
                let invalid_existing = Arc::clone(&invalid_existing);
                async move {
                    if let Some(book) = known {
                        return BookReport::exists(
                            candidate.id,
                            book.path.display().to_string(),
                            book.bytes,
                            0,
                        );
                    }
                    let (creds, fetcher) = match downloads {
                        Some(Ok(downloads)) => downloads,
                        Some(Err(error)) => {
                            return BookReport::failed_with_kind(
                                candidate.id,
                                error.0.clone(),
                                error.1,
                                0,
                            )
                        }
                        None => unreachable!("all books have already been saved"),
                    };
                    let overwrite_existing = force || invalid_existing.contains(&candidate.id);
                    download_candidate(
                        session.expect("session required for downloads"),
                        fetcher,
                        creds,
                        target,
                        candidate,
                        force,
                        overwrite_existing,
                        existing,
                        position + 1,
                        total_planned,
                    )
                    .await
                }
            }),
    )
    .buffered(concurrency);
    let mut books = Vec::new();
    // In JSON Lines mode, emit results immediately in plan order.
    while let Some(book) = results.next().await {
        if cli.report == ReportFormat::Jsonl {
            report::emit_line(output, &book)?;
        }
        if let Some(kind) = book.error_kind {
            emit_hint_once(kind, &mut hinted_kinds);
        }
        books.push(book);
    }

    let login_count = session.map_or(0, Session::generation);
    let summary = write_summary(output, cli.report, &books, &query_errors, login_count)?;
    Ok(if fatal_error {
        EXIT_CONFIG
    } else {
        summary.exit_code()
    })
}

async fn start_downloads(
    session: &Session,
    cfg: &Config,
    cached_creds: &mut Option<CredCache>,
    transport: Option<&Arc<dyn Transport>>,
    keyring: &dyn CredentialStore,
) -> Result<((String, String), Fetcher), (String, ErrorKind)> {
    let creds = match load_creds_once(cached_creds, cfg, keyring) {
        CredCache::Loaded(creds) => creds.clone(),
        CredCache::Failed { message, .. } => return Err((message.clone(), ErrorKind::Login)),
    };
    let fetcher = match transport {
        Some(custom) => Fetcher::with_transport(
            Arc::clone(custom),
            cfg.proxy.as_ref().map(|_| Arc::clone(custom)),
            session.timeouts,
        ),
        None => Fetcher::new(cfg.proxy.as_deref(), session.timeouts).map_err(|e| {
            (
                format!("не удалось создать HTTP-клиент: {}", e.without_url()),
                ErrorKind::Network,
            )
        })?,
    };
    session.refresh(0, &creds).await.map_err(|e| {
        let kind = e.kind();
        (format!("ошибка авторизации: {e}"), kind)
    })?;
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
) -> BookReport {
    let id = candidate.id;
    let deadline = Instant::now() + session.timeouts.per_book;
    // Честный attempts и при таймауте книги: счётчик инкрементится на каждой
    // попытке внутри download_book и переживает отмену по дедлайну.
    let attempt_counter = Arc::new(AtomicU32::new(0));
    // Закачка идёт в book-<id>.part в целевой папке; остаток переживает ретраи и запуски.
    let part_path = fetch::part_path_for(target, id);
    let progress_ctx = fetch::ProgressCtx::new(progress_index, progress_total, id);
    progress_ctx.maybe_emit(0, None);
    if let Err(error) = tokio::fs::create_dir_all(target).await {
        return BookReport::failed_with_kind(
            id,
            format!("не удалось создать целевую папку: {error}"),
            ErrorKind::Storage,
            0,
        );
    }
    let (download_guard, waited) = match acquire_download_guard(target, id, deadline).await {
        Ok(guard) => guard,
        Err(error) => {
            return BookReport::failed_with_kind(
                id,
                format!("не удалось заблокировать загрузку книги: {error}"),
                ErrorKind::Storage,
                0,
            )
        }
    };
    let _download_guard = download_guard;
    if waited && !overwrite_existing {
        if let Ok(Some(book)) = store::find_existing(target, id) {
            if book.bytes > 0 {
                fetch::remove_download_artifacts(&part_path).await;
                return BookReport::exists(id, book.path.display().to_string(), book.bytes, 0);
            }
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
    let (payload, attempts) = match time::timeout_at(
        deadline,
        fetcher.download_book(
            session,
            id,
            creds,
            &attempt_counter,
            &fetch::DownloadCtx {
                part_path: &part_path,
                force: force_redownload,
                progress: Some(&progress_ctx),
            },
        ),
    )
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err((e, attempts))) => {
            if e.kind() == ErrorKind::Validation && !had_part_before {
                // Фатальная для тела закачка (напр. TooLarge/битый ZIP): свежий
                // мусор не нужен. Ранее скачанный .part не трогаем.
                fetch::remove_download_artifacts(&part_path).await;
            }
            return BookReport::failed_with_kind(id, e.to_string(), e.kind(), attempts);
        }
        Err(_) => {
            return BookReport::failed_with_kind(
                id,
                "превышен общий таймаут книги".into(),
                ErrorKind::Network,
                attempt_counter.load(Ordering::Relaxed),
            )
        }
    };

    let downloaded = tokio::fs::metadata(&payload).await.map_or(0, |m| m.len());
    progress_ctx.finish(downloaded, (downloaded > 0).then_some(downloaded));

    let target = target.to_path_buf();
    // Сохранение (валидация, SHA-256, атомарная публикация) не обрываем по
    // сетевому дедлайну и дожидаемся blocking-задачи: иначе уже опубликованная
    // книга могла бы сопровождаться отчётом failed/timeout или полный .part
    // удалялся бы под работающим потоком.
    match tokio::task::spawn_blocking(move || {
        save_candidate(target, candidate, payload, overwrite_existing, index)
    })
    .await
    {
        Ok(Ok((store::WriteOutcome::Written(book), sha256))) => {
            BookReport::ok(id, book.path.display().to_string(), book.bytes, attempts)
                .with_sha256(sha256)
        }
        Ok(Ok((store::WriteOutcome::Exists(book), _))) => {
            BookReport::exists(id, book.path.display().to_string(), book.bytes, attempts)
        }
        Ok(Err((error, kind))) => BookReport::failed_with_kind(id, error, kind, attempts),
        Err(e) => BookReport::failed_with_kind(
            id,
            format!("задача записи завершилась с ошибкой: {e}"),
            ErrorKind::Storage,
            attempts,
        ),
    }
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
) -> io::Result<(DownloadGuard, bool)> {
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
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "не удалось дождаться блокировки загрузки книги",
            ));
        }
        time::sleep(Duration::from_millis(50)).await;
        match file.try_lock_exclusive() {
            Ok(()) => return Ok((DownloadGuard { _file: file }, true)),
            Err(error) if is_lock_contended(&error) => {}
            Err(error) => return Err(error),
        }
    }
}

fn save_candidate(
    target: PathBuf,
    candidate: Candidate,
    part_path: PathBuf,
    force: bool,
    index: Arc<std::sync::Mutex<HashMap<u64, store::StoredBook>>>,
) -> Result<(store::WriteOutcome, Option<String>), (String, ErrorKind)> {
    let payload = std::fs::File::open(&part_path).map_err(|e| {
        (
            format!("не удалось открыть загруженный файл: {e}"),
            ErrorKind::Storage,
        )
    })?;
    let mut book = match validate::extract_book(payload) {
        Ok(book) => book,
        Err(e) => {
            // Битый FB2/ZIP удаляем; ошибку чтения (Storage) не считаем порчей
            // и оставляем .part для повторного сохранения без перезагрузки.
            if e.kind() == ErrorKind::Validation {
                fetch::remove_download_artifacts_sync(&part_path);
            }
            return Err((e.to_string(), e.kind()));
        }
    };
    let id = candidate.id;
    let fb2_author = book.metadata.authors.join(", ");
    let author = if !fb2_author.trim().is_empty() {
        fb2_author
    } else {
        candidate
            .author
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| "Неизвестный автор".into())
    };
    let title = book
        .metadata
        .title
        .clone()
        .or_else(|| (!candidate.title.is_empty()).then_some(candidate.title))
        .unwrap_or_else(|| format!("book-{id}"));
    // Серия из FB2-метаданных осмысленно используется в имени файла.
    let name = store::file_name_for(id, &author, &title, book.metadata.sequence.as_ref());
    let (outcome, sha256) =
        store::save_indexed_with_sha256(&target, id, &name, &mut book.file, force, &index)
            .map_err(|e| {
                (
                    format!("не удалось сохранить {}: {e}", target.join(name).display()),
                    ErrorKind::Storage,
                )
            })?;
    // Публикация состоялась (или книга уже была): .part больше не нужен.
    drop(book.file);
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

fn print_plan(planned: &[Candidate]) {
    eprintln!("план: {} книг(и)", planned.len());
    for candidate in planned {
        let order = candidate
            .order
            .map(|number| format!("{number}. "))
            .unwrap_or_default();
        let author = candidate
            .author
            .as_ref()
            .map(|name| format!(" — {name}"))
            .unwrap_or_default();
        let title = if candidate.title.is_empty() {
            "(название уточнится при закачке)"
        } else {
            &candidate.title
        };
        eprintln!("  [{:>8}] {order}{title}{author}", candidate.id);
    }
}

/// Разрешает свободный текст в список книг.
type ResolveResult = Result<Vec<Candidate>, (String, ErrorKind)>;

fn is_fatal_resolve_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::Network | ErrorKind::Cloudflare | ErrorKind::Login
    )
}

fn merge_nonfatal_error(saved: &mut Option<(String, ErrorKind)>, next: (String, ErrorKind)) {
    let replace = match saved {
        None => true,
        Some((_, ErrorKind::Validation)) => !matches!(next.1, ErrorKind::Validation),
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
) -> ResolveResult {
    match intent {
        Intent::Author => resolve_author(session, creds, text).await,
        Intent::Cycle => resolve_cycle(session, creds, text).await,
        Intent::Title => resolve_title(session, creds, text).await,
        Intent::Auto => {
            // Порядок: автор → цикл → название. Автор самый узкий, название — самый шумный.
            // Неоднозначность автора или цикла (Validation) не роняет цепочку: пробуем
            // дальше, а фатальные Network/Cloudflare/Login останавливают цепочку сразу.
            let mut saved_error: Option<(String, ErrorKind)> = None;
            match resolve_author(session, creds, text).await {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(_) => {}
                Err(error) if is_fatal_resolve_error(error.1) => return Err(error),
                Err(error) => merge_nonfatal_error(&mut saved_error, error),
            }
            match resolve_cycle(session, creds, text).await {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(_) => {}
                Err(error) if is_fatal_resolve_error(error.1) => return Err(error),
                Err(error) => merge_nonfatal_error(&mut saved_error, error),
            }
            match resolve_title(session, creds, text).await {
                Ok(found) if !found.is_empty() => Ok(found),
                Ok(_) => match saved_error {
                    Some(error) => Err(error),
                    None => Ok(Vec::new()),
                },
                Err(error) if is_fatal_resolve_error(error.1) => Err(error),
                Err(error) => match saved_error {
                    Some(prev) if !matches!(prev.1, ErrorKind::Validation) => Err(prev),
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
        .map_err(|e| (e.to_string(), e.kind()))?;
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
        return Err((
            format!("несколько авторов, уточни:\n{}", list.join("\n")),
            ErrorKind::Validation,
        ));
    };

    let page = session
        .get_text_search(&resolve::author_url(target.id), creds)
        .await
        .map_err(|e| (e.to_string(), e.kind()))?;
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
        .map_err(|e| (e.to_string(), e.kind()))?;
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
        return Err((
            format!("несколько циклов, уточни:\n{}", list.join("\n")),
            ErrorKind::Validation,
        ));
    };

    let page = session
        .get_text_search(&resolve::cycle_url(target.id), creds)
        .await
        .map_err(|e| (e.to_string(), e.kind()))?;
    let books = resolve::parse_sequence_page(&page);
    Ok(resolve::dedupe_by_title(books))
}

async fn resolve_title(
    session: &Session,
    creds: Option<&(String, String)>,
    title: &str,
) -> ResolveResult {
    let url = resolve::search_books_url(title);
    let html = session
        .get_text_search(&url, creds)
        .await
        .map_err(|e| (e.to_string(), e.kind()))?;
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
        eprintln!(
            "выбрано издание [{}] {}, отброшено {}: \n{}",
            best.id,
            best.title,
            rest.len(),
            dropped.join("\n")
        );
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
        let (_, kind) = resolve_text(&session, None, "Запрос", Intent::Auto)
            .await
            .unwrap_err();
        assert_eq!(kind, ErrorKind::Cloudflare);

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
        let (_, kind) = resolve_text(&session, None, "Запрос", Intent::Auto)
            .await
            .unwrap_err();
        assert_eq!(kind, ErrorKind::Cloudflare);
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
        let (guard, waited) = acquire_download_guard(dir.path(), 7, deadline)
            .await
            .unwrap();
        assert!(!waited);
        let dir_path = dir.path().to_path_buf();
        let waiter = tokio::spawn(async move {
            acquire_download_guard(&dir_path, 7, Instant::now() + Duration::from_secs(5)).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiter.is_finished());
        drop(guard);
        let (guard2, waited2) = waiter.await.unwrap().unwrap();
        assert!(waited2);
        drop(guard2);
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
}
