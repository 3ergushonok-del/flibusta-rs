//! Shared HTTP client and coordinated refresh for an authenticated batch.

use std::{
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    report::ErrorKind,
    transport::{HttpTransport, ResponseMeta, StreamResponse, Transport, TransportError},
};
use reqwest::{
    cookie::{CookieStore, Jar},
    redirect, Client, StatusCode, Url,
};
use scraper::{Html, Selector};
use tokio::sync::Mutex as AsyncMutex;

pub const BASE: &str = crate::config::DEFAULT_BASE_URL;
pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126 Safari/537.36";
const MAX_HTML_BYTES: usize = 8 * 1024 * 1024;
/// Сколько живёт кеш ошибки refresh: не вечно (Cloudflare-403 может отпустить),
/// но и без шторма логинов внутри окна.
const REFRESH_ERROR_TTL: Duration = Duration::from_secs(60);
/// Верхняя граница ожидания по Retry-After: серверный 3600 не должен
/// съедать весь бюджет книги/поиска.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, thiserror::Error)]
pub enum SessionError {
    #[error("не удалось создать HTTP-клиент: {0}")]
    Client(String),
    #[error("сетевая ошибка: {0}")]
    Request(String),
    #[error("форма логина не разобрана (нет form_build_id)")]
    LoginFormNotParsed,
    #[error("сервер вернул {0}")]
    Status(StatusCode),
    #[error("сервер вернул Cloudflare challenge ({0})")]
    Cloudflare(StatusCode),
    #[error("сервер не подтвердил вход")]
    LoginRejected,
    #[error("HTML-ответ превышает {MAX_HTML_BYTES} байт")]
    PageTooLarge,
}

impl SessionError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Request(_) | Self::Client(_) => ErrorKind::Network,
            Self::Cloudflare(_) => ErrorKind::Cloudflare,
            Self::Status(StatusCode::FORBIDDEN) => ErrorKind::Cloudflare,
            Self::Status(StatusCode::UNAUTHORIZED) => ErrorKind::Login,
            Self::Status(_) => ErrorKind::Status,
            Self::LoginFormNotParsed | Self::LoginRejected => ErrorKind::Login,
            Self::PageTooLarge => ErrorKind::Validation,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    pub read: Duration,
    pub per_book: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            read: Duration::from_secs(60),
            per_book: Duration::from_secs(300),
        }
    }
}

pub struct Session {
    base: Url,
    transport: Arc<dyn Transport>,
    jar: Arc<Jar>,
    generation: AtomicU32,
    refresh_lock: AsyncMutex<()>,
    refresh_error: std::sync::Mutex<Option<(SessionError, Instant)>>,
    pub timeouts: Timeouts,
}

