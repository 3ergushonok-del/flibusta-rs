//! Streaming downloads, retry budgets and coordinated session renewal.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use futures_util::StreamExt;
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect, Client, StatusCode, Url,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::{
    errors::{classify_io_error, ErrorCategory, ErrorCode, ErrorDetail, NetErrorKind},
    events::{EventSink, RunEvent},
    report::ErrorKind,
    session::{
        is_cloudflare_meta, jittered_delay, looks_like_captcha_body, looks_like_cloudflare_body,
        looks_like_login_page, parse_retry_after_value, Session, SessionError, Timeouts, UA,
    },
    transport::{HttpTransport, ResponseMeta, StreamResponse, Transport, TransportError},
    validate::{self, MAX_DOWNLOAD_BYTES},
};

const ATTEMPTS: u32 = 4;
const MAX_PAGE_PREFIX: usize = 64 * 1024;
const MAX_STATIC_REDIRECTS: usize = 10;

/// Путь частичной закачки в целевой папке: `<папка>/book-<id>.part`.
/// Имя предсказуемо по id, поэтому повторный запуск находит остаток.
pub fn part_path_for(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("book-{id}.part"))
}

fn staging_path_for(part: &Path) -> PathBuf {
    with_suffix(part, ".staging")
}

fn part_meta_path(part: &Path) -> PathBuf {
    with_suffix(part, ".meta")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "book.part".into());
    name.push(suffix);
    path.with_file_name(name)
}

async fn part_len(part: &Path) -> u64 {
    tokio::fs::metadata(part).await.map_or(0, |m| m.len())
}

/// Удаляет `.part`, его staging и sidecar с валидаторами.
pub async fn remove_download_artifacts(part: &Path) {
    let _ = tokio::fs::remove_file(part).await;
    let _ = tokio::fs::remove_file(staging_path_for(part)).await;
    let _ = tokio::fs::remove_file(part_meta_path(part)).await;
}

pub fn remove_download_artifacts_sync(part: &Path) {
    let _ = std::fs::remove_file(part);
    let _ = std::fs::remove_file(staging_path_for(part));
    let _ = std::fs::remove_file(part_meta_path(part));
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PartValidators {
    etag: Option<String>,
    last_modified: Option<String>,
}

impl PartValidators {
    fn from_meta(meta: &ResponseMeta) -> Self {
        let header = |name: &str| {
            meta.header(name)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Self {
            etag: header("etag"),
            last_modified: header("last-modified"),
        }
    }

    fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }

    /// Сильный ETag предпочтительнее Last-Modified (RFC 9110 If-Range).
    fn if_range(&self) -> Option<&str> {
        self.etag
            .as_deref()
            .filter(|etag| !etag.starts_with("W/"))
            .or(self.last_modified.as_deref())
    }

    fn conflicts_with(&self, meta: &ResponseMeta) -> bool {
        let response = Self::from_meta(meta);
        let differs = |stored: &Option<String>, got: &Option<String>| matches!((stored, got), (Some(a), Some(b)) if a != b);
        differs(&self.etag, &response.etag) || differs(&self.last_modified, &response.last_modified)
    }
}

async fn load_validators(part: &Path) -> Option<PartValidators> {
    let bytes = tokio::fs::read(part_meta_path(part)).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn write_validators(part: &Path, validators: &PartValidators) {
    let path = part_meta_path(part);
    if validators.is_empty() {
        let _ = tokio::fs::remove_file(path).await;
    } else if let Ok(bytes) = serde_json::to_vec(validators) {
        if tokio::fs::write(&path, bytes).await.is_err() {
            // Не оставляем устаревший .part.meta от прошлой версии книги.
            let _ = tokio::fs::remove_file(&path).await;
        }
    } else {
        let _ = tokio::fs::remove_file(&path).await;
    }
}

async fn record_validators_replace(part: &Path, meta: &ResponseMeta) {
    write_validators(part, &PartValidators::from_meta(meta)).await;
}

async fn record_validators_merge(part: &Path, meta: &ResponseMeta) {
    let response = PartValidators::from_meta(meta);
    if response.is_empty() {
        return;
    }
    let mut validators = load_validators(part).await.unwrap_or_default();
    if response.etag.is_some() {
        validators.etag = response.etag;
    }
    if response.last_modified.is_some() {
        validators.last_modified = response.last_modified;
    }
    write_validators(part, &validators).await;
}

async fn part_is_valid_book(part: &Path) -> bool {
    let part = part.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::File::open(part)
            .ok()
            .is_some_and(|file| validate::extract_book(file).is_ok())
    })
    .await
    .unwrap_or(false)
}

/// Разбор начала `Content-Range: bytes <start>-<end>/<total>` (или `*`).
pub fn parse_content_range_start(value: &str) -> Option<u64> {
    let (unit, rest) = value.trim().split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    rest.trim_start().split('-').next()?.trim().parse().ok()
}

fn range_headers(existing: u64) -> Vec<(String, String)> {
    if existing > 0 {
        vec![("Range".to_string(), format!("bytes={existing}-"))]
    } else {
        Vec::new()
    }
}

/// Контекст прогресса одной книги: публикует `RunEvent::DownloadProgress` в
/// заданный [`EventSink`] либо строки `[i/N] id ...` в stderr, не чаще раза
/// в секунду (первая и финальная — всегда).
pub struct ProgressCtx {
    index: usize,
    total: usize,
    id: u64,
    last_emit: std::sync::Mutex<Option<Instant>>,
    events: Option<Arc<dyn EventSink>>,
}

impl ProgressCtx {
    pub fn new(index: usize, total: usize, id: u64) -> Self {
        Self {
            index,
            total,
            id,
            last_emit: std::sync::Mutex::new(None),
            events: None,
        }
    }

    /// Направляет события прогресса в указанный [`EventSink`] вместо `stderr`.
    pub fn with_events(mut self, events: Arc<dyn EventSink>) -> Self {
        self.events = Some(events);
        self
    }

    /// Публикует произвольное событие в привязанный [`EventSink`], если он задан.
    pub fn emit_event(&self, event: RunEvent) {
        if let Some(sink) = &self.events {
            sink.emit(event);
        }
    }

    pub fn maybe_emit(&self, received: u64, total_bytes: Option<u64>) {
        self.emit(received, total_bytes, false);
    }

    pub fn finish(&self, received: u64, total_bytes: Option<u64>) {
        self.emit(received, total_bytes, true);
    }

    fn emit(&self, received: u64, total_bytes: Option<u64>, force: bool) {
        let now = Instant::now();
        {
            let mut last = self.last_emit.lock().unwrap_or_else(|e| e.into_inner());
            if !progress_due(*last, now, force) {
                return;
            }
            *last = Some(now);
        }
        if let Some(sink) = &self.events {
            sink.emit(RunEvent::DownloadProgress {
                index: self.index,
                total: self.total,
                id: self.id,
                received,
                total_bytes,
            });
            return;
        }
        let line = format_progress(self.index, self.total, self.id, received, total_bytes);
        let _ = io::Write::write_all(&mut io::stderr(), format!("{line}\n").as_bytes());
    }
}

fn progress_due(last: Option<Instant>, now: Instant, force: bool) -> bool {
    force || last.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1))
}

/// `[i/N] id <pct>%` по байтам; без известной длины — принятые байты.
pub fn format_progress(
    index: usize,
    total: usize,
    id: u64,
    received: u64,
    total_bytes: Option<u64>,
) -> String {
    match total_bytes.filter(|size| *size > 0) {
        Some(size) => format!(
            "[{index}/{total}] {id} {}%",
            (received.saturating_mul(100) / size).min(100)
        ),
        None => format!("[{index}/{total}] {id} {received} байт"),
    }
}

/// Что делать с ответом на Range-запрос: дописывать (206 с верным
/// Content-Range) или писать заново (200 — сервер проигнорировал Range).
#[derive(PartialEq, Eq)]
enum RangePlan {
    Append,
    Fresh,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("книга не найдена (404)")]
    NotFound,
    #[error("сессия не авторизована")]
    Unauthorized,
    #[error("доступ запрещён ({0})")]
    Forbidden(StatusCode),
    #[error("сервер вернул статус {0}")]
    Status(StatusCode),
    #[error("сервер вернул Cloudflare challenge ({0})")]
    Cloudflare(StatusCode),
    #[error("сервер запросил капчу ({0})")]
    Captcha(StatusCode),
    #[error("превышен лимит запросов (429)")]
    RateLimited { retry_after: Option<Duration> },
    #[error("не удалось подтвердить сессию: {0}")]
    Login(SessionError),
    #[error("ошибка транспорта: {0}")]
    Transport(TransportError),
    #[error("сетевая ошибка: {0}")]
    Network(String),
    #[error("размер ответа превышает {MAX_DOWNLOAD_BYTES} байт")]
    TooLarge,
    #[error("ответ не является книгой (ожидался FB2 или ZIP с FB2)")]
    InvalidBook,
    #[error("запрещённый редирект: {0}")]
    BlockedRedirect(String),
    #[error("не удалось записать временный файл: {0}")]
    Temp(#[from] io::Error),
}

