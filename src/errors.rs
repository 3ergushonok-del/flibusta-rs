//! Типизированная иерархия ошибок поверх существующего [`ErrorKind`].
//!
//! Модуль предоставляет гранулярные коды (`ErrorCode`), категории политики
//! реакции (`ErrorCategory`), структурированное описание (`ErrorDetail`),
//! а также классификаторы сетевых и файловых ошибок.

use std::io;

use serde::{Deserialize, Serialize};

use crate::report::ErrorKind;

/// Категория реакции на ошибку (для политики повторов, CLI и будущего TUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// Временный сбой — допустим ограниченный авто-повтор с backoff.
    Retryable,
    /// Требуется действие пользователя (пароль, капча, права, место на диске).
    UserActionRequired,
    /// Ошибка конкретной книги/запроса — пропустить и продолжить пакет.
    SkipBook,
    /// Критическая ошибка запуска или отмена пользователем.
    Fatal,
}

/// Уточнённый класс сетевой ошибки (из `reqwest::Error::is_*` и причин).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetErrorKind {
    Dns,
    Tls,
    ConnectTimeout,
    ReadTimeout,
    Reset,
    Proxy,
    Redirect,
    Decode,
    Truncated,
    Body,
    Other,
}

impl NetErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::ConnectTimeout => "connect_timeout",
            Self::ReadTimeout => "read_timeout",
            Self::Reset => "reset",
            Self::Proxy => "proxy",
            Self::Redirect => "redirect",
            Self::Decode => "decode",
            Self::Truncated => "truncated",
            Self::Body => "body",
            Self::Other => "other",
        }
    }

    pub const fn to_error_code(self) -> ErrorCode {
        match self {
            Self::Dns => ErrorCode::DnsResolution,
            Self::Tls => ErrorCode::TlsError,
            Self::ConnectTimeout => ErrorCode::ConnectTimeout,
            Self::ReadTimeout => ErrorCode::ReadTimeout,
            Self::Reset => ErrorCode::ConnectionReset,
            Self::Proxy => ErrorCode::ProxyError,
            Self::Redirect => ErrorCode::BlockedRedirect,
            Self::Decode => ErrorCode::DecodeError,
            Self::Truncated => ErrorCode::TruncatedBody,
            Self::Body | Self::Other => ErrorCode::NetworkOther,
        }
    }
}

/// Уточнённый класс ошибки файловой системы (учитывает Win32 и Unix-коды).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageErrorKind {
    DiskFull,
    PermissionDenied,
    FileLocked,
    PathTooLong,
    NotFound,
    LockTimeout,
    Io,
}

impl StorageErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DiskFull => "disk_full",
            Self::PermissionDenied => "permission_denied",
            Self::FileLocked => "file_locked",
            Self::PathTooLong => "path_too_long",
            Self::NotFound => "not_found",
            Self::LockTimeout => "lock_timeout",
            Self::Io => "io",
        }
    }

    pub const fn to_error_code(self) -> ErrorCode {
        match self {
            Self::DiskFull => ErrorCode::DiskFull,
            Self::PermissionDenied => ErrorCode::PermissionDenied,
            Self::FileLocked => ErrorCode::FileLocked,
            Self::PathTooLong => ErrorCode::PathTooLong,
            Self::LockTimeout => ErrorCode::LockTimeout,
            Self::NotFound | Self::Io => ErrorCode::StorageIo,
        }
    }
}

/// Гранулярный машиночитаемый код ошибки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    // Сеть / транспорт
    DnsResolution,
    TlsError,
    ConnectTimeout,
    ReadTimeout,
    ConnectionReset,
    ProxyError,
    BlockedRedirect,
    DecodeError,
    TruncatedBody,
    NetworkOther,
    // Авторизация / доступ / HTTP
    WrongCredentials,
    CredentialsMissing,
    KeyringUnavailable,
    KeyringFormat,
    SessionExpired,
    Forbidden,
    CloudflareChallenge,
    CaptchaRequired,
    RateLimited,
    NotFound,
    ServerError,
    HttpStatus,
    // Валидация / контент / запросы
    InvalidBook,
    TooLarge,
    BadArchive,
    NoFb2InArchive,
    BadFb2,
    PageTooLarge,
    QueryAmbiguous,
    QueryNotFound,
    TooManyBooks,
    ConfigInvalid,
    // Хранилище / ОС
    DiskFull,
    PermissionDenied,
    FileLocked,
    PathTooLong,
    LockTimeout,
    StorageIo,
    // Жизненный цикл
    Cancelled,
    Unknown,
}