fn parse_base_url(base: &str) -> Result<Url, SessionError> {
    let url =
        Url::parse(base).map_err(|_| SessionError::Client("некорректный базовый URL".into()))?;
    if url.cannot_be_a_base()
        || !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
    {
        return Err(SessionError::Client(
            "базовый URL должен иметь схему http/https и хост".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SessionError::Client(
            "базовый URL не должен содержать логин или пароль".into(),
        ));
    }
    if !url.path().trim_matches('/').is_empty() {
        return Err(SessionError::Client(
            "базовый URL не должен содержать путь: зеркало ожидается в корне".into(),
        ));
    }
    Ok(url)
}

impl Session {
    pub fn new(base: &str, timeouts: Timeouts) -> Result<Self, SessionError> {
        Self::new_with_proxy(base, timeouts, None)
    }

    pub fn new_with_proxy(
        base: &str,
        timeouts: Timeouts,
        proxy: Option<&str>,
    ) -> Result<Self, SessionError> {
        let base = parse_base_url(base)?;
        let origin = base.origin();
        let jar = Arc::new(Jar::default());
        let mut builder = Client::builder()
            .cookie_provider(Arc::clone(&jar))
            .user_agent(UA)
            .connect_timeout(timeouts.connect)
            .read_timeout(timeouts.read)
            .timeout(timeouts.per_book)
            // The mirror sometimes closes idle sockets between the login GET and POST.
            .pool_max_idle_per_host(0)
            .https_only(base.scheme() == "https")
            .redirect(redirect::Policy::custom(move |attempt| {
                // Downloads may be redirected to a separate file host. In that case
                // the fetcher follows Location with a client without credentials.
                if attempt.url().origin() != origin {
                    attempt.stop()
                } else if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else {
                    attempt.follow()
                }
            }));
        if let Some(proxy_url) = proxy {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| SessionError::Client(e.without_url().to_string()))?;
            builder = builder.proxy(proxy);
        } else {
            // Без явного прокси сессия не должна наследовать системные
            // HTTP(S)_PROXY/ALL_PROXY (например, для loopback-зеркала).
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| SessionError::Client(e.without_url().to_string()))?;
        let transport: Arc<dyn Transport> = Arc::new(HttpTransport::new(client));
        Ok(Self {
            base,
            transport,
            jar,
            generation: AtomicU32::new(0),
            refresh_lock: AsyncMutex::new(()),
            refresh_error: std::sync::Mutex::new(None),
            timeouts,
        })
    }

    /// Сессия поверх произвольного транспорта (тесты с моком): jar пуст,
    /// логин идёт формами через тот же транспорт.
    pub fn with_transport(
        base: &str,
        timeouts: Timeouts,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, SessionError> {
        let base = parse_base_url(base)?;
        Ok(Self {
            base,
            transport,
            jar: Arc::new(Jar::default()),
            generation: AtomicU32::new(0),
            refresh_lock: AsyncMutex::new(()),
            refresh_error: std::sync::Mutex::new(None),
            timeouts,
        })
    }

    /// Сбрасывает кэшированную ошибку refresh, чтобы повторный вызов
    /// перед фазой закачки мог снова попытаться войти.
    pub fn clear_refresh_error(&self) {
        *self.refresh_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Транспорт сессии (поиск/закачка ходят только через него).
    pub fn transport(&self) -> &Arc<dyn Transport> {
        &self.transport
    }

    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    /// Одна проверочная попытка входа без ретраев и кэширования ошибок.
    /// Используется `setup`/`doctor`, чтобы не ждать минутами.
    pub async fn check_login(&self, creds: &(String, String)) -> Result<(), SessionError> {
        self.login_once(creds).await
    }

    pub fn book_url(&self, id: u64) -> Url {
        self.base
            .join(&format!("/b/{id}/download"))
            .expect("relative book path")
    }

    pub async fn refresh(
        &self,
        observed: u32,
        creds: &(String, String),
    ) -> Result<(), SessionError> {
        let _guard = self.refresh_lock.lock().await;
        if self.generation() != observed {
            return Ok(());
        }
        {
            let mut last_error = self.refresh_error.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((error, cached_at)) = last_error.as_ref() {
                if cached_at.elapsed() < REFRESH_ERROR_TTL {
                    return Err(error.clone());
                }
                // Кеш протух: Cloudflare/транзиент могли отпустить — пробуем снова,
                // но не бесконечно: внутри refresh не более трёх попыток логина.
                *last_error = None;
            }
        }

        for attempt in 0..3 {
            match self.login_once(creds).await {
                Ok(()) => {
                    *self.refresh_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    self.generation.fetch_add(1, Ordering::Release);
                    return Ok(());
                }
                Err(error) if attempt < 2 && retryable_login_error(&error) => {
                    tokio::time::sleep(Duration::from_secs(2 + attempt * 3)).await;
                }
                Err(error) => {
                    *self.refresh_error.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((error.clone(), Instant::now()));
                    return Err(error);
                }
            }
        }
        unreachable!("login loop returns on its final attempt")
    }

    async fn login_once(&self, (user, pass): &(String, String)) -> Result<(), SessionError> {
        let url = self.base.join("/p/login").expect("relative login path");
        let page = self.get_text("/p/login").await?;
        if looks_like_cloudflare_body(page.as_bytes()) {
            return Err(SessionError::Cloudflare(StatusCode::FORBIDDEN));
        }
        let (form_build_id, form_id) = {
            let parsed = Html::parse_document(&page);
            if has_logout_link(&parsed) {
                return Ok(());
            }
            login_fields(&parsed)?
        };
        let before = self.session_cookie();
        let params = [
            ("name", user.as_str()),
            ("pass", pass.as_str()),
            ("form_build_id", &form_build_id),
            ("form_id", &form_id),
            ("op", "Войти"),
            ("persistent_login", "1"),
        ];
        let form: Vec<(String, String)> = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let login_url = format!("{url}?destination=p/login");
        let response = self
            .transport
            .post_form_text(&login_url, &form, MAX_HTML_BYTES)
            .await
            .map_err(transport_error)?;
        if !response.meta.is_success() {
            let status = response.meta.status_code();
            return Err(if is_cloudflare_meta(status, &response.meta) {
                SessionError::Cloudflare(status)
            } else {
                SessionError::Status(status)
            });
        }
        let page = response.text_lossy();
        if looks_like_cloudflare_body(page.as_bytes()) {
            return Err(SessionError::Cloudflare(StatusCode::FORBIDDEN));
        }
        let parsed = Html::parse_document(&page);
        let after = self.session_cookie();
        if has_logout_link(&parsed)
            || (after.is_some() && after != before && login_form(&parsed).is_none())
        {
            Ok(())
        } else {
            Err(SessionError::LoginRejected)
        }
    }

    fn session_cookie(&self) -> Option<String> {
        let cookies = self.jar.cookies(&self.base)?;
        let text = cookies.to_str().ok()?;
        let mut found: Vec<&str> = text
            .split(';')
            .map(str::trim)
            .filter(|cookie| cookie.starts_with("SESS") || cookie.starts_with("SSESS"))
            .collect();
        if found.is_empty() {
            None
        } else {
            found.sort_unstable();
            Some(found.join("; "))
        }
    }

    fn resolve_relative(&self, path: &str) -> Result<Url, SessionError> {
        let url = self
            .base
            .join(path)
            .map_err(|_| SessionError::Request("некорректный путь запроса".into()))?;
        if url.origin() != self.base.origin() {
            return Err(SessionError::Request(
                "запрещён переход на внешний origin".into(),
            ));
        }
        Ok(url)
    }

    pub async fn get_text(&self, path: &str) -> Result<String, SessionError> {
        let url = self.resolve_relative(path)?;
        let response = self
            .transport
            .get_text(url.as_str(), MAX_HTML_BYTES)
            .await
            .map_err(transport_error)?;
        if !response.meta.is_success() {
            let status = response.meta.status_code();
            return Err(if is_cloudflare_meta(status, &response.meta) {
                SessionError::Cloudflare(status)
            } else {
                SessionError::Status(status)
            });
        }
        Ok(response.text_lossy())
    }

    /// Поиск/страницы resolve-фазы: ограниченные ретраи и обновление сессии.
    ///
    /// - Сеть/429/5xx: до двух повторов с capped `Retry-After` и jitter.
    /// - 401 или login-страница без контента: `refresh` (координированно по
    ///   generation) и повтор; без кред ошибка логина, а не пустой результат.
    /// - Cloudflare (403/503 с CF-заголовками или challenge-тело при 200):
    ///   ретраи ограничены тем же бюджетом, затем отдельная ошибка.
    pub async fn get_text_search(
        &self,
        path: &str,
        creds: Option<&(String, String)>,
    ) -> Result<String, SessionError> {
        let url = self.resolve_relative(path)?;
        let mut transient_retries: u32 = 0;
        let mut refreshed_at: Option<u32> = None;
        loop {
            let generation = self.generation();
            let response = match self.transport.get_text(url.as_str(), MAX_HTML_BYTES).await {
                Ok(response) => response,
                Err(TransportError::TooLarge) => return Err(SessionError::PageTooLarge),
                Err(error) => {
                    if transient_retries < 2 {
                        transient_retries += 1;
                        tokio::time::sleep(search_delay(transient_retries - 1, None)).await;
                        continue;
                    }
                    return Err(transport_error(error));
                }
            };
            let meta = &response.meta;
            let status = meta.status_code();
            let retry_after = meta.header("retry-after").and_then(parse_retry_after_value);
            if status.is_success() {
                let body = response.text_lossy();
                let document = Html::parse_document(&body);
                if looks_like_search_cloudflare_page(&document, &body) {
                    if transient_retries < 2 {
                        transient_retries += 1;
                        tokio::time::sleep(search_delay(transient_retries - 1, retry_after)).await;
                        continue;
                    }
                    return Err(SessionError::Cloudflare(StatusCode::FORBIDDEN));
                }
                if looks_like_search_login_doc(&document) {
                    match creds {
                        Some(creds) if refreshed_at != Some(generation) => {
                            self.refresh(generation, creds).await?;
                            refreshed_at = Some(self.generation());
                            continue;
                        }
                        _ => return Err(SessionError::LoginRejected),
                    }
                }
                return Ok(body);
            }
            if status == StatusCode::UNAUTHORIZED {
                match creds {
                    Some(creds) if refreshed_at != Some(generation) => {
                        self.refresh(generation, creds).await?;
                        refreshed_at = Some(self.generation());
                        continue;
                    }
                    _ => return Err(SessionError::Status(status)),
                }
            }
            let cloudflare = is_cloudflare_meta(status, meta);
            if cloudflare
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
                || (status == StatusCode::FORBIDDEN && transient_retries == 0)
            {
                if transient_retries < 2 {
                    transient_retries += 1;
                    tokio::time::sleep(search_delay(transient_retries - 1, retry_after)).await;
                    continue;
                }
                return Err(if cloudflare {
                    SessionError::Cloudflare(status)
                } else {
                    SessionError::Status(status)
                });
            }
            return Err(SessionError::Status(status));
        }
    }

    /// Потоковый GET через транспорт сессии (метаданные + чанки тела).
    pub async fn get(&self, url: Url) -> Result<StreamResponse, SessionError> {
        self.transport
            .get_stream(url.as_str(), &[])
            .await
            .map_err(transport_error)
    }

    /// Потоковый GET с заголовками (например, `Range` для resume).
    pub async fn get_with_headers(
        &self,
        url: Url,
        headers: &[(String, String)],
    ) -> Result<StreamResponse, SessionError> {
        self.transport
            .get_stream(url.as_str(), headers)
            .await
            .map_err(transport_error)
    }
}

fn transport_error(error: TransportError) -> SessionError {
    match error {
        TransportError::Network(message) => SessionError::Request(message),
        TransportError::TooLarge => SessionError::PageTooLarge,
    }
}

fn retryable_login_error(error: &SessionError) -> bool {
    // 403/Cloudflare ретраится ограниченно (цикл refresh — максимум 3 попытки),
    // а не кэшируется как фатальный навсегда (TTL кеша в refresh).
    matches!(error, SessionError::Request(_))
        || matches!(error, SessionError::Cloudflare(_))
        || matches!(error, SessionError::Status(status) if status.is_server_error()
            || *status == StatusCode::FORBIDDEN
            || *status == StatusCode::TOO_MANY_REQUESTS)
}

/// Разбор `Retry-After` (секунды или HTTP-date) с потолком [`MAX_RETRY_AFTER`].
pub fn parse_retry_after_value(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER));
    }
    let deadline = httpdate::parse_http_date(value).ok()?;
    Some(
        deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .min(MAX_RETRY_AFTER),
    )
}