impl FetchError {
    fn from_transport(error: TransportError) -> Self {
        match error {
            TransportError::BlockedRedirect(reason) => Self::BlockedRedirect(reason),
            TransportError::Network {
                kind: NetErrorKind::Redirect,
                message,
                ..
            } => Self::BlockedRedirect(message),
            TransportError::TooLarge => Self::TooLarge,
            other => Self::Transport(other),
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Cloudflare(_) | Self::RateLimited { .. } => true,
            Self::Transport(error) => {
                !matches!(
                    error,
                    TransportError::BlockedRedirect(_)
                        | TransportError::Io { .. }
                        | TransportError::TooLarge
                ) && matches!(error.error_code().category(), ErrorCategory::Retryable)
            }
            Self::Status(status) => {
                status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
            }
            Self::NotFound
            | Self::Unauthorized
            | Self::Forbidden(_)
            | Self::Captcha(_)
            | Self::Login(_)
            | Self::TooLarge
            | Self::InvalidBook
            | Self::BlockedRedirect(_)
            | Self::Temp(_) => false,
        }
    }

    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::NotFound => ErrorCode::NotFound,
            Self::Unauthorized => ErrorCode::SessionExpired,
            Self::Forbidden(_) => ErrorCode::Forbidden,
            Self::Status(StatusCode::UNAUTHORIZED) => ErrorCode::SessionExpired,
            Self::Status(StatusCode::FORBIDDEN) => ErrorCode::Forbidden,
            Self::Status(StatusCode::NOT_FOUND) => ErrorCode::NotFound,
            Self::Status(StatusCode::TOO_MANY_REQUESTS) => ErrorCode::RateLimited,
            Self::Status(status) if status.is_server_error() => ErrorCode::ServerError,
            Self::Status(_) => ErrorCode::HttpStatus,
            Self::Cloudflare(_) => ErrorCode::CloudflareChallenge,
            Self::Captcha(_) => ErrorCode::CaptchaRequired,
            Self::RateLimited { .. } => ErrorCode::RateLimited,
            Self::Login(session_error) => session_error.error_code(),
            Self::Transport(error) => error.error_code(),
            Self::Network(_) => ErrorCode::NetworkOther,
            Self::TooLarge => ErrorCode::TooLarge,
            Self::InvalidBook => ErrorCode::InvalidBook,
            Self::BlockedRedirect(_) => ErrorCode::BlockedRedirect,
            Self::Temp(error) => classify_io_error(error).to_error_code(),
        }
    }

    pub fn error_detail(&self) -> ErrorDetail {
        match self {
            Self::Login(session_error) => session_error.error_detail(),
            Self::Transport(error) => error.error_detail(),
            Self::Forbidden(status)
            | Self::Cloudflare(status)
            | Self::Captcha(status)
            | Self::Status(status) => ErrorDetail::from_code(self.error_code(), self.to_string())
                .with_http_status(status.as_u16()),
            Self::RateLimited { retry_after } => {
                let mut detail = ErrorDetail::from_code(self.error_code(), self.to_string())
                    .with_http_status(StatusCode::TOO_MANY_REQUESTS.as_u16());
                if let Some(delay) = retry_after {
                    detail = detail.with_retry_after_ms(delay.as_millis() as u64);
                }
                detail
            }
            Self::NotFound => ErrorDetail::from_code(self.error_code(), self.to_string())
                .with_http_status(StatusCode::NOT_FOUND.as_u16()),
            Self::Temp(error) => ErrorDetail::from_code(self.error_code(), self.to_string())
                .with_source_kind(classify_io_error(error).as_str()),
            _ => ErrorDetail::from_code(self.error_code(), self.to_string()),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.error_code().kind()
    }
}

pub struct Fetcher {
    direct: Arc<dyn Transport>,
    direct_https: Option<Arc<dyn Transport>>,
    proxy: Option<Result<Arc<dyn Transport>, String>>,
    proxy_https: Option<Arc<dyn Transport>>,
}

/// Параметры одной закачки: файл `.part`, режим force и прогресс-контекст.
pub struct DownloadCtx<'a> {
    pub part_path: &'a Path,
    pub force: bool,
    pub progress: Option<&'a ProgressCtx>,
}

#[derive(Debug)]
struct SafeDnsResolver;

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let ips = resolve_host_ips_async(&host, 0).await?;
            let mut safe: Vec<SocketAddr> = Vec::with_capacity(ips.len());
            for ip in ips {
                if is_disallowed_ip(ip) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "blocked DNS resolution to private or disallowed IP",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                safe.push(SocketAddr::new(ip, 0));
            }
            let addrs: Addrs = Box::new(safe.into_iter());
            Ok(addrs)
        })
    }
}

fn static_redirect_policy() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_STATIC_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let initial = attempt.previous().first();
        if initial.is_some_and(|u| u.scheme() == "https") && attempt.url().scheme() == "http" {
            return attempt.error("blocked redirect downgrade from https to http");
        }
        // Здесь проверяем только схему, литеральные IP и .localhost без
        // синхронного DNS на потоке Tokio: для direct-клиента DNS-резолв
        // и pinning безопасных IP делает SafeDnsResolver, а для proxy — сам прокси.
        if is_allowed_redirect_target_with(attempt.url(), initial, |_, _| Vec::new()) {
            attempt.follow()
        } else {
            attempt.error("blocked redirect to private or disallowed host")
        }
    })
}

impl Fetcher {
    pub fn new(proxy: Option<&str>, timeouts: Timeouts) -> Result<Self, reqwest::Error> {
        let client = |with_safe_dns: bool, https_only: bool| {
            let builder = Client::builder()
                .user_agent(UA)
                .connect_timeout(timeouts.connect)
                .read_timeout(timeouts.read)
                .timeout(timeouts.per_book)
                .https_only(https_only)
                .redirect(static_redirect_policy());
            if with_safe_dns {
                builder.dns_resolver(Arc::new(SafeDnsResolver))
            } else {
                builder
            }
        };
        let direct: Arc<dyn Transport> =
            Arc::new(HttpTransport::new(client(true, false).no_proxy().build()?));
        let direct_https: Option<Arc<dyn Transport>> = Some(Arc::new(HttpTransport::new(
            client(true, true).no_proxy().build()?,
        )));
        let (proxy, proxy_https) = match proxy {
            Some(proxy_url) => {
                let built = reqwest::Proxy::all(proxy_url)
                    .and_then(|proxy| client(false, false).proxy(proxy).build())
                    .map_err(|error| error.without_url().to_string())
                    .map(|client| Arc::new(HttpTransport::new(client)) as Arc<dyn Transport>);
                let built_https = reqwest::Proxy::all(proxy_url)
                    .and_then(|proxy| client(false, true).proxy(proxy).build())
                    .ok()
                    .map(|client| Arc::new(HttpTransport::new(client)) as Arc<dyn Transport>);
                (Some(built), built_https)
            }
            None => (None, None),
        };
        Ok(Self {
            direct,
            direct_https,
            proxy,
            proxy_https,
        })
    }

    /// Создаёт [`Fetcher`] поверх готовых реализаций [`Transport`] (для тестов/DI).
    pub fn with_transport(
        direct: Arc<dyn Transport>,
        proxy: Option<Arc<dyn Transport>>,
        _timeouts: Timeouts,
    ) -> Self {
        Self {
            direct,
            direct_https: None,
            proxy: proxy.map(Ok),
            proxy_https: None,
        }
    }

    pub async fn download_book(
        &self,
        session: &Session,
        id: u64,
        creds: &(String, String),
        attempts: &AtomicU32,
        ctx: &DownloadCtx<'_>,
    ) -> Result<(PathBuf, u32), (FetchError, u32)> {
        let part_path = ctx.part_path;
        let force = ctx.force;
        let progress = ctx.progress;
        if force {
            // --force: старый остаток не используем, качаем с нуля.
            remove_download_artifacts(part_path).await;
        }
        // Generation, на которой уже был успешный refresh в этом вызове:
        // вторая протухшая сессия внутри той же книги (generation сменилась
        // ещё раз) снова имеет право на refresh, та же — нет.
        let mut refreshed_at: Option<u32> = None;
        let mut cloudflare_retries: u32 = 0;
        let mut forbidden_retries: u32 = 0;
        for attempt in 1..=ATTEMPTS {
            attempts.fetch_add(1, Ordering::Relaxed);
            let generation = session.generation();
            match self
                .attempt_download(session, id, part_path, true, progress)
                .await
            {
                Ok(path) => return Ok((path, attempt)),
                Err((FetchError::Unauthorized, _))
                    if refreshed_at != Some(generation) && attempt < ATTEMPTS =>
                {
                    session.refresh(generation, creds).await.map_err(|e| {
                        let mapped = match e {
                            SessionError::Cloudflare(status) => FetchError::Cloudflare(status),
                            SessionError::Captcha(status) => FetchError::Captcha(status),
                            SessionError::RateLimited { retry_after } => {
                                FetchError::RateLimited { retry_after }
                            }
                            other => FetchError::Login(other),
                        };
                        (mapped, attempt)
                    })?;
                    refreshed_at = Some(session.generation());
                }
                Err((FetchError::Cloudflare(_), retry_after))
                    if cloudflare_retries < 2 && attempt < ATTEMPTS =>
                {
                    cloudflare_retries += 1;
                    tokio::time::sleep(backoff_delay(
                        attempt,
                        retry_after,
                        delay_entropy(id, attempt),
                    ))
                    .await;
                }
                Err((
                    FetchError::Forbidden(_) | FetchError::Status(StatusCode::FORBIDDEN),
                    retry_after,
                )) if forbidden_retries < 1 && attempt < ATTEMPTS => {
                    forbidden_retries += 1;
                    tokio::time::sleep(backoff_delay(
                        attempt,
                        retry_after,
                        delay_entropy(id, attempt),
                    ))
                    .await;
                }
                Err((
                    FetchError::RateLimited {
                        retry_after: inner_after,
                    },
                    retry_after,
                )) if attempt < ATTEMPTS => {
                    tokio::time::sleep(backoff_delay(
                        attempt,
                        inner_after.or(retry_after),
                        delay_entropy(id, attempt),
                    ))
                    .await;
                }
                Err((error, retry_after))
                    if error.retryable()
                        && !matches!(error, FetchError::Cloudflare(_))
                        && attempt < ATTEMPTS =>
                {
                    tokio::time::sleep(backoff_delay(
                        attempt,
                        retry_after,
                        delay_entropy(id, attempt),
                    ))
                    .await;
                }
                Err((error, _)) => return Err((error, attempt)),
            }
        }
        unreachable!("download loop returns on its final attempt")
    }