impl ErrorCode {
    /// Обратно совместимая проекция в существующий [`ErrorKind`].
    pub const fn kind(&self) -> ErrorKind {
        match self {
            Self::DnsResolution
            | Self::TlsError
            | Self::ConnectTimeout
            | Self::ReadTimeout
            | Self::ConnectionReset
            | Self::ProxyError
            | Self::DecodeError
            | Self::TruncatedBody
            | Self::NetworkOther => ErrorKind::Network,
            Self::CloudflareChallenge | Self::CaptchaRequired => ErrorKind::Cloudflare,
            Self::Forbidden
            | Self::RateLimited
            | Self::NotFound
            | Self::ServerError
            | Self::HttpStatus
            | Self::BlockedRedirect => ErrorKind::Status,
            Self::WrongCredentials
            | Self::CredentialsMissing
            | Self::KeyringUnavailable
            | Self::KeyringFormat
            | Self::SessionExpired => ErrorKind::Login,
            Self::InvalidBook
            | Self::TooLarge
            | Self::BadArchive
            | Self::NoFb2InArchive
            | Self::BadFb2
            | Self::PageTooLarge
            | Self::QueryAmbiguous
            | Self::QueryNotFound
            | Self::TooManyBooks
            | Self::ConfigInvalid => ErrorKind::Validation,
            Self::DiskFull
            | Self::PermissionDenied
            | Self::FileLocked
            | Self::PathTooLong
            | Self::LockTimeout
            | Self::StorageIo => ErrorKind::Storage,
            Self::Cancelled | Self::Unknown => ErrorKind::Other,
        }
    }

    /// Категория реакции на ошибку.
    pub const fn category(&self) -> ErrorCategory {
        match self {
            Self::DnsResolution
            | Self::ConnectTimeout
            | Self::ReadTimeout
            | Self::ConnectionReset
            | Self::TruncatedBody
            | Self::NetworkOther
            | Self::CloudflareChallenge
            | Self::RateLimited
            | Self::ServerError
            | Self::LockTimeout => ErrorCategory::Retryable,
            Self::TlsError
            | Self::ProxyError
            | Self::WrongCredentials
            | Self::CredentialsMissing
            | Self::KeyringUnavailable
            | Self::KeyringFormat
            | Self::SessionExpired
            | Self::CaptchaRequired
            | Self::Forbidden
            | Self::DiskFull
            | Self::PermissionDenied
            | Self::FileLocked
            | Self::PathTooLong
            | Self::StorageIo => ErrorCategory::UserActionRequired,
            Self::BlockedRedirect
            | Self::DecodeError
            | Self::NotFound
            | Self::HttpStatus
            | Self::InvalidBook
            | Self::TooLarge
            | Self::BadArchive
            | Self::NoFb2InArchive
            | Self::BadFb2
            | Self::PageTooLarge
            | Self::QueryAmbiguous
            | Self::QueryNotFound
            | Self::TooManyBooks => ErrorCategory::SkipBook,
            Self::ConfigInvalid | Self::Cancelled | Self::Unknown => ErrorCategory::Fatal,
        }
    }
}

/// Подробное машиночитаемое описание ошибки (выводится при `--report-verbose`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub code: ErrorCode,
    pub kind: ErrorKind,
    pub category: ErrorCategory,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
}

impl ErrorDetail {
    pub fn from_code(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            kind: code.kind(),
            category: code.category(),
            message: message.into(),
            hint: error_hint(code).map(str::to_string),
            http_status: None,
            retry_after_ms: None,
            source_kind: None,
        }
    }

    pub fn with_http_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    pub fn with_retry_after_ms(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    pub fn with_source_kind(mut self, source_kind: impl Into<String>) -> Self {
        self.source_kind = Some(source_kind.into());
        self
    }
}

