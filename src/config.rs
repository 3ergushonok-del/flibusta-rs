//! Configuration: credentials, library path, egress proxy.

use std::path::{Path, PathBuf};

/// Зеркало по умолчанию, если ни CLI, ни env его не переопределяют.
pub const DEFAULT_BASE_URL: &str = "https://flibusta.is";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("некорректный базовый URL зеркала: {0}")]
    InvalidBaseUrl(String),
    #[error("некорректный URL прокси")]
    InvalidProxy,
    #[error("файл с учётными данными не найден: {0}")]
    CredMissing(String),
    #[error("в файле {0} нет FLIBUSTA_USER или FLIBUSTA_PASS")]
    CredIncomplete(String),
    #[error("не удалось прочитать {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

pub struct Config {
    pub cred: PathBuf,
    pub library: PathBuf,
    /// Нормализованный базовый URL зеркала (без хвостового слэша).
    pub base_url: String,
    pub proxy: Option<String>,
}

/// Разрешает каталог библиотеки без сетевой конфигурации (для `--check`).
pub fn library_dir(library: Option<&Path>) -> PathBuf {
    library_dir_with_home(library, std::env::home_dir().as_deref())
}

fn library_dir_with_home(library: Option<&Path>, home: Option<&Path>) -> PathBuf {
    library
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join("Books")))
        .unwrap_or_else(|| PathBuf::from("Books"))
}

fn cred_path_with_home(cred: Option<PathBuf>, home: Option<&Path>) -> PathBuf {
    cred.unwrap_or_else(|| home.map(|h| h.join(".flibusta.cred")).unwrap_or_default())
}

impl Config {
    /// Конфигурация со значениями по умолчанию (совместимый старый вход).
    pub fn from_paths(cred: Option<PathBuf>, library: Option<PathBuf>) -> Self {
        let home = std::env::home_dir();
        Self {
            cred: cred_path_with_home(cred, home.as_deref()),
            library: library_dir_with_home(library.as_deref(), home.as_deref()),
            base_url: DEFAULT_BASE_URL.to_string(),
            proxy: None,
        }
    }

    /// Конфигурация с CLI-опциями поверх env и значений по умолчанию.
    ///
    /// Приоритет для зеркала и прокси: CLI > env (`FLIBUSTA_BASE_URL` /
    /// `FLIBUSTA_PROXY`) > дефолт (зеркало — [`DEFAULT_BASE_URL`], прокси — отсутствует).
    pub fn from_options(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
    ) -> Result<Self, ConfigError> {
        Self::from_options_with_env(cred, library, base_url, proxy, |key| {
            std::env::var(key).ok()
        })
    }

    /// Та же сборка с явным источником env (тесты приоритетов без окружения).
    pub fn from_options_with_env<E: Fn(&str) -> Option<String>>(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
        env: E,
    ) -> Result<Self, ConfigError> {
        Self::from_options_with_env_and_home(
            cred,
            library,
            base_url,
            proxy,
            env,
            std::env::home_dir(),
        )
    }

    /// Сборка конфигурации с явными env и домашней директорией.
    pub fn from_options_with_env_and_home<E: Fn(&str) -> Option<String>>(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
        env: E,
        home: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let resolved_proxy = resolve_proxy(proxy, env("FLIBUSTA_PROXY"), None)?;
        let base_url = resolve_base_url(base_url, env("FLIBUSTA_BASE_URL"), DEFAULT_BASE_URL)?;
        // Loopback-зеркало (тесты, локальный прокси) не должно идти через egress-прокси.
        let proxy = if is_loopback_base(&base_url) {
            None
        } else {
            resolved_proxy
        };
        Ok(Self {
            cred: cred_path_with_home(cred, home.as_deref()),
            library: library_dir_with_home(library.as_deref(), home.as_deref()),
            base_url,
            proxy,
        })
    }
}

pub(crate) fn is_loopback_base(base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let bare = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    let lower = bare.to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost") || lower == "localhost.localdomain"
}