    async fn attempt_download(
        &self,
        session: &Session,
        id: u64,
        part_path: &Path,
        allow_restart: bool,
        progress: Option<&ProgressCtx>,
    ) -> Result<PathBuf, (FetchError, Option<Duration>)> {
        let url = session.book_url(id);
        let outcome = receive_with_range_retry(
            session.transport().as_ref(),
            url.as_str(),
            part_path,
            allow_restart,
            progress,
            true,
            0,
            false,
        )
        .await;
        match outcome {
            Ok(_) => Ok(part_path.to_path_buf()),
            Err(RedirectOrError::Redirect {
                location,
                ignore_existing,
            }) => {
                self.fetch_static(&location, part_path, progress, Some(&url), ignore_existing)
                    .await
            }
            Err(RedirectOrError::Error(err)) => Err(err),
        }
    }

    async fn fetch_static(
        &self,
        location: &str,
        part_path: &Path,
        progress: Option<&ProgressCtx>,
        base: Option<&Url>,
        ignore_existing: bool,
    ) -> Result<PathBuf, (FetchError, Option<Duration>)> {
        let wants_https_only = Url::parse(location)
            .ok()
            .is_some_and(|u| u.scheme() == "https")
            || base.is_some_and(|u| u.scheme() == "https");
        let direct_transport = if wants_https_only {
            self.direct_https.as_ref().unwrap_or(&self.direct)
        } else {
            &self.direct
        };
        let direct = receive_from(
            direct_transport.as_ref(),
            location,
            part_path,
            true,
            progress,
            base,
            ignore_existing,
            true,
        )
        .await;
        let should_retry_via_proxy = match &direct {
            Err((FetchError::BlockedRedirect(_), _)) | Err((FetchError::Captcha(_), _)) => false,
            Err((FetchError::Transport(err), _)) => {
                !err.is_blocked_redirect()
                    && !matches!(err, TransportError::Io { .. } | TransportError::TooLarge)
            }
            Err((
                FetchError::Network(_)
                | FetchError::Forbidden(_)
                | FetchError::Status(StatusCode::FORBIDDEN)
                | FetchError::Cloudflare(_),
                _,
            )) => true,
            _ => false,
        };
        if should_retry_via_proxy {
            if let Some(proxy) = &self.proxy {
                let proxy = proxy.as_ref().map_err(|error| {
                    (
                        FetchError::Transport(TransportError::network(
                            NetErrorKind::Proxy,
                            error.clone(),
                        )),
                        None,
                    )
                })?;
                let proxy_transport = if wants_https_only {
                    self.proxy_https.as_ref().unwrap_or(proxy)
                } else {
                    proxy
                };
                return receive_from(
                    proxy_transport.as_ref(),
                    location,
                    part_path,
                    true,
                    progress,
                    base,
                    ignore_existing,
                    false,
                )
                .await
                .map(|_| part_path.to_path_buf());
            }
        }
        direct.map(|_| part_path.to_path_buf())
    }
}

#[derive(Debug)]
enum RedirectOrError {
    Redirect {
        location: String,
        ignore_existing: bool,
    },
    Error((FetchError, Option<Duration>)),
}

enum LocationTarget {
    Missing,
    Valid(String),
    Blocked(String),
}

