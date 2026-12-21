//! Транспортный слой: ядро (поиск и закачка) ходит в сеть только через
//! [`Transport`], а не напрямую через reqwest. Реальная реализация —
//! [`HttpTransport`] поверх reqwest-клиента; тесты используют локальный
//! HTTP или [`MockTransport`] в памяти.

use std::{collections::HashMap, error::Error as StdError, io, path::Path, pin::Pin};

use async_trait::async_trait;
use futures_util::{stream, Stream, StreamExt};
use reqwest::Client;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::errors::{classify_io_error, ErrorCode, ErrorDetail, NetErrorKind, StorageErrorKind};

/// Разбор `Content-Range: bytes <start>-<end>/<total|*>`.
pub(crate) fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (unit, rest) = value.trim().split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.trim().split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    if let Some(size) = total {
        if end >= size || start >= size {
            return None;
        }
    }
    Some((start, end, total))
}

async fn truncate_to_len(path: &Path, len: u64) {
    if let Ok(file) = tokio::fs::OpenOptions::new().write(true).open(path).await {
        let _ = file.set_len(len).await;
    }
}

fn staging_path_for_dest(dest: &Path) -> std::path::PathBuf {
    let mut staging_name = dest
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("download"));
    staging_name.push(".staging");
    dest.with_file_name(staging_name)
}

/// Метаданные HTTP-ответа, снятые до чтения тела.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseMeta {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub final_url: String,
    pub content_length: Option<u64>,
}