/// Нормализует базовый URL зеркала: только http/https с хостом, без
/// учётных данных, query/fragment и хвостового слэша. Текст ошибки URL не повторяет.
pub fn normalize_base_url(raw: &str) -> Result<String, ConfigError> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|_| ConfigError::InvalidBaseUrl("не разобран".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ConfigError::InvalidBaseUrl(
            "нужна схема http/https и хост".to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::InvalidBaseUrl(
            "базовый URL не должен содержать логин или пароль".to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ConfigError::InvalidBaseUrl(
            "базовый URL не должен содержать query (?) или fragment (#)".to_string(),
        ));
    }
    if !parsed.path().trim_matches('/').is_empty() {
        return Err(ConfigError::InvalidBaseUrl(
            "базовый URL не должен содержать путь: зеркало ожидается в корне".to_string(),
        ));
    }
    let mut text = parsed.to_string();
    while text.ends_with('/') {
        text.pop();
    }
    Ok(text)
}

/// Нормализует URL прокси (http/https/socks5 с хостом). Значение прокси —
/// секрет, в ошибку оно никогда не попадает.
pub fn normalize_proxy_url(raw: &str) -> Result<Option<String>, ConfigError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(raw).map_err(|_| ConfigError::InvalidProxy)?;
    if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h")
        || parsed.host_str().is_none()
    {
        return Err(ConfigError::InvalidProxy);
    }
    let mut text = parsed.to_string();
    while text.ends_with('/') {
        text.pop();
    }
    Ok(Some(text))
}

/// Приоритет зеркала: CLI > env > дефолт, с нормализацией выбранного.
pub fn resolve_base_url(
    cli: Option<&str>,
    env: Option<String>,
    default: &str,
) -> Result<String, ConfigError> {
    let chosen = cli
        .map(str::to_string)
        .or_else(|| env.filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| default.to_string());
    normalize_base_url(&chosen)
}

/// Приоритет прокси: CLI > env > fallback.
pub fn resolve_proxy(
    cli: Option<&str>,
    env: Option<String>,
    fallback: Option<String>,
) -> Result<Option<String>, ConfigError> {
    if let Some(cli) = cli {
        return normalize_proxy_url(cli);
    }
    if let Some(env) = env.filter(|v| !v.trim().is_empty()) {
        return normalize_proxy_url(&env);
    }
    match fallback {
        Some(value) => normalize_proxy_url(&value),
        None => Ok(None),
    }
}