/// Короткая подсказка «что делать дальше» для конкретных кодов ошибок.
pub const fn error_hint(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::DnsResolution => Some(
            "проверьте DNS, имя зеркала (--base-url) и доступность сети; при блокировке задайте --proxy",
        ),
        ErrorCode::TlsError => Some(
            "проверьте системную дату/время и корневые сертификаты; при необходимости используйте другой --base-url или --proxy",
        ),
        ErrorCode::ConnectTimeout | ErrorCode::ReadTimeout => Some(
            "сервер не ответил вовремя — повторите позже или укажите другое зеркало/--proxy",
        ),
        ErrorCode::ConnectionReset | ErrorCode::TruncatedBody => Some(
            "соединение оборвалось — повторите запуск (докачка продолжит с .part) или проверьте --proxy",
        ),
        ErrorCode::ProxyError => {
            Some("проверьте URL и доступность прокси (--proxy / FLIBUSTA_PROXY / config.toml)")
        }
        ErrorCode::NetworkOther => Some(
            "проверьте сеть, --base-url или задайте --proxy; для диагностики запустите `flibusta-rs doctor`",
        ),
        ErrorCode::WrongCredentials => Some(
            "неверный логин или пароль — запустите `flibusta-rs setup`, чтобы обновить учётные данные",
        ),
        ErrorCode::CredentialsMissing => Some(
            "учётные данные не найдены — запустите `flibusta-rs setup` или передайте --cred <FILE>",
        ),
        ErrorCode::KeyringUnavailable => Some(
            "системное хранилище недоступно — разблокируйте его или выполните `flibusta-rs setup --credential-store file`",
        ),
        ErrorCode::KeyringFormat => Some(
            "запись в системном хранилище повреждена — перезапишите её через `flibusta-rs setup`",
        ),
        ErrorCode::SessionExpired => {
            Some("сессия истекла или отклонена — проверьте учётные данные через `flibusta-rs setup`")
        }
        ErrorCode::Forbidden => Some(
            "сервер вернул 403 Forbidden — проверьте права аккаунта, зеркало (--base-url) или --proxy",
        ),
        ErrorCode::CloudflareChallenge => Some(
            "сработала защита Cloudflare — подождите, смените --proxy или другое зеркало (--base-url)",
        ),
        ErrorCode::CaptchaRequired => Some(
            "сервер запросил капчу — откройте зеркало в браузере или смените --proxy/--base-url",
        ),
        ErrorCode::RateLimited => {
            Some("слишком много запросов (429) — подождите и снизьте --jobs")
        }
        ErrorCode::DiskFull => {
            Some("недостаточно места на диске — освободите место или укажите другую --library")
        }
        ErrorCode::PermissionDenied => {
            Some("нет прав на чтение или запись в --library — проверьте права каталога")
        }
        ErrorCode::FileLocked => Some(
            "файл занят другим процессом (ридер, антивирус, индексатор) — закройте его и повторите",
        ),
        ErrorCode::PathTooLong => Some(
            "путь к файлу слишком длинный — укажите более короткий путь в --library или --dest",
        ),
        ErrorCode::LockTimeout => {
            Some("каталог библиотеки занят другим процессом flibusta-rs — повторите позже")
        }
        ErrorCode::StorageIo => {
            Some("ошибка файловой системы — проверьте каталог --library и свободное место")
        }
        ErrorCode::ConfigInvalid => {
            Some("проверьте аргументы CLI и config.toml (или запустите `flibusta-rs doctor`)")
        }
        _ => None,
    }
}

/// Классифицирует `io::Error` текущей платформы в [`StorageErrorKind`].
pub fn classify_io_error(error: &io::Error) -> StorageErrorKind {
    let raw = error.raw_os_error();
    #[cfg(windows)]
    {
        classify_io_error_windows(error.kind(), raw)
    }
    #[cfg(unix)]
    {
        classify_io_error_unix(error.kind(), raw)
    }
    #[cfg(not(any(windows, unix)))]
    {
        classify_io_kind_fallback(error.kind())
    }
}