impl ResponseMeta {
    /// Статус как reqwest [`reqwest::StatusCode`] (500 при невалидном коде —
    /// такое от настоящего сервера не приходит).
    pub fn status_code(&self) -> reqwest::StatusCode {
        reqwest::StatusCode::from_u16(self.status)
            .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn is_redirection(&self) -> bool {
        (300..400).contains(&self.status)
    }

    /// Заголовок по имени без учёта регистра; `None`, если отсутствует.
    pub fn header(&self, name: &str) -> Option<&str> {
        if name.bytes().all(|b| !b.is_ascii_uppercase()) {
            self.headers.get(name).map(String::as_str)
        } else {
            self.headers
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
        }
    }

    /// Все значения заголовка (сохраняет повторяющиеся `Set-Cookie`).
    pub fn header_values(&self, name: &str) -> Vec<&str> {
        let key = name.to_ascii_lowercase();
        let Some(raw) = self.headers.get(&key) else {
            return Vec::new();
        };
        if key == "set-cookie" {
            raw.split('\n').collect()
        } else {
            vec![raw.as_str()]
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("сетевая ошибка транспорта ({kind:?}): {message}")]
    Network {
        kind: NetErrorKind,
        status: Option<u16>,
        message: String,
    },
    #[error("ошибка файлового ввода-вывода ({kind:?}): {message}")]
    Io {
        kind: StorageErrorKind,
        raw_os_error: Option<i32>,
        message: String,
    },
    #[error("запрещённый редирект: {0}")]
    BlockedRedirect(String),
    #[error("тело ответа превышает ограничение")]
    TooLarge,
}

impl TransportError {
    pub fn network(kind: NetErrorKind, message: impl Into<String>) -> Self {
        Self::Network {
            kind,
            status: None,
            message: message.into(),
        }
    }

    pub fn network_with_status(
        kind: NetErrorKind,
        status: Option<u16>,
        message: impl Into<String>,
    ) -> Self {
        Self::Network {
            kind,
            status,
            message: message.into(),
        }
    }

    pub fn from_io(error: io::Error) -> Self {
        Self::Io {
            kind: classify_io_error(&error),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    pub fn net_kind(&self) -> Option<NetErrorKind> {
        match self {
            Self::Network { kind, .. } => Some(*kind),
            Self::BlockedRedirect(_) => Some(NetErrorKind::Redirect),
            Self::Io { .. } | Self::TooLarge => None,
        }
    }

    pub fn is_blocked_redirect(&self) -> bool {
        matches!(
            self,
            Self::BlockedRedirect(_)
                | Self::Network {
                    kind: NetErrorKind::Redirect,
                    ..
                }
        )
    }

    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::Network { kind, .. } => kind.to_error_code(),
            Self::Io { kind, .. } => kind.to_error_code(),
            Self::BlockedRedirect(_) => ErrorCode::BlockedRedirect,
            Self::TooLarge => ErrorCode::TooLarge,
        }
    }

    pub fn error_detail(&self) -> ErrorDetail {
        let mut detail = ErrorDetail::from_code(self.error_code(), self.to_string());
        match self {
            Self::Network { kind, status, .. } => {
                detail = detail.with_source_kind(kind.as_str());
                if let Some(code) = status {
                    detail = detail.with_http_status(*code);
                }
            }
            Self::Io { kind, .. } => {
                detail = detail.with_source_kind(kind.as_str());
            }
            Self::BlockedRedirect(_) => {
                detail = detail.with_source_kind("redirect");
            }
            Self::TooLarge => {
                detail = detail.with_source_kind("size_limit");
            }
        }
        detail
    }
}

/// Текстовый ответ целиком (HTML-страницы ограничены вызывающим).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextResponse {
    pub meta: ResponseMeta,
    pub body: Vec<u8>,
}

impl TextResponse {
    pub fn text_lossy(&self) -> String {
        if is_windows_1251(&self.meta, &self.body) {
            encoding_rs::WINDOWS_1251.decode(&self.body).0.into_owned()
        } else {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }
}

fn is_windows_1251(meta: &ResponseMeta, body: &[u8]) -> bool {
    if body.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return false;
    }
    if let Some(content_type) = meta.header("content-type") {
        if let Some(charset) = extract_charset_param(content_type, "charset") {
            let lower = charset.to_ascii_lowercase();
            if lower == "windows-1251" || lower == "cp1251" {
                return true;
            }
            if lower == "utf-8" || lower == "utf8" {
                return false;
            }
        }
    }
    let prefix_len = body.len().min(2048);
    let prefix = String::from_utf8_lossy(&body[..prefix_len]).to_ascii_lowercase();
    if let Some(charset) = extract_charset_param(&prefix, "charset") {
        return charset == "windows-1251" || charset == "cp1251";
    }
    if prefix.trim_start().starts_with("<?xml") {
        if let Some(encoding) = extract_charset_param(&prefix, "encoding") {
            return encoding == "windows-1251" || encoding == "cp1251";
        }
    }
    false
}

fn extract_charset_param<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(key) {
        let idx = search_from + rel;
        let boundary_ok = idx == 0
            || !lower.as_bytes()[idx - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[idx - 1] != b'_';
        let after_key = idx + key.len();
        if boundary_ok {
            let rest = text[after_key..].trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let val_part = after_eq.trim_start();
                let value = if let Some(quoted) = val_part.strip_prefix('"') {
                    quoted.split('"').next()
                } else if let Some(quoted) = val_part.strip_prefix('\'') {
                    quoted.split('\'').next()
                } else {
                    val_part
                        .split(|c: char| c.is_ascii_whitespace() || matches!(c, ';' | '>' | '?'))
                        .next()
                };
                if let Some(v) = value.filter(|v| !v.is_empty()) {
                    return Some(v);
                }
            }
        }
        search_from = after_key;
    }
    None
}

/// Поток чанков тела ответа.
pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, TransportError>> + Send>>;

/// Потоковый ответ: метаданные плюс чанки тела.
pub struct StreamResponse {
    pub meta: ResponseMeta,
    pub stream: ChunkStream,
}

/// Транспорт для текстовых GET, потоковой загрузки и метаданных ответа.
#[async_trait]
pub trait Transport: Send + Sync {
    /// GET целиком; тело ограничено `max_bytes`. HTTP-статус не ошибка
    /// транспорта: его несёт [`ResponseMeta`], решает вызывающий.
    async fn get_text(&self, url: &str, max_bytes: usize) -> Result<TextResponse, TransportError>;