/// Джиттер ±25% вокруг базы, с повторным потолком: параллельные книги/поиски
/// не должны ретраиться синхронно.
pub fn jittered_delay(base: Duration, entropy: u64) -> Duration {
    let millis = base.min(MAX_RETRY_AFTER).as_millis() as u64;
    if millis == 0 {
        return Duration::ZERO;
    }
    let factor = 750 + (entropy % 501); // 750..=1250 тысячных
    let scaled = millis.saturating_mul(factor) / 1000;
    Duration::from_millis(scaled).min(MAX_RETRY_AFTER)
}

static ENTROPY_SEQ: AtomicU64 = AtomicU64::new(0);

fn delay_entropy(attempt: u32) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = ENTROPY_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos
        ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

fn search_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let base = retry_after
        .map(|d| d.min(MAX_RETRY_AFTER))
        .unwrap_or_else(|| Duration::from_secs(1u64 << attempt.min(3)));
    jittered_delay(base, delay_entropy(attempt))
}

static FORMS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("form").expect("static selector"));
static INPUTS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input[name]").expect("static selector"));
static LINKS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("static selector"));

fn login_form(document: &Html) -> Option<scraper::ElementRef<'_>> {
    document.select(&FORMS).find(|form| {
        form.select(&INPUTS).any(|input| {
            let name = input.value().attr("name");
            name == Some("pass")
                || (name == Some("form_id")
                    && input
                        .value()
                        .attr("value")
                        .is_some_and(|v| v.starts_with("user_login")))
        })
    })
}