/// Классификация Win32-кодов (`32/33/112/206/3/5`) с фолбэком по `io::ErrorKind`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn classify_io_error_windows(
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
) -> StorageErrorKind {
    match raw_os_error {
        Some(32 | 33) => StorageErrorKind::FileLocked, // ERROR_SHARING_VIOLATION / ERROR_LOCK_VIOLATION
        Some(112) => StorageErrorKind::DiskFull,       // ERROR_DISK_FULL
        Some(206) => StorageErrorKind::PathTooLong,    // ERROR_FILENAME_EXCED_RANGE
        Some(3) => StorageErrorKind::NotFound,         // ERROR_PATH_NOT_FOUND
        Some(5) => StorageErrorKind::PermissionDenied, // ERROR_ACCESS_DENIED
        _ => classify_io_kind_fallback(kind),
    }
}

/// Классификация Unix-кодов (`ENOSPC`/`EDQUOT`/`EACCES`/`EPERM`/`ENAMETOOLONG`/`ENOENT`).
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
pub(crate) fn classify_io_error_unix(
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
) -> StorageErrorKind {
    match raw_os_error {
        Some(28 | 122 | 69) => {
            // ENOSPC (28); EDQUOT: 122 (Linux), 69 (macOS/BSD)
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            if raw_os_error == Some(122) {
                return classify_io_kind_fallback(kind);
            }
            #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
            if raw_os_error == Some(69) {
                return classify_io_kind_fallback(kind);
            }
            StorageErrorKind::DiskFull
        }
        Some(36 | 63) => {
            // ENAMETOOLONG: 36 (Linux), 63 (macOS/BSD)
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            if raw_os_error == Some(36) {
                return classify_io_kind_fallback(kind);
            }
            #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
            if raw_os_error == Some(63) {
                return classify_io_kind_fallback(kind);
            }
            StorageErrorKind::PathTooLong
        }
        Some(1 | 13) => StorageErrorKind::PermissionDenied, // EPERM / EACCES
        Some(2) => StorageErrorKind::NotFound,              // ENOENT
        _ => classify_io_kind_fallback(kind),
    }
}