    /// POST формы (`application/x-www-form-urlencoded`), ответ целиком.
    async fn post_form_text(
        &self,
        url: &str,
        form: &[(String, String)],
        max_bytes: usize,
    ) -> Result<TextResponse, TransportError>;

    /// GET потоком: метаданные сразу, тело — чанками из [`StreamResponse`].
    async fn get_stream(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<StreamResponse, TransportError>;

    /// Потоковая загрузка в файл. При `range_from = Some(n)`, n > 0,
    /// отправляется `Range: bytes=n-`; файл дописывается только при 206,
    /// в остальных случаях усекается и пишется заново. Метаданные ответа
    /// возвращаются вызывающему для обработки статусов.
    async fn download_to_file(
        &self,
        url: &str,
        dest: &Path,
        range_from: Option<u64>,
    ) -> Result<ResponseMeta, TransportError> {
        let requested_from = range_from.filter(|n| *n > 0);
        let headers: Vec<(String, String)> = match requested_from {
            Some(n) => vec![("Range".to_string(), format!("bytes={n}-"))],
            _ => Vec::new(),
        };
        let mut response = self.get_stream(url, &headers).await?;
        let meta = response.meta.clone();
        if !meta.is_success() {
            return Ok(meta);
        }
        let max_bytes = crate::validate::MAX_DOWNLOAD_BYTES;
        let (append, expected_range_len) = match (meta.status, requested_from) {
            (206, Some(from)) => {
                let Some((start, end, total)) =
                    meta.header("content-range").and_then(parse_content_range)
                else {
                    return Err(TransportError::network(
                        NetErrorKind::Other,
                        "сервер вернул некорректный Content-Range",
                    ));
                };
                if start != from {
                    return Err(TransportError::network(
                        NetErrorKind::Other,
                        "Content-Range не соответствует запрошенному смещению",
                    ));
                }
                if total.is_some_and(|size| size > max_bytes) {
                    return Err(TransportError::TooLarge);
                }
                (true, Some(end - start + 1))
            }
            _ => (false, None),
        };
        if append {
            let existing_len = match tokio::fs::metadata(dest).await {
                Ok(m) => m.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
                Err(e) => return Err(TransportError::from_io(e)),
            };
            let from = requested_from.unwrap_or(0);
            if existing_len != from {
                return Err(TransportError::network(
                    NetErrorKind::Other,
                    "длина файла не совпадает с запрошенным Range",
                ));
            }
            if let Some(cl) = meta.content_length {
                let total = existing_len
                    .checked_add(cl)
                    .ok_or(TransportError::TooLarge)?;
                if total > max_bytes {
                    return Err(TransportError::TooLarge);
                }
            }
            let append_result: Result<u64, TransportError> = async {
                let mut raw_file = tokio::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(dest)
                    .await
                    .map_err(TransportError::from_io)?;
                raw_file
                    .seek(io::SeekFrom::Start(existing_len))
                    .await
                    .map_err(TransportError::from_io)?;
                let mut file = raw_file;
                let mut received: u64 = 0;
                while let Some(chunk) = response.stream.next().await {
                    let chunk = chunk?;
                    let total = existing_len
                        .checked_add(received)
                        .and_then(|n| n.checked_add(chunk.len() as u64))
                        .ok_or(TransportError::TooLarge)?;
                    if total > max_bytes {
                        return Err(TransportError::TooLarge);
                    }
                    file.write_all(&chunk)
                        .await
                        .map_err(TransportError::from_io)?;
                    received += chunk.len() as u64;
                }
                file.flush().await.map_err(TransportError::from_io)?;
                Ok(received)
            }
            .await;
            let received = match append_result {
                Ok(received) => received,
                Err(error) => {
                    truncate_to_len(dest, existing_len).await;
                    return Err(error);
                }
            };
            if let Some(expected) = expected_range_len {
                if received != expected {
                    truncate_to_len(dest, existing_len).await;
                    return Err(TransportError::network(
                        NetErrorKind::Truncated,
                        format!("получено {received} байт вместо {expected} по Content-Range"),
                    ));
                }
            }
            if let Some(cl) = meta.content_length {
                if received != cl {
                    truncate_to_len(dest, existing_len).await;
                    return Err(TransportError::network(
                        NetErrorKind::Truncated,
                        format!("поток оборвался: получено {received} из {cl} байт"),
                    ));
                }
            }
        } else {
            let staging = staging_path_for_dest(dest);
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&staging)
                .await
                .map_err(TransportError::from_io)?;
            let mut total: u64 = 0;
            let fresh_result: Result<u64, TransportError> = async {
                while let Some(chunk) = response.stream.next().await {
                    let chunk = chunk?;
                    total = match total.checked_add(chunk.len() as u64) {
                        Some(n) if n <= max_bytes => n,
                        _ => return Err(TransportError::TooLarge),
                    };
                    file.write_all(&chunk)
                        .await
                        .map_err(TransportError::from_io)?;
                }
                file.flush().await.map_err(TransportError::from_io)?;
                Ok(total)
            }
            .await;
            let total = match fresh_result {
                Ok(total) => total,
                Err(error) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&staging).await;
                    return Err(error);
                }
            };
            drop(file);
            if let Some(expected) = meta.content_length {
                if total != expected {
                    let _ = tokio::fs::remove_file(&staging).await;
                    return Err(TransportError::network(
                        NetErrorKind::Truncated,
                        format!(
                            "поток оборвался или не совпал размер: получено {total} из {expected} байт"
                        ),
                    ));
                }
            }
            if let Err(e) = tokio::fs::rename(&staging, dest).await {
                let _ = tokio::fs::remove_file(&staging).await;
                return Err(TransportError::from_io(e));
            }
        }
        Ok(meta)
    }
}