/// Решение по Range-ответу: 206 с Content-Range от текущего размера части —
/// дописывать; 200 — сервер проигнорировал Range, писать заново. Прочее
/// (206 без/с чужим Content-Range, или неполный диапазон `end < total - 1`
/// при запросе `bytes=existing-`) — ошибка плана.
fn range_plan(meta: &ResponseMeta, existing: u64) -> Result<(RangePlan, Option<u64>), ()> {
    if meta.status == 206 {
        if existing == 0 {
            return Err(());
        }
        match meta
            .header("content-range")
            .and_then(crate::transport::parse_content_range)
        {
            Some((start, end, total)) if start == existing => {
                if let Some(total_size) = total {
                    if end != total_size.saturating_sub(1) {
                        return Err(());
                    }
                }
                let range_len = end - start + 1;
                Ok((RangePlan::Append, Some(range_len)))
            }
            _ => Err(()),
        }
    } else {
        Ok((RangePlan::Fresh, None))
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive_with_range_retry(
    transport: &dyn Transport,
    url: &str,
    part_path: &Path,
    allow_restart: bool,
    progress: Option<&ProgressCtx>,
    delegate_redirect: bool,
    redirect_depth: usize,
    ignore_existing: bool,
) -> Result<Vec<u8>, RedirectOrError> {
    let existing = if ignore_existing {
        0
    } else {
        part_len(part_path).await
    };
    let stored_validators = if existing > 0 {
        load_validators(part_path).await
    } else {
        None
    };
    let mut headers = range_headers(existing);
    if existing > 0 {
        if let Some(validator) = stored_validators
            .as_ref()
            .and_then(PartValidators::if_range)
        {
            headers.push(("If-Range".to_string(), validator.to_string()));
        }
    }
    let response = transport
        .get_stream(url, &headers)
        .await
        .map_err(|e| RedirectOrError::Error((FetchError::from_transport(e), None)))?;
    let meta = response.meta.clone();
    if meta.is_redirection() {
        match file_location_async(&meta, !delegate_redirect).await {
            LocationTarget::Valid(location) => {
                if delegate_redirect {
                    return Err(RedirectOrError::Redirect {
                        location,
                        ignore_existing,
                    });
                }
                if redirect_depth >= MAX_STATIC_REDIRECTS {
                    return Err(RedirectOrError::Error((
                        FetchError::BlockedRedirect("слишком много редиректов".into()),
                        None,
                    )));
                }
                return Box::pin(receive_with_range_retry(
                    transport,
                    &location,
                    part_path,
                    allow_restart,
                    progress,
                    false,
                    redirect_depth + 1,
                    ignore_existing,
                ))
                .await;
            }
            LocationTarget::Blocked(reason) => {
                return Err(RedirectOrError::Error((
                    FetchError::BlockedRedirect(reason),
                    None,
                )));
            }
            LocationTarget::Missing => {}
        }
    }
    // 416: если .part уже является полной валидной книгой, сохраняем его без
    // повторной загрузки. Иначе повторяем свежий GET без Range, не затирая
    // старый .part до подтверждения нового тела (staging-путь).
    if meta.status == 416 && existing > 0 {
        if allow_restart {
            if part_is_valid_book(part_path).await {
                let head = read_head_prefix(part_path).await;
                return Ok(head);
            }
            return Box::pin(receive_with_range_retry(
                transport,
                url,
                part_path,
                false,
                progress,
                delegate_redirect,
                redirect_depth,
                true,
            ))
            .await;
        }
        return Err(RedirectOrError::Error((
            FetchError::Status(StatusCode::RANGE_NOT_SATISFIABLE),
            None,
        )));
    }
    let (append, expected_range_len) = match range_plan(&meta, existing) {
        Ok((RangePlan::Append, range_len)) => {
            if stored_validators
                .as_ref()
                .is_some_and(|validators| validators.conflicts_with(&meta))
            {
                return Box::pin(receive_with_range_retry(
                    transport,
                    url,
                    part_path,
                    false,
                    progress,
                    delegate_redirect,
                    redirect_depth,
                    true,
                ))
                .await;
            }
            (RangePlan::Append, range_len)
        }
        Ok((RangePlan::Fresh, range_len)) => (RangePlan::Fresh, range_len),
        Err(()) if allow_restart && existing > 0 => {
            return Box::pin(receive_with_range_retry(
                transport,
                url,
                part_path,
                false,
                progress,
                delegate_redirect,
                redirect_depth,
                true,
            ))
            .await;
        }
        Err(()) => {
            return Err(RedirectOrError::Error((
                FetchError::Transport(TransportError::network(
                    NetErrorKind::Other,
                    "сервер вернул некорректный Content-Range",
                )),
                None,
            )))
        }
    };
    let base_len = if append == RangePlan::Append {
        existing
    } else {
        0
    };
    match receive_to_part(
        response,
        part_path,
        append == RangePlan::Append,
        base_len,
        expected_range_len,
        progress,
    )
    .await
    {
        Ok((head, _total)) => Ok(head),
        Err((FetchError::InvalidBook, _))
            if delegate_redirect && meta.header("location").is_some() =>
        {
            match file_location_async(&meta, false).await {
                LocationTarget::Valid(location) => Err(RedirectOrError::Redirect {
                    location,
                    ignore_existing,
                }),
                LocationTarget::Blocked(reason) => Err(RedirectOrError::Error((
                    FetchError::BlockedRedirect(reason),
                    None,
                ))),
                LocationTarget::Missing => {
                    Err(RedirectOrError::Error((FetchError::InvalidBook, None)))
                }
            }
        }
        Err(err) => Err(RedirectOrError::Error(err)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive_from(
    transport: &dyn Transport,
    url: &str,
    part_path: &Path,
    allow_restart: bool,
    progress: Option<&ProgressCtx>,
    base: Option<&Url>,
    ignore_existing: bool,
    resolve_dns: bool,
) -> Result<Vec<u8>, (FetchError, Option<Duration>)> {
    let initial = Url::parse(url)
        .map_err(|_| (FetchError::BlockedRedirect("некорректный URL".into()), None))?;
    if !is_allowed_redirect_target_async(&initial, base, resolve_dns).await {
        return Err((
            FetchError::BlockedRedirect("запрещённый целевой URL".into()),
            None,
        ));
    }
    match receive_with_range_retry(
        transport,
        url,
        part_path,
        allow_restart,
        progress,
        false,
        0,
        ignore_existing,
    )
    .await
    {
        Ok(head) => Ok(head),
        Err(RedirectOrError::Error(err)) => Err(err),
        Err(RedirectOrError::Redirect { .. }) => unreachable!(),
    }
}

fn same_host_and_port(a: &Url, b: &Url) -> bool {
    let scheme_eq = a.scheme().eq_ignore_ascii_case(b.scheme());
    let host_eq = match (a.host_str(), b.host_str()) {
        (Some(ah), Some(bh)) => ah.eq_ignore_ascii_case(bh),
        _ => false,
    };
    scheme_eq && host_eq && a.port_or_known_default() == b.port_or_known_default()
}

fn is_cgnat(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let is_this_network = octets[0] == 0;
    let is_ietf_protocol = octets[0] == 192 && octets[1] == 0 && octets[2] == 0;
    let is_benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    let is_reserved_future = octets[0] >= 240;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_cgnat(ip)
        || is_this_network
        || is_ietf_protocol
        || is_benchmark
        || is_reserved_future
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let is_unique_local = (seg[0] & 0xfe00) == 0xfc00;
    let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
    let is_site_local_deprecated = (seg[0] & 0xffc0) == 0xfec0;
    let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
    let is_benchmarking = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0;
    let is_documentation = seg[0] == 0x2001 && seg[1] == 0x0db8;
    let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
    let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
    let is_nat64 = seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0;
    let nat64_v4 = is_nat64.then(|| {
        Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        )
    });
    let is_6to4_disallowed = seg[0] == 0x2002
        && is_disallowed_ipv4(Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            (seg[1] & 0xff) as u8,
            (seg[2] >> 8) as u8,
            (seg[2] & 0xff) as u8,
        ));
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_site_local_deprecated
        || is_discard
        || is_benchmarking
        || is_documentation
        || is_teredo
        || is_nat64_local
        || nat64_v4.is_some_and(is_disallowed_ipv4)
        || is_6to4_disallowed
        || ip.to_ipv4_mapped().is_some_and(is_disallowed_ipv4)
        || ip.to_ipv4().is_some_and(is_disallowed_ipv4)
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

fn resolve_host_ips(host: &str, port: u16) -> Vec<IpAddr> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map(|addrs| addrs.map(|addr| addr.ip()).collect())
        .unwrap_or_default()
}

async fn resolve_host_ips_async(
    host: &str,
    port: u16,
) -> Result<Vec<IpAddr>, Box<dyn std::error::Error + Send + Sync>> {
    let host = host.to_string();
    tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        (host.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.map(|addr| addr.ip()).collect())
    })
    .await
    .map_err(|e| Box::new(io::Error::other(e)) as Box<dyn std::error::Error + Send + Sync>)?
    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
}

enum HostKind {
    Disallowed,
    AllowedLiteral,
    Domain(String),
}

fn classify_host(url: &Url) -> HostKind {
    let Some(host) = url.host_str() else {
        return HostKind::Disallowed;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return if is_disallowed_ip(ip) {
            HostKind::Disallowed
        } else {
            HostKind::AllowedLiteral
        };
    }
    let d = host.trim_end_matches('.').to_ascii_lowercase();
    if d == "localhost" || d.ends_with(".localhost") || d == "localhost.localdomain" {
        return HostKind::Disallowed;
    }
    HostKind::Domain(d)
}

fn is_disallowed_host_with<F>(url: &Url, resolve: F) -> bool
where
    F: Fn(&str, u16) -> Vec<IpAddr>,
{
    match classify_host(url) {
        HostKind::Disallowed => true,
        HostKind::AllowedLiteral => false,
        HostKind::Domain(d) => {
            let port = url.port_or_known_default().unwrap_or(80);
            resolve(&d, port).into_iter().any(is_disallowed_ip)
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_allowed_redirect_target(target: &Url, base: Option<&Url>) -> bool {
    is_allowed_redirect_target_with(target, base, resolve_host_ips)
}

fn is_allowed_redirect_target_with<F>(target: &Url, base: Option<&Url>, resolve: F) -> bool
where
    F: Fn(&str, u16) -> Vec<IpAddr>,
{
    if !matches!(target.scheme(), "http" | "https") || target.host().is_none() {
        return false;
    }
    if base.is_some_and(|b| b.scheme() == "https") && target.scheme() == "http" {
        return false;
    }
    if let Some(base) = base {
        if same_host_and_port(target, base) {
            return true;
        }
    }
    !is_disallowed_host_with(target, resolve)
}

async fn is_allowed_redirect_target_async(
    target: &Url,
    base: Option<&Url>,
    resolve_dns: bool,
) -> bool {
    if !matches!(target.scheme(), "http" | "https") || target.host().is_none() {
        return false;
    }
    if base.is_some_and(|b| b.scheme() == "https") && target.scheme() == "http" {
        return false;
    }
    if let Some(base) = base {
        if same_host_and_port(target, base) {
            return true;
        }
    }
    match classify_host(target) {
        HostKind::Disallowed => false,
        HostKind::AllowedLiteral => true,
        HostKind::Domain(d) => {
            if !resolve_dns {
                return true;
            }
            let port = target.port_or_known_default().unwrap_or(80);
            resolve_host_ips_async(&d, port)
                .await
                .map(|ips| !ips.is_empty() && !ips.into_iter().any(is_disallowed_ip))
                .unwrap_or(false)
        }
    }
}

async fn file_location_async(meta: &ResponseMeta, resolve_dns: bool) -> LocationTarget {
    let Some(location) = meta.header("location") else {
        return LocationTarget::Missing;
    };
    let Ok(base) = Url::parse(&meta.final_url) else {
        return LocationTarget::Blocked("некорректный базовый URL ответа".into());
    };
    let Ok(url) = base.join(location) else {
        return LocationTarget::Blocked("некорректный заголовок Location".into());
    };
    if is_allowed_redirect_target_async(&url, Some(&base), resolve_dns).await {
        LocationTarget::Valid(url.to_string())
    } else {
        LocationTarget::Blocked("переход на приватный или запрещённый адрес заблокирован".into())
    }
}

fn has_book_signature(head: &[u8]) -> bool {
    (if head.len() >= 4 {
        validate::is_zip_magic(head)
    } else {
        head.starts_with(b"PK")
    }) || head.starts_with(&[0xFF, 0xFE])
        || head.starts_with(&[0xFE, 0xFF])
        || head.starts_with(&[b'<', 0])
        || head.starts_with(&[0, b'<'])
        || String::from_utf8_lossy(head).contains("<FictionBook")
}

struct StagingSink {
    staging_path: PathBuf,
    buf: Vec<u8>,
    file: Option<tokio::io::BufWriter<tokio::fs::File>>,
    staging_created: bool,
}

impl StagingSink {
    fn new(part_path: &Path) -> Self {
        Self {
            staging_path: staging_path_for(part_path),
            buf: Vec::new(),
            file: None,
            staging_created: false,
        }
    }

    async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), FetchError> {
        if let Some(writer) = &mut self.file {
            return writer.write_all(chunk).await.map_err(FetchError::Temp);
        }
        if self.buf.len() + chunk.len() <= MAX_PAGE_PREFIX {
            self.buf.extend_from_slice(chunk);
            return Ok(());
        }
        let mut writer = tokio::io::BufWriter::new(
            tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.staging_path)
                .await
                .map_err(FetchError::Temp)?,
        );
        self.staging_created = true;
        if !self.buf.is_empty() {
            writer
                .write_all(&self.buf)
                .await
                .map_err(FetchError::Temp)?;
            self.buf.clear();
        }
        writer.write_all(chunk).await.map_err(FetchError::Temp)?;
        self.file = Some(writer);
        Ok(())
    }

    async fn commit(mut self, part_path: &Path) -> Result<(), FetchError> {
        if let Some(mut writer) = self.file.take() {
            writer.flush().await.map_err(FetchError::Temp)?;
            drop(writer);
        } else {
            self.staging_created = true;
            tokio::fs::write(&self.staging_path, &self.buf)
                .await
                .map_err(FetchError::Temp)?;
        }
        tokio::fs::rename(&self.staging_path, part_path)
            .await
            .map_err(FetchError::Temp)?;
        self.staging_created = false;
        Ok(())
    }

    async fn discard(mut self) {
        if let Some(writer) = self.file.take() {
            drop(writer);
        }
        if self.staging_created {
            self.staging_created = false;
            let _ = tokio::fs::remove_file(&self.staging_path).await;
        }
    }
}

impl Drop for StagingSink {
    fn drop(&mut self) {
        let _ = self.file.take();
        if self.staging_created {
            self.staging_created = false;
            let _ = std::fs::remove_file(&self.staging_path);
        }
    }
}

/// Потоково пишет тело ответа в `.part`: при `append` дописывает, при свежей
/// закачке буферизует/пишет в `.part.staging`, не затирая существующий `.part`
/// до подтверждения сигнатуры книги и отсутствия заглушек CF/логина.
async fn receive_to_part(
    response: StreamResponse,
    part_path: &Path,
    append: bool,
    base_len: u64,
    expected_range_len: Option<u64>,
    progress: Option<&ProgressCtx>,
) -> Result<(Vec<u8>, u64), (FetchError, Option<Duration>)> {
    let status = response.meta.status_code();
    let login_path = Url::parse(&response.meta.final_url)
        .is_ok_and(|url| matches!(url.path(), "/p/login" | "/p/login/"));
    if status == StatusCode::UNAUTHORIZED || login_path {
        return Err((FetchError::Unauthorized, None));
    }
    if !status.is_success() {
        let after = retry_after(&response.meta);
        let error = if status == StatusCode::NOT_FOUND {
            FetchError::NotFound
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            FetchError::RateLimited { retry_after: after }
        } else if is_cloudflare_meta(status, &response.meta) {
            FetchError::Cloudflare(status)
        } else if status == StatusCode::FORBIDDEN {
            FetchError::Forbidden(status)
        } else {
            FetchError::Status(status)
        };
        return Err((error, after));
    }
    let meta = response.meta.clone();
    let expected_total = match (meta.content_length, append, expected_range_len) {
        (Some(size), true, Some(range_len)) => {
            if size != range_len {
                return Err((
                    FetchError::Transport(TransportError::network(
                        NetErrorKind::Other,
                        "Content-Length не совпадает с Content-Range",
                    )),
                    None,
                ));
            }
            let total = base_len
                .checked_add(size)
                .ok_or((FetchError::TooLarge, None))?;
            if total > MAX_DOWNLOAD_BYTES {
                return Err((FetchError::TooLarge, None));
            }
            Some(total)
        }
        (Some(size), _, _) => {
            let total = base_len
                .checked_add(size)
                .ok_or((FetchError::TooLarge, None))?;
            if total > MAX_DOWNLOAD_BYTES {
                return Err((FetchError::TooLarge, None));
            }
            Some(total)
        }
        (None, true, Some(range_len)) => {
            let total = base_len
                .checked_add(range_len)
                .ok_or((FetchError::TooLarge, None))?;
            if total > MAX_DOWNLOAD_BYTES {
                return Err((FetchError::TooLarge, None));
            }
            Some(total)
        }
        (None, true, None) => meta
            .header("content-range")
            .and_then(crate::transport::parse_content_range)
            .and_then(|(_, _, total)| total),
        (None, false, _) => None,
    };

    if append {
        receive_append(
            response,
            part_path,
            base_len,
            expected_total,
            progress,
            &meta,
        )
        .await
    } else {
        receive_fresh(response, part_path, expected_total, progress, &meta).await
    }
}

async fn read_head_prefix(part_path: &Path) -> Vec<u8> {
    let Ok(mut existing_file) = tokio::fs::File::open(part_path).await else {
        return Vec::new();
    };
    let mut prefix = vec![0u8; MAX_PAGE_PREFIX];
    let mut filled = 0usize;
    while filled < prefix.len() {
        match existing_file.read(&mut prefix[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    prefix.truncate(filled);
    prefix
}

fn classify_appended_error_chunk(new_head: &[u8]) -> Result<(), (FetchError, Option<Duration>)> {
    if new_head.is_empty() || has_book_signature(new_head) {
        return Ok(());
    }
    if looks_like_captcha_body(new_head) {
        return Err((FetchError::Captcha(StatusCode::FORBIDDEN), None));
    }
    if looks_like_cloudflare_body(new_head) {
        return Err((FetchError::Cloudflare(StatusCode::FORBIDDEN), None));
    }
    if looks_like_login_page(new_head) {
        return Err((FetchError::Unauthorized, None));
    }
    Ok(())
}

async fn receive_append(
    mut response: StreamResponse,
    part_path: &Path,
    base_len: u64,
    expected_total: Option<u64>,
    progress: Option<&ProgressCtx>,
    meta: &ResponseMeta,
) -> Result<(Vec<u8>, u64), (FetchError, Option<Duration>)> {
    let mut head = read_head_prefix(part_path).await;
    let mut new_head = Vec::new();
    let mut new_checked = false;
    let mut raw_file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part_path)
        .await
        .map_err(|e| (FetchError::Temp(e), None))?;
    // Не используем .append(true): на Windows он открывает файл только с
    // FILE_APPEND_DATA, из-за чего set_len(base_len) при откате падает с AccessDenied.
    raw_file
        .seek(io::SeekFrom::Start(base_len))
        .await
        .map_err(|e| (FetchError::Temp(e), None))?;
    let mut file = tokio::io::BufWriter::new(raw_file);
    let mut count: u64 = base_len;
    while let Some(chunk) = response.stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                let _ = file.flush().await;
                if let Err(err) = classify_appended_error_chunk(&new_head) {
                    let _ = file.into_inner().set_len(base_len).await;
                    return Err(err);
                }
                return Err((FetchError::from_transport(error), None));
            }
        };
        count = match count.checked_add(chunk.len() as u64) {
            Some(n) if n <= MAX_DOWNLOAD_BYTES => n,
            _ => {
                let _ = file.flush().await;
                let _ = file.into_inner().set_len(base_len).await;
                return Err((FetchError::TooLarge, None));
            }
        };
        if let Some(ctx) = progress {
            ctx.maybe_emit(count, expected_total);
        }
        if head.len() < MAX_PAGE_PREFIX {
            let take = chunk.len().min(MAX_PAGE_PREFIX - head.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if new_head.len() < MAX_PAGE_PREFIX {
            let take = chunk.len().min(MAX_PAGE_PREFIX - new_head.len());
            new_head.extend_from_slice(&chunk[..take]);
        }
        if !new_checked && new_head.len() >= 4096 {
            new_checked = true;
            if let Err(err) = classify_appended_error_chunk(&new_head) {
                let _ = file.flush().await;
                let _ = file.into_inner().set_len(base_len).await;
                return Err(err);
            }
        }
        if let Err(error) = file.write_all(&chunk).await {
            return Err((FetchError::Temp(error), None));
        }
    }
    file.flush()
        .await
        .map_err(|e| (FetchError::Temp(e), None))?;
    if let Err(err) = classify_appended_error_chunk(&new_head) {
        let _ = file.into_inner().set_len(base_len).await;
        return Err(err);
    }
    if let Some(expected) = expected_total {
        if count != expected {
            if count > expected {
                let _ = file.into_inner().set_len(base_len).await;
            }
            return Err((
                FetchError::Transport(TransportError::network(
                    NetErrorKind::Truncated,
                    format!(
                        "поток оборвался или не совпал размер: получено {count} из {expected} байт"
                    ),
                )),
                None,
            ));
        }
    }
    if let Err(err) = classify_non_book_head(&head) {
        let _ = file.into_inner().set_len(base_len).await;
        return Err(err);
    }
    record_validators_merge(part_path, meta).await;
    Ok((head, count))
}

async fn commit_fresh(
    sink: StagingSink,
    part_path: &Path,
    meta: &ResponseMeta,
) -> Result<(), FetchError> {
    sink.commit(part_path).await?;
    record_validators_replace(part_path, meta).await;
    Ok(())
}

async fn receive_fresh(
    mut response: StreamResponse,
    part_path: &Path,
    expected_total: Option<u64>,
    progress: Option<&ProgressCtx>,
    meta: &ResponseMeta,
) -> Result<(Vec<u8>, u64), (FetchError, Option<Duration>)> {
    let mut head = Vec::new();
    let mut sink = StagingSink::new(part_path);
    let mut count: u64 = 0;
    let mut cloudflare_checked = false;
    while let Some(chunk) = response.stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                if has_book_signature(&head) && part_len(part_path).await <= count {
                    let _ = commit_fresh(sink, part_path, meta).await;
                } else {
                    sink.discard().await;
                }
                return Err((FetchError::from_transport(error), None));
            }
        };
        count = match count.checked_add(chunk.len() as u64) {
            Some(n) if n <= MAX_DOWNLOAD_BYTES => n,
            _ => {
                sink.discard().await;
                return Err((FetchError::TooLarge, None));
            }
        };
        if let Some(ctx) = progress {
            ctx.maybe_emit(count, expected_total);
        }
        if head.len() < MAX_PAGE_PREFIX {
            let take = chunk.len().min(MAX_PAGE_PREFIX - head.len());
            head.extend_from_slice(&chunk[..take]);
        }
        if !cloudflare_checked && head.len() >= 4096 {
            cloudflare_checked = true;
            if !has_book_signature(&head) {
                if looks_like_captcha_body(&head) {
                    sink.discard().await;
                    return Err((FetchError::Captcha(StatusCode::FORBIDDEN), None));
                }
                if looks_like_cloudflare_body(&head) {
                    sink.discard().await;
                    return Err((FetchError::Cloudflare(StatusCode::FORBIDDEN), None));
                }
            }
        }
        if let Err(error) = sink.write_chunk(&chunk).await {
            sink.discard().await;
            return Err((error, None));
        }
    }
    if let Some(expected) = expected_total {
        if count != expected {
            if count < expected && has_book_signature(&head) && part_len(part_path).await <= count {
                let _ = commit_fresh(sink, part_path, meta).await;
                return Err((
                    FetchError::Transport(TransportError::network(
                        NetErrorKind::Truncated,
                        format!("поток оборвался: получено {count} из {expected} байт"),
                    )),
                    None,
                ));
            }
            sink.discard().await;
            if let Err(err) = classify_non_book_head(&head) {
                if !matches!(err.0, FetchError::InvalidBook) {
                    return Err(err);
                }
            }
            return Err((
                FetchError::Transport(TransportError::network(
                    NetErrorKind::Truncated,
                    format!(
                        "поток оборвался или не совпал размер: получено {count} из {expected} байт"
                    ),
                )),
                None,
            ));
        }
    }
    if let Err(err) = classify_non_book_head(&head) {
        sink.discard().await;
        return Err(err);
    }
    commit_fresh(sink, part_path, meta)
        .await
        .map_err(|e| (e, None))?;
    Ok((head, count))
}