fn login_fields(document: &Html) -> Result<(String, String), SessionError> {
    let form = login_form(document).ok_or(SessionError::LoginFormNotParsed)?;
    let value = |name| {
        form.select(&INPUTS).find_map(|input| {
            (input.value().attr("name") == Some(name))
                .then(|| {
                    input
                        .value()
                        .attr("value")
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                })
                .flatten()
        })
    };
    let form_build_id = value("form_build_id").ok_or(SessionError::LoginFormNotParsed)?;
    let form_id = value("form_id").unwrap_or_else(|| "user_login_block".to_string());
    Ok((form_build_id, form_id))
}

fn has_logout_link(document: &Html) -> bool {
    document.select(&LINKS).any(|link| {
        let path = link
            .value()
            .attr("href")
            .unwrap_or_default()
            .split('?')
            .next();
        matches!(path, Some("/user/logout" | "/p/logout" | "/logout"))
    })
}

pub fn looks_like_login_page(body: &[u8]) -> bool {
    let doc = Html::parse_document(&String::from_utf8_lossy(body));
    login_form(&doc).is_some() && !has_logout_link(&doc)
}

/// Сильные технические маркеры Cloudflare challenge-страницы.
const STRONG_CLOUDFLARE_MARKERS: &[&str] = &[
    "cf-challenge",
    "challenge-platform",
    "cdn-cgi/challenge",
    "checking your browser",
    "enable javascript and cookies to continue",
];