/// Реальный транспорт поверх reqwest-клиента (куки/редиректы/прокси
/// настраивает тот, кто создал [`Client`]).
pub struct HttpTransport {
    client: Client,
}

impl HttpTransport {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

fn insert_header(headers: &mut HashMap<String, String>, key: String, val: String) {
    let sep = if key == "set-cookie" { "\n" } else { ", " };
    headers
        .entry(key)
        .and_modify(|existing| {
            existing.push_str(sep);
            existing.push_str(&val);
        })
        .or_insert(val);
}

fn meta_of(response: &reqwest::Response) -> ResponseMeta {
    let mut headers = HashMap::new();
    for (name, value) in response.headers() {
        let key = name.as_str().to_ascii_lowercase();
        let val = match value.to_str() {
            Ok(s) => s.to_string(),
            Err(_) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
        };
        insert_header(&mut headers, key, val);
    }
    ResponseMeta {
        status: response.status().as_u16(),
        headers,
        final_url: response.url().to_string(),
        content_length: response.content_length(),
    }
}

fn request_error(error: reqwest::Error) -> TransportError {
    let error = error.without_url();
    let status = error.status().map(|s| s.as_u16());
    let message = error.to_string();
    let lower = collect_error_chain_lowercase(&error);

    if is_blocked_redirect_chain(&error, &lower) {
        return TransportError::BlockedRedirect(message);
    }
    if error.is_redirect() {
        return TransportError::network_with_status(NetErrorKind::Redirect, status, message);
    }
    if error.is_timeout() {
        let kind = if error.is_connect() || lower.contains("connect") {
            NetErrorKind::ConnectTimeout
        } else {
            NetErrorKind::ReadTimeout
        };
        return TransportError::network_with_status(kind, status, message);
    }
    if has_reset_io_error(&error)
        || lower.contains("incomplete message")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
    {
        let kind = if error.is_body()
            || error.is_decode()
            || lower.contains("incomplete message")
            || lower.contains("eof")
        {
            NetErrorKind::Truncated
        } else {
            NetErrorKind::Reset
        };
        return TransportError::network_with_status(kind, status, message);
    }
    if error.is_body() {
        return TransportError::network_with_status(NetErrorKind::Body, status, message);
    }
    if error.is_decode() {
        return TransportError::network_with_status(NetErrorKind::Decode, status, message);
    }
    if status == Some(407)
        || lower.contains("proxy")
        || lower.contains("socks")
        || lower.contains("tunnel")
    {
        return TransportError::network_with_status(NetErrorKind::Proxy, status, message);
    }
    if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("rustls")
        || lower.contains("webpki")
        || lower.contains("handshake")
        || lower.contains("unknown issuer")
    {
        return TransportError::network_with_status(NetErrorKind::Tls, status, message);
    }
    if lower.contains("dns error")
        || lower.contains("failed to lookup address")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("nodename nor servname")
        || lower.contains("getaddrinfo")
    {
        return TransportError::network_with_status(NetErrorKind::Dns, status, message);
    }
    if has_reset_io_error(&error) || error.is_connect() {
        return TransportError::network_with_status(NetErrorKind::Reset, status, message);
    }
    TransportError::network_with_status(NetErrorKind::Other, status, message)
}

fn collect_error_chain_lowercase(error: &(dyn StdError + 'static)) -> String {
    let mut out = error.to_string().to_ascii_lowercase();
    let mut current = error.source();
    while let Some(source) = current {
        out.push(' ');
        out.push_str(&source.to_string().to_ascii_lowercase());
        current = source.source();
    }
    out
}

fn is_blocked_redirect_chain(error: &(dyn StdError + 'static), lower: &str) -> bool {
    if lower.contains("blocked redirect")
        || lower.contains("blocked dns resolution to private or disallowed")
        || lower.contains("private or disallowed")
        || lower.contains("downgrade from https to http")
    {
        return true;
    }
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(io_err) = source.downcast_ref::<io::Error>() {
            if io_err.kind() == io::ErrorKind::PermissionDenied
                && io_err
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("disallowed")
            {
                return true;
            }
        }
        current = source.source();
    }
    false
}

fn has_reset_io_error(error: &(dyn StdError + 'static)) -> bool {
    let mut current = error.source();
    while let Some(source) = current {
        if let Some(io_err) = source.downcast_ref::<io::Error>() {
            if matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionRefused
            ) {
                return true;
            }
        }
        current = source.source();
    }
    false
}

async fn read_capped(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, TransportError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if chunk.len() > max_bytes - body.len() {
            return Err(TransportError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[async_trait]
impl Transport for HttpTransport {
    async fn get_text(&self, url: &str, max_bytes: usize) -> Result<TextResponse, TransportError> {
        let response = self.client.get(url).send().await.map_err(request_error)?;
        let meta = meta_of(&response);
        let body = read_capped(response, max_bytes).await?;
        Ok(TextResponse { meta, body })
    }

    async fn post_form_text(
        &self,
        url: &str,
        form: &[(String, String)],
        max_bytes: usize,
    ) -> Result<TextResponse, TransportError> {
        let refs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let response = self
            .client
            .post(url)
            .form(&refs)
            .send()
            .await
            .map_err(request_error)?;
        let meta = meta_of(&response);
        let body = read_capped(response, max_bytes).await?;
        Ok(TextResponse { meta, body })
    }

    async fn get_stream(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<StreamResponse, TransportError> {
        let mut request = self.client.get(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().await.map_err(request_error)?;
        let meta = meta_of(&response);
        let stream = stream::unfold(Some(response), |mut state| async move {
            let response = state.as_mut()?;
            match response.chunk().await {
                Ok(Some(chunk)) => Some((Ok(chunk.to_vec()), state)),
                Ok(None) => None,
                Err(error) => Some((Err(request_error(error)), None)),
            }
        });
        Ok(StreamResponse {
            meta,
            stream: Box::pin(stream),
        })
    }
}

/// In-memory транспорт для тестов: тексты по URL и файлы с поддержкой Range.
#[derive(Debug, Default)]
pub struct MockTransport {
    texts: HashMap<String, (u16, Vec<u8>)>,
    files: HashMap<String, Vec<u8>>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(mut self, url: &str, status: u16, body: impl Into<Vec<u8>>) -> Self {
        self.texts.insert(url.to_string(), (status, body.into()));
        self
    }

    pub fn with_file(mut self, url: &str, bytes: Vec<u8>) -> Self {
        self.files.insert(url.to_string(), bytes);
        self
    }

    fn meta(status: u16, url: &str, extra: &[(&str, &str)]) -> ResponseMeta {
        let mut headers: HashMap<String, String> = HashMap::new();
        for (k, v) in extra {
            insert_header(&mut headers, k.to_ascii_lowercase(), (*v).to_string());
        }
        ResponseMeta {
            status,
            headers,
            final_url: url.to_string(),
            content_length: None,
        }
    }
}

#[async_trait]
impl Transport for MockTransport {
    async fn get_text(&self, url: &str, max_bytes: usize) -> Result<TextResponse, TransportError> {
        match self.texts.get(url) {
            Some((status, body)) => {
                if body.len() > max_bytes {
                    return Err(TransportError::TooLarge);
                }
                Ok(TextResponse {
                    meta: Self::meta(*status, url, &[]),
                    body: body.clone(),
                })
            }
            None => Err(TransportError::network(
                NetErrorKind::Other,
                format!("mock: нет текста {url}"),
            )),
        }
    }

    async fn post_form_text(
        &self,
        url: &str,
        _form: &[(String, String)],
        max_bytes: usize,
    ) -> Result<TextResponse, TransportError> {
        self.get_text(url, max_bytes).await
    }

    async fn get_stream(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<StreamResponse, TransportError> {
        let Some(bytes) = self.files.get(url) else {
            return Err(TransportError::network(
                NetErrorKind::Other,
                format!("mock: нет файла {url}"),
            ));
        };
        let range = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("range"))
            .and_then(|(_, value)| value.strip_prefix("bytes="))
            .and_then(|value| value.trim_end_matches('-').parse::<usize>().ok());
        let (status, slice, extra): (u16, &[u8], Vec<(String, String)>) = match range {
            Some(start) if start < bytes.len() => (
                206,
                &bytes[start..],
                vec![(
                    "Content-Range".to_string(),
                    format!("bytes {start}-{}/{}", bytes.len() - 1, bytes.len()),
                )],
            ),
            Some(_) => (416, &[], Vec::new()),
            None => (200, bytes.as_slice(), Vec::new()),
        };
        let extra_refs: Vec<(&str, &str)> = extra
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let meta = Self::meta(status, url, &extra_refs);
        let chunks: Vec<Result<Vec<u8>, TransportError>> =
            slice.chunks(4).map(|c| Ok(c.to_vec())).collect();
        Ok(StreamResponse {
            meta,
            stream: Box::pin(stream::iter(chunks)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_response(
        status: u16,
        headers: &[(&str, &str)],
        content_length: Option<u64>,
        body: &[u8],
        url: &str,
    ) -> StreamResponse {
        let mut meta = MockTransport::meta(status, url, headers);
        meta.content_length = content_length;
        let chunks: Vec<Result<Vec<u8>, TransportError>> = if body.is_empty() {
            Vec::new()
        } else {
            vec![Ok(body.to_vec())]
        };
        StreamResponse {
            meta,
            stream: Box::pin(stream::iter(chunks)),
        }
    }

    struct FnTransport<F>(F);

    #[async_trait::async_trait]
    impl<F> Transport for FnTransport<F>
    where
        F: Fn(&str, &[(String, String)]) -> Result<StreamResponse, TransportError> + Send + Sync,
    {
        async fn get_text(&self, _url: &str, _max: usize) -> Result<TextResponse, TransportError> {
            unreachable!()
        }
        async fn post_form_text(
            &self,
            _url: &str,
            _form: &[(String, String)],
            _max: usize,
        ) -> Result<TextResponse, TransportError> {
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

    #[tokio::test]
    async fn mock_text_and_meta() {
        let transport = MockTransport::new().with_text("http://m/x", 503, b"busy".to_vec());
        let response = transport.get_text("http://m/x", 1024).await.unwrap();
        assert_eq!(response.meta.status, 503);
        assert!(!response.meta.is_success());
        assert_eq!(response.text_lossy(), "busy");
    }

    #[tokio::test]
    async fn download_to_file_resumes_at_206_and_truncates_at_200() {
        let transport = MockTransport::new().with_file("http://m/book", b"0123456789".to_vec());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("book.fb2");
        // Частичный файл + Range → 206 и дозапись.
        tokio::fs::write(&dest, b"0123").await.unwrap();
        let meta = transport
            .download_to_file("http://m/book", &dest, Some(4))
            .await
            .unwrap();
        assert_eq!(meta.status, 206);
        assert_eq!(meta.header("content-range"), Some("bytes 4-9/10"));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"0123456789");
        // Без Range → 200, файл пишется с нуля.
        let meta = transport
            .download_to_file("http://m/book", &dest, None)
            .await
            .unwrap();
        assert_eq!(meta.status, 200);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"0123456789");
    }

    #[tokio::test]
    async fn download_to_file_does_not_truncate_on_error_status() {
        let transport = MockTransport::new()
            .with_text("http://m/err", 404, b"not found".to_vec())
            .with_file("http://m/missing", b"ignored".to_vec());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("book.fb2");
        tokio::fs::write(&dest, b"keep me").await.unwrap();

        struct ErrorStatusTransport;
        #[async_trait]
        impl Transport for ErrorStatusTransport {
            async fn get_text(
                &self,
                _url: &str,
                _max: usize,
            ) -> Result<TextResponse, TransportError> {
                unreachable!()
            }
            async fn post_form_text(
                &self,
                _url: &str,
                _form: &[(String, String)],
                _max: usize,
            ) -> Result<TextResponse, TransportError> {
                unreachable!()
            }
            async fn get_stream(
                &self,
                url: &str,
                _headers: &[(String, String)],
            ) -> Result<StreamResponse, TransportError> {
                Ok(StreamResponse {
                    meta: MockTransport::meta(500, url, &[]),
                    stream: Box::pin(stream::iter(vec![Ok(b"server error".to_vec())])),
                })
            }
        }

        let meta = ErrorStatusTransport
            .download_to_file("http://m/err", &dest, None)
            .await
            .unwrap();
        assert_eq!(meta.status, 500);
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"keep me");
        let _ = transport;
    }

    #[tokio::test]
    async fn mock_get_text_enforces_max_bytes() {
        let transport = MockTransport::new().with_text("http://m/big", 200, vec![b'a'; 100]);
        assert!(matches!(
            transport.get_text("http://m/big", 50).await,
            Err(TransportError::TooLarge)
        ));
    }

    #[test]
    fn text_lossy_decodes_windows_1251_from_header_or_meta() {
        let (encoded, _, _) = encoding_rs::WINDOWS_1251.encode("Привет, мир!");
        let resp_header = TextResponse {
            meta: MockTransport::meta(
                200,
                "http://m/1",
                &[("content-type", "text/html; charset=windows-1251")],
            ),
            body: encoded.to_vec(),
        };
        assert_eq!(resp_header.text_lossy(), "Привет, мир!");

        let mut html_meta = b"<meta charset=\"cp1251\"><p>".to_vec();
        html_meta.extend_from_slice(&encoded);
        let resp_meta = TextResponse {
            meta: MockTransport::meta(200, "http://m/2", &[]),
            body: html_meta,
        };
        assert!(resp_meta.text_lossy().contains("Привет, мир!"));
    }

    #[test]
    fn duplicate_set_cookie_headers_are_preserved() {
        let meta = MockTransport::meta(
            200,
            "http://m/login",
            &[
                ("Set-Cookie", "SESS1=a; Path=/"),
                ("set-cookie", "SESS2=b; Path=/"),
            ],
        );
        assert_eq!(
            meta.header_values("set-cookie"),
            vec!["SESS1=a; Path=/", "SESS2=b; Path=/"]
        );
    }

    #[test]
    fn parses_content_range_bounds() {
        assert_eq!(parse_content_range("bytes 4-9/10"), Some((4, 9, Some(10))));
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range("bytes 0-10/10"), None);
        assert_eq!(parse_content_range("bytes */10"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[tokio::test]
    async fn download_to_file_rejects_mismatched_content_range() {
        let transport = FnTransport(|url: &str, _headers: &[(String, String)]| {
            Ok(stream_response(
                206,
                &[("Content-Range", "bytes 0-3/10")],
                Some(4),
                b"xxxx",
                url,
            ))
        });
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("book.fb2");
        tokio::fs::write(&dest, b"0123").await.unwrap();
        let err = transport
            .download_to_file("http://m/book", &dest, Some(4))
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Network { .. }));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"0123");
    }

    #[tokio::test]
    async fn download_to_file_rejects_truncated_fresh_and_append_bodies() {
        let fresh_transport = FnTransport(|url: &str, _headers: &[(String, String)]| {
            Ok(stream_response(200, &[], Some(10), b"0123", url))
        });
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("book.fb2");
        tokio::fs::write(&dest, b"keep").await.unwrap();
        let err = fresh_transport
            .download_to_file("http://m/book", &dest, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            TransportError::Network {
                kind: NetErrorKind::Truncated,
                ..
            }
        ));
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"keep");
        assert!(!staging_path_for_dest(&dest).exists());

        let append_transport = FnTransport(|url: &str, _headers: &[(String, String)]| {
            Ok(stream_response(
                206,
                &[("Content-Range", "bytes 4-9/10")],
                None,
                b"45",
                url,
            ))
        });
        let err = append_transport
            .download_to_file("http://m/book", &dest, Some(4))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            TransportError::Network {
                kind: NetErrorKind::Truncated,
                ..
            }
        ));
        assert_eq!(
            tokio::fs::read(&dest).await.unwrap(),
            b"keep",
            "недополученный 206 откатывает дописанные байты"
        );
    }

    #[cfg(unix)]
    #[test]
    fn staging_path_keeps_non_utf8_destination_name() {
        use std::os::unix::ffi::OsStringExt;
        let name = std::ffi::OsString::from_vec(vec![b'b', 0xff, b'.', b'f', b'b', b'2']);
        let dest = std::path::PathBuf::from("/tmp").join(name);
        let staging = staging_path_for_dest(&dest);
        assert_ne!(
            staging.file_name().unwrap(),
            std::ffi::OsStr::new("download.staging")
        );
        assert!(staging
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .ends_with(b".staging"));
    }

    #[test]
    fn transport_error_exposes_typed_codes_and_details() {
        let dns = TransportError::network(NetErrorKind::Dns, "failed to lookup address");
        assert_eq!(dns.error_code(), ErrorCode::DnsResolution);
        assert_eq!(dns.error_detail().source_kind.as_deref(), Some("dns"));

        let tls = TransportError::network(NetErrorKind::Tls, "invalid peer certificate");
        assert_eq!(tls.error_code(), ErrorCode::TlsError);

        let blocked = TransportError::BlockedRedirect("private ip".into());
        assert!(blocked.is_blocked_redirect());
        assert_eq!(blocked.error_code(), ErrorCode::BlockedRedirect);

        let io_err = TransportError::from_io(io::Error::new(io::ErrorKind::PermissionDenied, "no"));
        assert_eq!(io_err.error_code(), ErrorCode::PermissionDenied);
        assert!(matches!(
            io_err,
            TransportError::Io {
                kind: StorageErrorKind::PermissionDenied,
                ..
            }
        ));
    }
}