fn classify_non_book_head(head: &[u8]) -> Result<(), (FetchError, Option<Duration>)> {
    if has_book_signature(head) {
        return Ok(());
    }
    if looks_like_captcha_body(head) {
        return Err((FetchError::Captcha(StatusCode::FORBIDDEN), None));
    }
    if looks_like_cloudflare_body(head) {
        return Err((FetchError::Cloudflare(StatusCode::FORBIDDEN), None));
    }
    if looks_like_login_page(head) {
        return Err((FetchError::Unauthorized, None));
    }
    Err((FetchError::InvalidBook, None))
}

fn retry_after(meta: &ResponseMeta) -> Option<Duration> {
    meta.header("retry-after").and_then(parse_retry_after_value)
}

static ENTROPY_SEQ: AtomicU64 = AtomicU64::new(0);

fn delay_entropy(id: u64, attempt: u32) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = ENTROPY_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos
        ^ id.wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ seq.wrapping_mul(0x94D0_49BB_1331_11EB)
}

/// Экспоненциальный backoff против серверного `Retry-After`: максимум из двух,
/// но с потолком 60 с (внутри [`jittered_delay`]) и джиттером ±25%.
fn backoff_delay(attempt: u32, retry_after: Option<Duration>, entropy: u64) -> Duration {
    let exponential = Duration::from_secs(1u64 << attempt.saturating_sub(1).min(3));
    let base = exponential.max(retry_after.unwrap_or_default());
    jittered_delay(base, entropy)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::transport::{MockTransport, TransportError};

    fn stream_response(
        status: u16,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        url: &str,
    ) -> StreamResponse {
        use std::collections::HashMap;
        let mut map = HashMap::new();
        for (key, value) in headers {
            map.insert(key.to_ascii_lowercase(), (*value).to_string());
        }
        let content_length = Some(body.len() as u64);
        let chunks: Vec<Result<Vec<u8>, TransportError>> = if body.is_empty() {
            Vec::new()
        } else {
            vec![Ok(body)]
        };
        StreamResponse {
            meta: ResponseMeta {
                status,
                headers: map,
                final_url: url.to_string(),
                content_length,
            },
            stream: Box::pin(futures_util::stream::iter(chunks)),
        }
    }

    struct FnTransport<F>(F);

    #[async_trait::async_trait]
    impl<F> Transport for FnTransport<F>
    where
        F: Fn(&str, &[(String, String)]) -> Result<StreamResponse, TransportError> + Send + Sync,
    {
        async fn get_text(
            &self,
            _url: &str,
            _max_bytes: usize,
        ) -> Result<crate::transport::TextResponse, TransportError> {
            unreachable!()
        }

        async fn post_form_text(
            &self,
            _url: &str,
            _form: &[(String, String)],
            _max_bytes: usize,
        ) -> Result<crate::transport::TextResponse, TransportError> {
            unreachable!()
        }

        async fn get_stream(
            &self,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<StreamResponse, TransportError> {
            (self.0)(url, headers)
        }
    }

    fn fb2_with_text(text: &str) -> Vec<u8> {
        format!(
            "<FictionBook><description><title-info><book-title>T</book-title></title-info></description><body><p>{text}</p></body></FictionBook>"
        )
        .into_bytes()
    }

    #[test]
    fn retryable_http_failures() {
        assert!(FetchError::Status(StatusCode::TOO_MANY_REQUESTS).retryable());
        assert!(FetchError::Status(StatusCode::SERVICE_UNAVAILABLE).retryable());
        assert!(FetchError::Cloudflare(StatusCode::FORBIDDEN).retryable());
        // Обычный 403: один ограниченный повтор в download_book, не общий retryable.
        assert!(!FetchError::Status(StatusCode::FORBIDDEN).retryable());
        assert!(!FetchError::NotFound.retryable());
    }

    #[test]
    fn backoff_caps_retry_after_and_kinds_are_stable() {
        for entropy in 0..200u64 {
            let delay = backoff_delay(1, Some(Duration::from_secs(3600)), entropy);
            assert!(delay <= Duration::from_secs(60));
            assert!(delay >= Duration::from_secs(45));
        }
        assert!(backoff_delay(1, None, 0) >= Duration::from_millis(750));
        assert_eq!(
            FetchError::Cloudflare(StatusCode::FORBIDDEN).kind(),
            ErrorKind::Cloudflare
        );
        assert_eq!(FetchError::NotFound.kind(), ErrorKind::Status);
        assert_eq!(FetchError::Network("x".into()).kind(), ErrorKind::Network);
        assert_eq!(FetchError::Unauthorized.kind(), ErrorKind::Login);
        assert_eq!(FetchError::TooLarge.kind(), ErrorKind::Validation);
    }
    #[test]
    fn content_range_start_parsing() {
        assert_eq!(parse_content_range_start("bytes 40-99/100"), Some(40));
        assert_eq!(parse_content_range_start("bytes 0-0/1"), Some(0));
        assert_eq!(parse_content_range_start("bytes */100"), None);
        assert_eq!(parse_content_range_start("garbage"), None);
        assert_eq!(
            part_path_for(Path::new("/lib"), 42),
            Path::new("/lib/book-42.part")
        );
    }
    #[test]
    fn progress_format_and_throttle() {
        assert_eq!(format_progress(2, 5, 42, 50, Some(100)), "[2/5] 42 50%");
        assert_eq!(format_progress(1, 1, 7, 150, Some(100)), "[1/1] 7 100%");
        assert_eq!(format_progress(3, 9, 7, 123, None), "[3/9] 7 123 байт");
        let now = Instant::now();
        assert!(progress_due(None, now, false));
        assert!(!progress_due(Some(now), now, false));
        assert!(progress_due(Some(now), now + Duration::from_secs(1), false));
        assert!(progress_due(Some(now), now, true));
    }

    #[test]
    fn content_range_and_backoff_edge_cases() {
        assert_eq!(parse_content_range_start("Bytes 40-99/100"), Some(40));
        assert_eq!(parse_content_range_start("BYTES  12-99/100"), Some(12));
        assert!(backoff_delay(0, None, 0) >= Duration::from_millis(750));
    }

    #[test]
    fn ssrf_redirect_blocks_private_and_allows_same_host_or_public() {
        let base = Url::parse("https://flibusta.is/b/42/download").unwrap();
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://127.0.0.1/secret").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://10.0.0.1/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://172.16.0.1/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://192.168.1.1/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://169.254.169.254/latest/meta-data").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://[::1]/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://[fc00::1]/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("https://[fe80::1]/").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://localhost/admin").unwrap(),
            Some(&base)
        ));
        assert!(is_allowed_redirect_target(
            &Url::parse("https://cdn.example.org/book.fb2").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://cdn.example.org/book.fb2").unwrap(),
            Some(&base)
        ));

        let local_mirror = Url::parse("http://127.0.0.1:45678/b/42/download").unwrap();
        assert!(is_allowed_redirect_target(
            &Url::parse("http://127.0.0.1:45678/static/42.fb2").unwrap(),
            Some(&local_mirror)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://127.0.0.1:9999/other").unwrap(),
            Some(&local_mirror)
        ));
    }

    #[tokio::test]
    async fn receive_to_part_preserves_valid_part_on_html_200_and_checks_overflow() {
        use futures_util::stream;
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let valid_prefix = b"<FictionBook>valid partial content";
        tokio::fs::write(&part, valid_prefix).await.unwrap();

        // 200 OK с >8 КБ login HTML не должен затереть существующий .part и не должен оставить HTML.
        let mut big_login = b"<html><body>".to_vec();
        big_login.extend(std::iter::repeat_n(b'a', 10_000));
        big_login.extend_from_slice(b"<form><input name=\"pass\"></form></body></html>");
        let resp = StreamResponse {
            meta: ResponseMeta {
                status: 200,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/42/download".into(),
                content_length: Some(big_login.len() as u64),
            },
            stream: Box::pin(stream::iter(
                big_login
                    .chunks(2048)
                    .map(|c| Ok(c.to_vec()))
                    .collect::<Vec<_>>(),
            )),
        };
        let err = receive_to_part(resp, &part, false, 0, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err.0, FetchError::Unauthorized));
        assert_eq!(tokio::fs::read(&part).await.unwrap(), valid_prefix);

        // Проверка overflow при append + Content-Length = u64::MAX.
        let overflow_resp = StreamResponse {
            meta: ResponseMeta {
                status: 206,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/42/download".into(),
                content_length: Some(u64::MAX),
            },
            stream: Box::pin(stream::empty()),
        };
        let err = receive_to_part(
            overflow_resp,
            &part,
            true,
            valid_prefix.len() as u64,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err.0, FetchError::TooLarge));
    }

    #[tokio::test]
    async fn receive_to_part_errors_on_truncated_content_length() {
        use futures_util::stream;
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let body = b"<FictionBook>short";
        let resp = StreamResponse {
            meta: ResponseMeta {
                status: 200,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/42/download".into(),
                content_length: Some(1024),
            },
            stream: Box::pin(stream::iter(vec![Ok(body.to_vec())])),
        };
        let err = receive_to_part(resp, &part, false, 0, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err.0, FetchError::Transport(_)));
        // Валидная сигнатура книги сохранена в .part для дальнейшего Range-resume.
        assert_eq!(tokio::fs::read(&part).await.unwrap(), body);
    }

    #[tokio::test]
    async fn fetch_static_falls_back_to_proxy_on_cloudflare() {
        use crate::transport::TextResponse;
        use async_trait::async_trait;
        use futures_util::stream;
        use std::collections::HashMap;

        struct CfDirect;
        #[async_trait]
        impl Transport for CfDirect {
            async fn get_text(
                &self,
                _u: &str,
                _m: usize,
            ) -> Result<TextResponse, crate::transport::TransportError> {
                unreachable!()
            }
            async fn post_form_text(
                &self,
                _u: &str,
                _f: &[(String, String)],
                _m: usize,
            ) -> Result<TextResponse, crate::transport::TransportError> {
                unreachable!()
            }
            async fn get_stream(
                &self,
                url: &str,
                _h: &[(String, String)],
            ) -> Result<StreamResponse, crate::transport::TransportError> {
                let mut headers = HashMap::new();
                headers.insert("cf-ray".into(), "ray-1".into());
                Ok(StreamResponse {
                    meta: ResponseMeta {
                        status: 403,
                        headers,
                        final_url: url.into(),
                        content_length: None,
                    },
                    stream: Box::pin(stream::empty()),
                })
            }
        }

        let book = b"<FictionBook>via-proxy</FictionBook>".to_vec();
        let proxy = Arc::new(
            crate::transport::MockTransport::new()
                .with_file("https://93.184.216.34/b/1", book.clone()),
        );
        let fetcher = Fetcher::with_transport(Arc::new(CfDirect), Some(proxy), Timeouts::default());
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-1.part");
        fetcher
            .fetch_static("https://93.184.216.34/b/1", &part, None, None, false)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&part).await.unwrap(), book);
    }

    #[test]
    fn ssrf_redirect_blocks_dns_names_resolving_to_private_ip() {
        let base = Url::parse("https://flibusta.is/b/42/download").unwrap();
        let target = Url::parse("https://nas.internal:8080/secret").unwrap();

        assert!(!is_allowed_redirect_target_with(
            &target,
            Some(&base),
            |host, port| {
                assert_eq!(host, "nas.internal");
                assert_eq!(port, 8080);
                vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))]
            }
        ));
        assert!(!is_allowed_redirect_target_with(
            &target,
            Some(&base),
            |_, _| vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
        ));
        assert!(!is_allowed_redirect_target_with(
            &target,
            Some(&base),
            |_, _| vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]
        ));
        assert!(is_allowed_redirect_target_with(
            &target,
            Some(&base),
            |_, _| vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        ));
        // Нерезолвящееся имя не блокируем в sync-хелпере (async-путь fail-closed):
        assert!(is_allowed_redirect_target_with(
            &target,
            Some(&base),
            |_, _| Vec::new()
        ));

        // Начальный URL с литеральным loopback без base больше не проходит
        // тавтологическую проверку same-host.
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://127.0.0.1/secret").unwrap(),
            None
        ));
        let localhost4 = Url::parse("https://localhost4:8080/secret").unwrap();
        assert!(!is_allowed_redirect_target_with(
            &localhost4,
            Some(&base),
            |_, _| vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]
        ));
        // На типичном Linux localhost4 есть в /etc/hosts — проверяем живой DNS.
        if !resolve_host_ips("localhost4", 80).is_empty() {
            assert!(!is_allowed_redirect_target(&localhost4, Some(&base)));
        }
    }

    #[tokio::test]
    async fn ssrf_redirect_async_fails_closed_on_dns_error() {
        let base = Url::parse("https://flibusta.is/b/42/download").unwrap();
        let target = Url::parse("https://nonexistent.invalid/book.fb2").unwrap();
        assert!(!is_allowed_redirect_target_async(&target, Some(&base), true).await);
    }

    #[tokio::test]
    async fn receive_from_rejects_private_initial_url() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-1.part");
        let transport = MockTransport::new().with_file(
            "http://127.0.0.1:9/secret",
            b"<FictionBook><body><p>x</p></body></FictionBook>".to_vec(),
        );
        let err = receive_from(
            &transport,
            "http://127.0.0.1:9/secret",
            &part,
            true,
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err.0, FetchError::BlockedRedirect(_)));
        assert!(!part.exists());
    }

    #[test]
    fn utf16_without_bom_has_book_signature() {
        let xml = "<FictionBook><body><p>ok</p></body></FictionBook>";
        let le: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = xml.encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert!(has_book_signature(&le));
        assert!(has_book_signature(&be));
        assert!(!has_book_signature(b"not a book"));
    }

    #[tokio::test]
    async fn staging_sink_drop_cleans_staging_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-1.part");
        let mut sink = StagingSink::new(&part);
        sink.write_chunk(&vec![b'a'; MAX_PAGE_PREFIX + 1])
            .await
            .unwrap();
        let staging = staging_path_for(&part);
        assert!(staging.exists());
        drop(sink);
        assert!(!staging.exists());
    }

    #[tokio::test]
    async fn range_416_reuses_valid_complete_part_without_redownload() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let book = fb2_with_text("ok");
        tokio::fs::write(&part, &book).await.unwrap();
        let expected_range = format!("bytes={}-", book.len());
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let expected_range_for = expected_range.clone();
        let transport = FnTransport(move |url: &str, headers: &[(String, String)]| {
            calls_for.fetch_add(1, Ordering::SeqCst);
            assert!(headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("range") && value == &expected_range_for
            }));
            Ok(stream_response(416, &[], Vec::new(), url))
        });
        let head = receive_with_range_retry(
            &transport,
            "https://mirror.example/b/42/download",
            &part,
            true,
            None,
            false,
            0,
            false,
        )
        .await
        .unwrap();
        assert!(!head.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(tokio::fs::read(&part).await.unwrap(), book);
    }

    #[tokio::test]
    async fn range_416_preserves_part_when_fresh_retry_fails() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let old = b"<FictionBook>partial prefix".to_vec();
        tokio::fs::write(&part, &old).await.unwrap();
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let transport = FnTransport(move |url: &str, headers: &[(String, String)]| {
            calls_for.fetch_add(1, Ordering::SeqCst);
            let has_range = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("range"));
            if has_range {
                Ok(stream_response(416, &[], Vec::new(), url))
            } else {
                Ok(stream_response(503, &[], b"busy".to_vec(), url))
            }
        });
        let err = receive_with_range_retry(
            &transport,
            "https://mirror.example/b/42/download",
            &part,
            true,
            None,
            false,
            0,
            false,
        )
        .await
        .expect_err("503 должен быть ошибкой");
        assert!(matches!(err, RedirectOrError::Error(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            tokio::fs::read(&part).await.unwrap(),
            old,
            "старый .part не должен усекаться до успеха свежей загрузки"
        );
    }

    #[tokio::test]
    async fn invalid_content_range_restarts_fresh_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let old = b"stale-part".to_vec();
        tokio::fs::write(&part, &old).await.unwrap();
        let full = fb2_with_text("fresh");
        let full_for = full.clone();
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let transport = FnTransport(move |url: &str, headers: &[(String, String)]| {
            let call = calls_for.fetch_add(1, Ordering::SeqCst);
            let has_range = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("range"));
            if call == 0 && has_range {
                Ok(stream_response(
                    206,
                    &[("Content-Range", "bytes 0-3/100")],
                    b"WRONG".to_vec(),
                    url,
                ))
            } else {
                assert!(!has_range, "повтор после битого Content-Range без Range");
                Ok(stream_response(200, &[], full_for.clone(), url))
            }
        });
        receive_with_range_retry(
            &transport,
            "https://mirror.example/b/42/download",
            &part,
            true,
            None,
            false,
            0,
            false,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(tokio::fs::read(&part).await.unwrap(), full);
    }

    #[tokio::test]
    async fn resume_restarts_when_validator_changed() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        let book_a = fb2_with_text("AAAAAAAA");
        let book_b = fb2_with_text("BBBBBBBB");
        assert_eq!(book_a.len(), book_b.len());
        let half = book_b.len() / 2;
        tokio::fs::write(&part, &book_a[..half]).await.unwrap();
        write_validators(
            &part,
            &PartValidators {
                etag: Some("\"vA\"".into()),
                last_modified: None,
            },
        )
        .await;

        let book_b_for = book_b.clone();
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let transport = FnTransport(move |url: &str, headers: &[(String, String)]| {
            let call = calls_for.fetch_add(1, Ordering::SeqCst);
            let has_range = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("range"));
            if call == 0 {
                assert!(has_range);
                assert!(headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("if-range") && value == "\"vA\""
                }));
                // Сервер игнорирует If-Range и отдаёт 206 от новой версии.
                let total = book_b_for.len();
                let content_range = format!("bytes {half}-{}/{total}", total - 1);
                Ok(stream_response(
                    206,
                    &[
                        ("Content-Range", content_range.as_str()),
                        ("ETag", "\"vB\""),
                    ],
                    book_b_for[half..].to_vec(),
                    url,
                ))
            } else {
                assert!(!has_range);
                Ok(stream_response(
                    200,
                    &[("ETag", "\"vB\"")],
                    book_b_for.clone(),
                    url,
                ))
            }
        });
        receive_with_range_retry(
            &transport,
            "https://mirror.example/b/42/download",
            &part,
            true,
            None,
            false,
            0,
            false,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(tokio::fs::read(&part).await.unwrap(), book_b);
        assert_eq!(
            load_validators(&part).await.unwrap().etag.as_deref(),
            Some("\"vB\"")
        );
    }

    #[test]
    fn ssrf_blocks_extended_reserved_ipv4_and_ipv6_ranges() {
        let base = Url::parse("https://flibusta.is/b/42/download").unwrap();
        for blocked in [
            "http://0.1.2.3/",
            "http://192.0.2.1/",
            "http://198.18.0.1/",
            "http://240.0.0.1/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[64:ff9b:1::1]/",
            "http://[fec0::1]/",
            "http://[0100::1]/",
            "http://[2001:2::1]/",
            "http://[2001::1]/",
            "http://[2002:7f00:1::]/",
        ] {
            assert!(
                !is_allowed_redirect_target(&Url::parse(blocked).unwrap(), Some(&base)),
                "expected {blocked} to be blocked"
            );
        }
        // HTTPS -> HTTP даунгрейд запрещён (и для того же хоста, и для другого).
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://flibusta.is:443/b/42/download").unwrap(),
            Some(&base)
        ));
        assert!(!is_allowed_redirect_target(
            &Url::parse("http://cdn.example.org/42.fb2").unwrap(),
            Some(&base)
        ));
    }

    #[tokio::test]
    async fn blocked_redirect_does_not_fallback_to_proxy_or_retry() {
        let proxy_calls = Arc::new(AtomicU32::new(0));
        let proxy_calls_for = Arc::clone(&proxy_calls);
        let direct_calls = Arc::new(AtomicU32::new(0));
        let direct_calls_for = Arc::clone(&direct_calls);
        let direct = Arc::new(FnTransport(move |_url: &str, _h: &[(String, String)]| {
            direct_calls_for.fetch_add(1, Ordering::SeqCst);
            Err(TransportError::BlockedRedirect("private ip".into()))
        }));
        let proxy = Arc::new(FnTransport(move |_url: &str, _h: &[(String, String)]| {
            proxy_calls_for.fetch_add(1, Ordering::SeqCst);
            Ok(stream_response(
                200,
                &[],
                fb2_with_text("bad"),
                "https://93.184.216.34/1",
            ))
        }));
        let fetcher = Fetcher::with_transport(direct, Some(proxy), Timeouts::default());
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-1.part");
        let err = fetcher
            .fetch_static("https://93.184.216.34/1", &part, None, None, false)
            .await
            .unwrap_err();
        assert!(matches!(err.0, FetchError::BlockedRedirect(_)));
        assert_eq!(direct_calls.load(Ordering::SeqCst), 1);
        assert_eq!(proxy_calls.load(Ordering::SeqCst), 0);
        assert!(!err.0.retryable());
    }

    #[tokio::test]
    async fn receive_fresh_stream_error_preserves_larger_existing_part() {
        use futures_util::stream;
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-99.part");
        let mut larger = b"<FictionBook>".to_vec();
        larger.extend(std::iter::repeat_n(b'x', 4096));
        tokio::fs::write(&part, &larger).await.unwrap();

        let resp = StreamResponse {
            meta: ResponseMeta {
                status: 200,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/99/download".into(),
                content_length: None,
            },
            stream: Box::pin(stream::iter(vec![
                Ok(b"<FictionBook>tiny".to_vec()),
                Err(TransportError::network(NetErrorKind::Reset, "reset")),
            ])),
        };
        let err = receive_fresh(
            resp,
            &part,
            None,
            None,
            &ResponseMeta {
                status: 200,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/99/download".into(),
                content_length: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err.0, FetchError::Transport(_)));
        assert_eq!(tokio::fs::read(&part).await.unwrap(), larger);
    }

    #[tokio::test]
    async fn receive_append_rejects_captcha_html_after_64k_and_validates_content_range() {
        use futures_util::stream;
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-77.part");
        let mut existing = b"<FictionBook>".to_vec();
        existing.resize(MAX_PAGE_PREFIX + 128, b'a');
        tokio::fs::write(&part, &existing).await.unwrap();
        let base_len = existing.len() as u64;

        let captcha_chunk = b"<html><div class=\"cf-turnstile\"></div></html>".to_vec();
        let resp = StreamResponse {
            meta: ResponseMeta {
                status: 206,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/77/download".into(),
                content_length: Some(captcha_chunk.len() as u64),
            },
            stream: Box::pin(stream::iter(vec![Ok(captcha_chunk)])),
        };
        let err = receive_append(
            resp,
            &part,
            base_len,
            Some(base_len + 45),
            None,
            &ResponseMeta {
                status: 206,
                headers: HashMap::new(),
                final_url: "https://flibusta.is/b/77/download".into(),
                content_length: Some(45),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err.0, FetchError::Captcha(_)));
        assert_eq!(tokio::fs::read(&part).await.unwrap().len() as u64, base_len);

        // Неполный Content-Range (100-200/1000) отклоняется при запросе bytes=100-.
        let mut headers = HashMap::new();
        headers.insert("content-range".into(), "bytes 100-200/1000".into());
        let incomplete_meta = ResponseMeta {
            status: 206,
            headers,
            final_url: "https://flibusta.is/b/77/download".into(),
            content_length: Some(101),
        };
        assert!(range_plan(&incomplete_meta, 100).is_err());

        // Открытый Content-Range (100-109/*) без Content-Length требует ровно 10 байт.
        let mut open_headers = HashMap::new();
        open_headers.insert("content-range".into(), "bytes 100-109/*".into());
        let open_meta = ResponseMeta {
            status: 206,
            headers: open_headers,
            final_url: "https://flibusta.is/b/77/download".into(),
            content_length: None,
        };
        let (plan, range_len) = range_plan(&open_meta, 100).unwrap();
        assert!(plan == RangePlan::Append);
        assert_eq!(range_len, Some(10));

        // Лишние байты (count > expected) откатываются до base_len.
        let too_many = vec![b'z'; 20];
        let over_meta = ResponseMeta {
            status: 206,
            headers: HashMap::new(),
            final_url: "https://flibusta.is/b/77/download".into(),
            content_length: Some(10),
        };
        let over_resp = StreamResponse {
            meta: over_meta.clone(),
            stream: Box::pin(stream::iter(vec![Ok(too_many)])),
        };
        let err = receive_append(
            over_resp,
            &part,
            base_len,
            Some(base_len + 10),
            None,
            &over_meta,
        )
        .await
        .unwrap_err();
        assert!(matches!(err.0, FetchError::Transport(_)));
        assert_eq!(tokio::fs::read(&part).await.unwrap().len() as u64, base_len);
    }

    #[tokio::test]
    async fn download_book_does_not_retry_captcha_or_blocked_redirect() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-88.part");
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let transport = Arc::new(FnTransport(move |url: &str, _h: &[(String, String)]| {
            calls_for.fetch_add(1, Ordering::SeqCst);
            Ok(stream_response(
                200,
                &[],
                b"<html><div class=\"g-recaptcha\"></div></html>".to_vec(),
                url,
            ))
        }));
        let fetcher = Fetcher::with_transport(transport.clone(), None, Timeouts::default());
        let session =
            Session::with_transport("https://flibusta.is", Timeouts::default(), transport).unwrap();
        let attempts = AtomicU32::new(0);
        let ctx = DownloadCtx {
            part_path: &part,
            force: false,
            progress: None,
        };
        let (err, used) = fetcher
            .download_book(&session, 88, &("u".into(), "p".into()), &attempts, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::Captcha(_)));
        assert_eq!(err.error_code(), ErrorCode::CaptchaRequired);
        assert_eq!(used, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn redirect_after_416_preserves_ignore_existing_flag() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("book-42.part");
        tokio::fs::write(&part, b"stale-non-book-bytes")
            .await
            .unwrap();
        let full = fb2_with_text("fresh-cdn");
        let full_for = full.clone();
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for = Arc::clone(&calls);
        let transport = Arc::new(FnTransport(
            move |url: &str, headers: &[(String, String)]| {
                let call = calls_for.fetch_add(1, Ordering::SeqCst);
                let has_range = headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case("range"));
                match call {
                    0 => {
                        assert!(has_range);
                        Ok(stream_response(416, &[], Vec::new(), url))
                    }
                    1 => {
                        assert!(!has_range);
                        Ok(stream_response(
                            302,
                            &[("Location", "https://93.184.216.34/42.fb2")],
                            Vec::new(),
                            url,
                        ))
                    }
                    2 => {
                        assert!(!has_range, "CDN redirect after 416 must not send Range");
                        assert_eq!(url, "https://93.184.216.34/42.fb2");
                        Ok(stream_response(200, &[], full_for.clone(), url))
                    }
                    other => panic!("unexpected call {other}"),
                }
            },
        ));
        let fetcher = Fetcher::with_transport(transport.clone(), None, Timeouts::default());
        let session =
            Session::with_transport("https://flibusta.is", Timeouts::default(), transport).unwrap();
        let path = fetcher
            .attempt_download(&session, 42, &part, true, None)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(path).await.unwrap(), full);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn progress_ctx_emits_to_event_sink_and_keeps_final_state() {
        let (sink, mut rx) = crate::events::ChannelEventSink::channel(2);
        let ctx = ProgressCtx::new(1, 3, 42).with_events(Arc::new(sink));
        ctx.maybe_emit(100, Some(1000));
        // Второй вызов внутри 1-секундного окна дропается троттлингом.
        ctx.maybe_emit(500, Some(1000));
        // finish() всегда доставляется независимо от троттлинга.
        ctx.finish(1000, Some(1000));

        let first = rx.try_recv().expect("first progress event");
        assert!(matches!(
            first,
            RunEvent::DownloadProgress {
                index: 1,
                total: 3,
                id: 42,
                received: 100,
                total_bytes: Some(1000),
            }
        ));
        let final_ev = rx.try_recv().expect("final progress event");
        assert!(matches!(
            final_ev,
            RunEvent::DownloadProgress {
                index: 1,
                total: 3,
                id: 42,
                received: 1000,
                total_bytes: Some(1000),
            }
        ));
        assert!(rx.try_recv().is_none());
    }
}