const fn classify_io_kind_fallback(kind: io::ErrorKind) -> StorageErrorKind {
    match kind {
        io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
        io::ErrorKind::NotFound => StorageErrorKind::NotFound,
        io::ErrorKind::TimedOut => StorageErrorKind::LockTimeout,
        _ => StorageErrorKind::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_projects_to_backward_compatible_kind_and_category() {
        assert_eq!(ErrorCode::DnsResolution.kind(), ErrorKind::Network);
        assert_eq!(
            ErrorCode::DnsResolution.category(),
            ErrorCategory::Retryable
        );
        assert_eq!(ErrorCode::TlsError.kind(), ErrorKind::Network);
        assert_eq!(
            ErrorCode::TlsError.category(),
            ErrorCategory::UserActionRequired
        );
        assert_eq!(ErrorCode::Forbidden.kind(), ErrorKind::Status);
        assert_eq!(
            ErrorCode::Forbidden.category(),
            ErrorCategory::UserActionRequired
        );
        assert_eq!(ErrorCode::CloudflareChallenge.kind(), ErrorKind::Cloudflare);
        assert_eq!(
            ErrorCode::CloudflareChallenge.category(),
            ErrorCategory::Retryable
        );
        assert_eq!(ErrorCode::CaptchaRequired.kind(), ErrorKind::Cloudflare);
        assert_eq!(
            ErrorCode::CaptchaRequired.category(),
            ErrorCategory::UserActionRequired
        );
        assert_eq!(ErrorCode::RateLimited.kind(), ErrorKind::Status);
        assert_eq!(ErrorCode::RateLimited.category(), ErrorCategory::Retryable);
        assert_eq!(ErrorCode::WrongCredentials.kind(), ErrorKind::Login);
        assert_eq!(
            ErrorCode::WrongCredentials.category(),
            ErrorCategory::UserActionRequired
        );
        assert_eq!(ErrorCode::NotFound.category(), ErrorCategory::SkipBook);
        assert_eq!(ErrorCode::InvalidBook.kind(), ErrorKind::Validation);
        assert_eq!(ErrorCode::DiskFull.kind(), ErrorKind::Storage);
        assert_eq!(ErrorCode::ConfigInvalid.category(), ErrorCategory::Fatal);
        assert_eq!(ErrorCode::Cancelled.kind(), ErrorKind::Other);
        assert_eq!(ErrorCode::Cancelled.category(), ErrorCategory::Fatal);
    }

    #[test]
    fn error_detail_serializes_with_expected_schema() {
        let detail = ErrorDetail::from_code(ErrorCode::RateLimited, "429")
            .with_http_status(429)
            .with_retry_after_ms(5000)
            .with_source_kind("http");
        let v = serde_json::to_value(&detail).unwrap();
        assert_eq!(v["code"], "rate_limited");
        assert_eq!(v["kind"], "status");
        assert_eq!(v["category"], "retryable");
        assert_eq!(v["message"], "429");
        assert_eq!(v["http_status"], 429);
        assert_eq!(v["retry_after_ms"], 5000);
        assert_eq!(v["source_kind"], "http");
        assert!(v["hint"].as_str().unwrap().contains("429"));

        let simple = ErrorDetail::from_code(ErrorCode::NotFound, "404");
        let v2 = serde_json::to_value(&simple).unwrap();
        assert!(v2.get("hint").is_none());
        assert!(v2.get("http_status").is_none());
        assert!(v2.get("retry_after_ms").is_none());
        assert!(v2.get("source_kind").is_none());
    }

    #[test]
    fn net_and_storage_kinds_map_to_error_codes() {
        assert_eq!(NetErrorKind::Dns.to_error_code(), ErrorCode::DnsResolution);
        assert_eq!(NetErrorKind::Tls.to_error_code(), ErrorCode::TlsError);
        assert_eq!(
            NetErrorKind::Redirect.to_error_code(),
            ErrorCode::BlockedRedirect
        );
        assert_eq!(
            NetErrorKind::Truncated.to_error_code(),
            ErrorCode::TruncatedBody
        );
        assert_eq!(
            StorageErrorKind::FileLocked.to_error_code(),
            ErrorCode::FileLocked
        );
        assert_eq!(
            StorageErrorKind::DiskFull.to_error_code(),
            ErrorCode::DiskFull
        );
        assert_eq!(
            StorageErrorKind::PathTooLong.to_error_code(),
            ErrorCode::PathTooLong
        );
    }

    #[test]
    fn classifies_win32_and_unix_io_errors() {
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(32)),
            StorageErrorKind::FileLocked
        );
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(33)),
            StorageErrorKind::FileLocked
        );
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(112)),
            StorageErrorKind::DiskFull
        );
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(206)),
            StorageErrorKind::PathTooLong
        );
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(3)),
            StorageErrorKind::NotFound
        );
        assert_eq!(
            classify_io_error_windows(io::ErrorKind::Other, Some(5)),
            StorageErrorKind::PermissionDenied
        );
        assert_eq!(
            classify_io_error_unix(io::ErrorKind::Other, Some(28)),
            StorageErrorKind::DiskFull
        );
        assert_eq!(
            classify_io_error_unix(io::ErrorKind::Other, Some(13)),
            StorageErrorKind::PermissionDenied
        );
        assert_eq!(
            classify_io_error_unix(io::ErrorKind::Other, Some(1)),
            StorageErrorKind::PermissionDenied
        );
        assert_eq!(
            classify_io_error_unix(io::ErrorKind::Other, Some(2)),
            StorageErrorKind::NotFound
        );
        assert_eq!(
            classify_io_error_unix(io::ErrorKind::PermissionDenied, None),
            StorageErrorKind::PermissionDenied
        );
        #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
        {
            assert_eq!(
                classify_io_error_unix(io::ErrorKind::Other, Some(122)),
                StorageErrorKind::DiskFull
            );
            assert_eq!(
                classify_io_error_unix(io::ErrorKind::Other, Some(36)),
                StorageErrorKind::PathTooLong
            );
        }
    }

    #[test]
    fn hints_exist_for_actionable_codes() {
        for code in [
            ErrorCode::DnsResolution,
            ErrorCode::TlsError,
            ErrorCode::WrongCredentials,
            ErrorCode::KeyringUnavailable,
            ErrorCode::CaptchaRequired,
            ErrorCode::DiskFull,
            ErrorCode::FileLocked,
            ErrorCode::PathTooLong,
            ErrorCode::RateLimited,
        ] {
            assert!(error_hint(code).is_some(), "missing hint for {code:?}");
        }
        assert!(error_hint(ErrorCode::NotFound).is_none());
        assert!(error_hint(ErrorCode::InvalidBook).is_none());
    }
}