/// Разбор cred-файла формата `KEY=value` (по строке на пару).
pub fn parse_creds(text: &str) -> Option<(String, String)> {
    let mut user = None;
    let mut pass = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "FLIBUSTA_USER" => user = Some(v.trim().to_string()),
                "FLIBUSTA_PASS" => pass = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    match (user, pass) {
        (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => Some((u, p)),
        _ => None,
    }
}

pub fn load_creds(path: &Path) -> Result<(String, String), ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::CredMissing(
            "~/.flibusta.cred (домашняя директория не определена)".to_string(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.permissions().mode() & 0o077 != 0 {
                eprintln!(
                    "предупреждение: {} доступен другим пользователям; рекомендуется chmod 600",
                    path.display()
                );
            }
        }
    }
    let text = std::fs::read_to_string(path).map_err(|source| {
        let path = path.display().to_string();
        if source.kind() == std::io::ErrorKind::NotFound {
            ConfigError::CredMissing(path)
        } else {
            ConfigError::Io { path, source }
        }
    })?;
    parse_creds(&text).ok_or_else(|| ConfigError::CredIncomplete(path.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detects_loopback_bases() {
        assert!(is_loopback_base("http://127.0.0.1:8080"));
        assert!(is_loopback_base("http://localhost:8080/v1"));
        assert!(is_loopback_base("http://[::1]:8080"));
        assert!(!is_loopback_base("https://flibusta.is"));
    }

    #[test]
    fn parses_complete_creds() {
        let (u, p) = parse_creds("FLIBUSTA_USER=alice\nFLIBUSTA_PASS=s3cret\n").unwrap();
        assert_eq!(u, "alice");
        assert_eq!(p, "s3cret");
    }

    #[test]
    fn rejects_missing_password() {
        assert!(parse_creds("FLIBUSTA_USER=alice\n").is_none());
    }

    #[test]
    fn rejects_empty_values() {
        assert!(parse_creds("FLIBUSTA_USER=\nFLIBUSTA_PASS=\n").is_none());
    }

    #[test]
    fn ignores_comments_and_blank_lines() {
        let text = "# comment\n\nFLIBUSTA_USER=bob\n\nFLIBUSTA_PASS=pw\n";
        assert_eq!(parse_creds(text).unwrap(), ("bob".into(), "pw".into()));
    }

    #[test]
    fn missing_file_is_named_in_error() {
        let err = load_creds(Path::new("/nonexistent/creds")).unwrap_err();
        assert!(matches!(err, ConfigError::CredMissing(_)));
        assert!(err.to_string().contains("/nonexistent/creds"));
    }

    #[test]
    fn incomplete_file_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cred");
        let mut f = std::fs::File::create(&p).unwrap();
        writeln!(f, "FLIBUSTA_USER=x").unwrap();
        let err = load_creds(&p).unwrap_err();
        assert!(matches!(err, ConfigError::CredIncomplete(_)));
    }

    #[test]
    fn base_url_is_normalized_and_validated() {
        assert_eq!(
            normalize_base_url("https://flibusta.is/").unwrap(),
            "https://flibusta.is"
        );
        assert_eq!(
            normalize_base_url("  http://127.0.0.1:8080//  ").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(normalize_base_url("ftp://flibusta.is").is_err());
        assert!(normalize_base_url("flibusta.is").is_err());
        assert!(normalize_base_url("").is_err());
        assert!(normalize_base_url("https://").is_err());
        assert!(normalize_base_url("https://flibusta.is?x=1").is_err());
        assert!(normalize_base_url("https://flibusta.is#frag").is_err());
        assert!(normalize_base_url("https://flibusta.is/?").is_err());
        assert!(normalize_base_url("https://flibusta.is/flibusta").is_err());
        assert!(normalize_base_url("http://127.0.0.1:8080/mirror/").is_err());
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080///").unwrap(),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn missing_home_does_not_fall_back_to_cwd() {
        let cfg =
            Config::from_options_with_env_and_home(None, None, None, None, |_| None, None).unwrap();
        assert!(cfg.cred.as_os_str().is_empty());
        assert_eq!(cfg.proxy, None);
        let err = load_creds(&cfg.cred).unwrap_err();
        assert!(matches!(err, ConfigError::CredMissing(_)));
    }

    #[test]
    fn base_and_proxy_prefer_cli_then_env_then_default() {
        let env = |key: &str| match key {
            "FLIBUSTA_BASE_URL" => Some("http://env-mirror:9000/".to_string()),
            "FLIBUSTA_PROXY" => Some("http://env-proxy:3128".to_string()),
            _ => None,
        };
        // CLI побеждает env.
        let cfg = Config::from_options_with_env(
            None,
            None,
            Some("https://cli-mirror/"),
            Some("http://cli-proxy:1080/"),
            env,
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://cli-mirror");
        assert_eq!(cfg.proxy.as_deref(), Some("http://cli-proxy:1080"));
        // Без CLI — env.
        let cfg = Config::from_options_with_env(None, None, None, None, env).unwrap();
        assert_eq!(cfg.base_url, "http://env-mirror:9000");
        assert_eq!(cfg.proxy.as_deref(), Some("http://env-proxy:3128"));
        // Без CLI и env — дефолты резолверов.
        assert_eq!(
            resolve_base_url(None, None, DEFAULT_BASE_URL).unwrap(),
            DEFAULT_BASE_URL
        );
        assert_eq!(
            resolve_proxy(None, None, Some("http://fallback:3128/".into())).unwrap(),
            Some("http://fallback:3128".to_string())
        );
        assert_eq!(resolve_proxy(None, Some("  ".into()), None).unwrap(), None);
    }

    #[test]
    fn proxy_value_never_appears_in_errors() {
        let secret = "http://user:SUPERSECRET@bad proxy url";
        let error = resolve_proxy(Some(secret), None, None).unwrap_err();
        assert!(!error.to_string().contains("SUPERSECRET"));
        assert!(!error.to_string().contains("user"));
        assert!(normalize_proxy_url("ftp://proxy:21").is_err());
        assert_eq!(
            normalize_proxy_url("socks5://127.0.0.1:1080/").unwrap(),
            Some("socks5://127.0.0.1:1080".to_string())
        );
    }

    #[test]
    fn parse_creds_strips_utf8_bom_and_base_url_rejects_userinfo() {
        let bom_creds = "\u{feff}FLIBUSTA_USER=alice\nFLIBUSTA_PASS=secret\n";
        assert_eq!(
            parse_creds(bom_creds),
            Some(("alice".to_string(), "secret".to_string()))
        );
        assert!(normalize_base_url("https://user:pass@flibusta.is").is_err());
        assert!(is_loopback_base("http://sub.localhost.:8080"));
        assert!(is_loopback_base("http://localhost.localdomain"));
    }
}