/// Слабые/текстовые маркеры CF (могут встречаться в названиях книг).
const SOFT_CLOUDFLARE_MARKERS: &[&str] = &["just a moment", "attention required"];

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

pub fn looks_like_cloudflare_body(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    STRONG_CLOUDFLARE_MARKERS
        .iter()
        .any(|marker| contains_ascii_ignore_case(&text, marker))
        || SOFT_CLOUDFLARE_MARKERS
            .iter()
            .any(|marker| contains_ascii_ignore_case(&text, marker))
}

fn has_flibusta_search_elements(document: &Html, body: &str) -> bool {
    if has_logout_link(document) {
        return true;
    }
    if document.select(&LINKS).any(|link| {
        let href = link.value().attr("href").unwrap_or_default();
        href.starts_with("/b/") || href.starts_with("/a/") || href.starts_with("/sequence/")
    }) {
        return true;
    }
    body.contains("Найденные книги")
        || body.contains("Найденные писатели")
        || body.contains("Найденные серии")
}

fn looks_like_search_cloudflare_page(document: &Html, body: &str) -> bool {
    if STRONG_CLOUDFLARE_MARKERS
        .iter()
        .any(|marker| contains_ascii_ignore_case(body, marker))
    {
        return true;
    }
    if has_flibusta_search_elements(document, body) {
        return false;
    }
    let has_soft = SOFT_CLOUDFLARE_MARKERS
        .iter()
        .any(|marker| contains_ascii_ignore_case(body, marker));
    has_soft
        && (contains_ascii_ignore_case(body, "cloudflare")
            || contains_ascii_ignore_case(body, "cdn-cgi")
            || contains_ascii_ignore_case(body, "ray id")
            || contains_ascii_ignore_case(body, "cf-"))
}

/// Cloudflare по метаданным транспортного ответа (без reqwest-заголовков).
pub fn is_cloudflare_meta(status: StatusCode, meta: &ResponseMeta) -> bool {
    if !matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
    ) && !status.is_server_error()
    {
        return false;
    }
    meta.header("cf-ray").is_some()
        || meta.header("cf-cache-status").is_some()
        || meta
            .header("server")
            .is_some_and(|value| value.to_ascii_lowercase().contains("cloudflare"))
}

/// Login-страница именно в выдаче поиска: форма логина есть, logout-ссылки
/// нет и контентных ссылок (/b/, /a/, /sequence/) нет. Сайдбар с формой
/// логина на настоящей выдаче анонимной сессии не должен считаться провалом.
fn looks_like_search_login_doc(document: &Html) -> bool {
    if has_logout_link(document) || login_form(document).is_none() {
        return false;
    }
    !document.select(&LINKS).any(|link| {
        let href = link.value().attr("href").unwrap_or_default();
        href.starts_with("/b/") || href.starts_with("/a/") || href.starts_with("/sequence/")
    })
}

#[cfg(test)]
fn looks_like_search_login_page(body: &str) -> bool {
    looks_like_search_login_doc(&Html::parse_document(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_login_fields_from_the_login_form_only() {
        let html = Html::parse_document(
            r#"<form><input name="form_build_id" value="search"></form>
            <form><input value='login' name='form_build_id'><input name='pass'>
            <input name='form_id' value='user_login'></form>"#,
        );
        assert_eq!(
            login_fields(&html).unwrap(),
            ("login".into(), "user_login".into())
        );
    }

    #[test]
    fn ignores_drupal_forms_unrelated_to_login() {
        assert!(!looks_like_login_page(
            br#"<form><input name="form_build_id" value="search"></form>"#
        ));
        assert!(looks_like_login_page(
            br#"<form><input name="pass"></form>"#
        ));
    }

    #[test]
    fn cloudflare_markers_and_headers_are_distinct() {
        assert!(looks_like_cloudflare_body(
            b"<title>Just a moment...</title> enable JavaScript and cookies to continue"
        ));
        assert!(looks_like_cloudflare_body(b"/cdn-cgi/challenge-platform/"));
        assert!(!looks_like_cloudflare_body(
            b"<html>powered by cloudflare footer</html>"
        ));
        assert!(!looks_like_cloudflare_body(b"<FictionBook>"));
        let empty_meta = ResponseMeta {
            status: 403,
            headers: std::collections::HashMap::new(),
            final_url: "http://mirror/".into(),
            content_length: None,
        };
        assert!(!is_cloudflare_meta(StatusCode::FORBIDDEN, &empty_meta));
        let mut cf_headers = std::collections::HashMap::new();
        cf_headers.insert("cf-ray".to_string(), "abc".to_string());
        let cf_meta = ResponseMeta {
            headers: cf_headers,
            ..empty_meta
        };
        assert!(is_cloudflare_meta(StatusCode::FORBIDDEN, &cf_meta));
    }

    #[test]
    fn retry_after_is_capped_and_jitter_bounded() {
        assert_eq!(
            parse_retry_after_value("3600"),
            Some(Duration::from_secs(60))
        );
        assert_eq!(parse_retry_after_value("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after_value("garbage"), None);
        // Дата в прошлом — нулевое ожидание, не паника.
        assert_eq!(
            parse_retry_after_value("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        for entropy in 0..500u64 {
            let delay = jittered_delay(Duration::from_secs(10), entropy);
            assert!((Duration::from_millis(7500)..=Duration::from_millis(12500)).contains(&delay));
        }
        assert_eq!(jittered_delay(Duration::ZERO, 42), Duration::ZERO);
        // Jitter не выходит за общий потолок.
        assert_eq!(
            jittered_delay(Duration::from_secs(3600), 500),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn search_login_page_needs_form_without_content_links() {
        let login_only = r#"<form><input name="pass"></form>"#;
        assert!(looks_like_search_login_page(login_only));
        // Выдача с сайдбаром логина — не провал.
        let results = r#"<form><input name="pass"></form><a href="/b/1">Книга</a>"#;
        assert!(!looks_like_search_login_page(results));
        let logged_in = r#"<form><input name="pass"></form><a href="/user/logout">Выйти</a>"#;
        assert!(!looks_like_search_login_page(logged_in));
    }

    #[test]
    fn session_error_kinds() {
        assert_eq!(
            SessionError::Cloudflare(StatusCode::FORBIDDEN).kind(),
            ErrorKind::Cloudflare
        );
        assert_eq!(
            SessionError::Status(StatusCode::FORBIDDEN).kind(),
            ErrorKind::Cloudflare
        );
        assert_eq!(
            SessionError::Status(StatusCode::NOT_FOUND).kind(),
            ErrorKind::Status
        );
        assert_eq!(SessionError::LoginRejected.kind(), ErrorKind::Login);
        assert_eq!(SessionError::Request("x".into()).kind(), ErrorKind::Network);
        assert!(retryable_login_error(&SessionError::Cloudflare(
            StatusCode::FORBIDDEN
        )));
        assert!(retryable_login_error(&SessionError::Status(
            StatusCode::FORBIDDEN
        )));
        assert!(!retryable_login_error(&SessionError::LoginRejected));
    }
    #[tokio::test]
    async fn search_uses_injected_transport() {
        use crate::transport::MockTransport;
        use std::sync::Arc;
        let mock = MockTransport::new().with_text(
            "http://mirror/booksearch?x=1",
            200,
            b"<a href=\"/b/1\">k</a>".to_vec(),
        );
        let session =
            Session::with_transport("http://mirror", Timeouts::default(), Arc::new(mock)).unwrap();
        let body = session
            .get_text_search("/booksearch?x=1", None)
            .await
            .unwrap();
        assert!(body.contains("/b/1"));
    }

    #[tokio::test]
    async fn search_allows_book_title_containing_just_a_moment() {
        use crate::transport::MockTransport;
        let mock = MockTransport::new().with_text(
            "http://mirror/booksearch?ask=just+a+moment",
            200,
            r#"<h3>Найденные книги</h3><ul><li><a href="/b/15">Just a Moment</a></li></ul>"#
                .as_bytes()
                .to_vec(),
        );
        let session =
            Session::with_transport("http://mirror", Timeouts::default(), Arc::new(mock)).unwrap();
        let body = session
            .get_text_search("/booksearch?ask=just+a+moment", None)
            .await
            .unwrap();
        assert!(body.contains("/b/15"));
    }

    #[tokio::test]
    async fn rejects_cannot_be_a_base_and_cross_origin_paths() {
        use crate::transport::MockTransport;
        assert!(Session::new("data:text/plain,hello", Timeouts::default()).is_err());
        assert!(Session::new("http://mirror/mirror", Timeouts::default()).is_err());
        assert!(Session::with_transport(
            "mailto:user@example.com",
            Timeouts::default(),
            Arc::new(MockTransport::new())
        )
        .is_err());

        let session = Session::with_transport(
            "https://flibusta.is",
            Timeouts::default(),
            Arc::new(MockTransport::new()),
        )
        .unwrap();
        assert!(session.get_text("https://evil.com/steal").await.is_err());
        assert!(session
            .get_text_search("//evil.com/steal", None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn clear_refresh_error_allows_immediate_retry() {
        use crate::transport::MockTransport;
        let session = Session::with_transport(
            "http://mirror",
            Timeouts::default(),
            Arc::new(MockTransport::new()),
        )
        .unwrap();
        {
            let mut guard = session.refresh_error.lock().unwrap();
            *guard = Some((SessionError::LoginRejected, Instant::now()));
        }
        let creds = ("u".to_string(), "p".to_string());
        assert!(matches!(
            session.refresh(0, &creds).await,
            Err(SessionError::LoginRejected)
        ));
        session.clear_refresh_error();
        assert!(session.refresh_error.lock().unwrap().is_none());
    }

    #[test]
    fn new_with_proxy_hides_credentials_on_error() {
        let err = Session::new_with_proxy(
            "https://flibusta.is",
            Timeouts::default(),
            Some("http://user:SUPERSECRET@bad proxy"),
        )
        .err()
        .unwrap();
        assert!(!err.to_string().contains("SUPERSECRET"));
    }
}
