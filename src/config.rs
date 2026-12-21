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
    #[error("не удалось прочитать конфиг {path}: {source}")]
    ConfigIo {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("некорректный конфиг {path}: {message}")]
    ConfigParse { path: String, message: String },
    #[error("некорректное значение {key} в конфиге {path}: {reason}")]
    ConfigValue {
        path: String,
        key: String,
        reason: String,
    },
    #[error("не удалось записать конфиг {path}: {source}")]
    ConfigWriteIo {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("не удалось записать конфиг {path}: {reason}")]
    ConfigWrite { path: String, reason: String },
}

/// Источник эффективного значения настройки (для `doctor` и документации).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingSource {
    Cli,
    Env,
    Config,
    Default,
}

impl SettingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::Config => "config",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingSources {
    pub base_url: SettingSource,
    pub proxy: SettingSource,
    pub library: SettingSource,
}

pub struct Config {
    pub cred: PathBuf,
    /// Был ли путь к учётным данным задан явно через `--cred`.
    pub cred_explicit: bool,
    pub library: PathBuf,
    /// Нормализованный базовый URL зеркала (без хвостового слэша).
    pub base_url: String,
    pub proxy: Option<String>,
    pub sources: SettingSources,
}

/// Разрешает каталог библиотеки без сетевой конфигурации (для `--check`).
pub fn library_dir(library: Option<&Path>) -> PathBuf {
    library_dir_with_home(library, std::env::home_dir().as_deref())
}

/// То же с учётом `FLIBUSTA_LIBRARY` и `config.toml` (для `--check`).
/// При чтении `config.toml` разбирается только ключ `library`, чтобы невалидные
/// сетевые настройки (`base_url`/`proxy`) не ломали оффлайн-аудит.
pub fn library_dir_configured(library: Option<&Path>) -> Result<PathBuf, ConfigError> {
    let env = |key: &str| std::env::var(key).ok();
    let config_path = crate::settings::config_path(&env);
    library_dir_configured_with(
        library,
        env,
        std::env::home_dir().as_deref(),
        config_path.as_deref(),
    )
}

fn library_dir_configured_with<E: Fn(&str) -> Option<String>>(
    library: Option<&Path>,
    env: E,
    home: Option<&Path>,
    config_path: Option<&Path>,
) -> Result<PathBuf, ConfigError> {
    if let Some(library) = library {
        return Ok(library.to_path_buf());
    }
    let env_library = env("FLIBUSTA_LIBRARY");
    if let Some(env_library) = env_library.filter(|value| !value.trim().is_empty()) {
        return Ok(PathBuf::from(env_library));
    }
    let cfg_library = match config_path {
        Some(path) => load_library_from_config(path)?,
        None => None,
    };
    Ok(resolve_library(None, None, cfg_library.as_deref(), home))
}

fn read_config_text(path: &Path) -> Result<Option<String>, ConfigError> {
    let path_text = path.display().to_string();
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::ConfigIo {
                path: path_text,
                source,
            })
        }
    };
    if meta.is_dir() {
        return Err(ConfigError::ConfigIo {
            path: path_text,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ожидался файл, а не каталог",
            ),
        });
    }
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::ConfigIo {
        path: path_text,
        source,
    })?;
    Ok(Some(text))
}

fn load_file_config_with_bom(
    path: &Path,
) -> Result<Option<crate::settings::FileConfig>, ConfigError> {
    let Some(text) = read_config_text(path)? else {
        return Ok(None);
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    crate::settings::parse_file_config(path, text).map(Some)
}

fn load_library_from_config(path: &Path) -> Result<Option<String>, ConfigError> {
    let Some(text) = read_config_text(path)? else {
        return Ok(None);
    };
    let path_text = path.display().to_string();
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let table: toml::Table = toml::from_str(text).map_err(|error| ConfigError::ConfigParse {
        path: path_text.clone(),
        message: format!("некорректный TOML: {}", error.message()),
    })?;
    let Some(value) = table.get("library") else {
        return Ok(None);
    };
    let raw = value.as_str().ok_or_else(|| ConfigError::ConfigValue {
        path: path_text.clone(),
        key: "library".to_string(),
        reason: "ожидается строка".to_string(),
    })?;
    if raw.trim().is_empty() {
        return Err(ConfigError::ConfigValue {
            path: path_text,
            key: "library".to_string(),
            reason: "путь библиотеки не должен быть пустым".to_string(),
        });
    }
    if raw.contains('\0') {
        return Err(ConfigError::ConfigValue {
            path: path_text,
            key: "library".to_string(),
            reason: "путь библиотеки содержит NUL".to_string(),
        });
    }
    Ok(Some(raw.to_string()))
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
        let cred_explicit = cred.is_some();
        Self {
            cred: cred_path_with_home(cred, home.as_deref()),
            cred_explicit,
            library: library_dir_with_home(library.as_deref(), home.as_deref()),
            base_url: DEFAULT_BASE_URL.to_string(),
            proxy: None,
            sources: SettingSources {
                base_url: SettingSource::Default,
                proxy: SettingSource::Default,
                library: SettingSource::Default,
            },
        }
    }

    /// Конфигурация с CLI-опциями поверх env, `config.toml` и значений по умолчанию.
    ///
    /// Приоритет: CLI > env (`FLIBUSTA_BASE_URL` / `FLIBUSTA_PROXY` /
    /// `FLIBUSTA_LIBRARY`) > `config.toml` (или `FLIBUSTA_CONFIG`) > дефолты.
    pub fn from_options(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
    ) -> Result<Self, ConfigError> {
        let env = |key: &str| std::env::var(key).ok();
        let config_path = crate::settings::config_path(&env);
        let home = std::env::home_dir();
        Self::from_options_with_env_home_and_config(
            cred,
            library,
            base_url,
            proxy,
            env,
            home,
            config_path.as_deref(),
        )
    }

    /// Та же сборка с явным источником env (тесты приоритетов без окружения).
    /// `FLIBUSTA_CONFIG` из переданного env тоже учитывается; путь ProjectDirs
    /// здесь не читается, чтобы unit-тесты не зависели от конфига машины.
    pub fn from_options_with_env<E: Fn(&str) -> Option<String>>(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
        env: E,
    ) -> Result<Self, ConfigError> {
        let config_path = crate::settings::explicit_config_path(&env);
        Self::from_options_with_env_home_and_config(
            cred,
            library,
            base_url,
            proxy,
            env,
            std::env::home_dir(),
            config_path.as_deref(),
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
        let config_path = crate::settings::explicit_config_path(&env);
        Self::from_options_with_env_home_and_config(
            cred,
            library,
            base_url,
            proxy,
            env,
            home,
            config_path.as_deref(),
        )
    }

    /// Полная сборка с явным путём к `config.toml` (для тестов, setup, doctor).
    #[allow(clippy::too_many_arguments)]
    pub fn from_options_with_env_home_and_config<E: Fn(&str) -> Option<String>>(
        cred: Option<PathBuf>,
        library: Option<PathBuf>,
        base_url: Option<&str>,
        proxy: Option<&str>,
        env: E,
        home: Option<PathBuf>,
        config_path: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let file_config = match config_path {
            Some(path) => load_file_config_with_bom(path)?,
            None => None,
        };
        let cfg_base = file_config.as_ref().and_then(|c| c.base_url.as_deref());
        let cfg_proxy = file_config.as_ref().and_then(|c| c.proxy.as_deref());
        let cfg_library = file_config.as_ref().and_then(|c| c.library.as_deref());

        let env_base = env("FLIBUSTA_BASE_URL");
        let env_proxy = env("FLIBUSTA_PROXY");
        let env_library = env("FLIBUSTA_LIBRARY");

        let sources = SettingSources {
            base_url: layer_source(base_url.is_some(), env_base.as_deref(), cfg_base),
            proxy: layer_source(proxy.is_some(), env_proxy.as_deref(), cfg_proxy),
            library: layer_source(library.is_some(), env_library.as_deref(), cfg_library),
        };
        let base_url = resolve_base_url(base_url, env_base.clone(), cfg_base, DEFAULT_BASE_URL)?;
        let resolved_proxy = resolve_proxy(proxy, env_proxy.clone(), cfg_proxy, None)?;
        // Loopback-зеркало (тесты, локальный прокси) не должно идти через egress-прокси.
        let proxy = if is_loopback_base(&base_url) {
            None
        } else {
            resolved_proxy
        };
        let cred_explicit = cred.is_some();
        let library_path = resolve_library(
            library.clone(),
            env_library.clone(),
            cfg_library,
            home.as_deref(),
        );
        Ok(Self {
            cred: cred_path_with_home(cred, home.as_deref()),
            cred_explicit,
            library: library_path,
            base_url,
            proxy,
            sources,
        })
    }
}

fn layer_source(
    cli_present: bool,
    env_value: Option<&str>,
    config_value: Option<&str>,
) -> SettingSource {
    if cli_present {
        SettingSource::Cli
    } else if env_value.is_some_and(|value| !value.trim().is_empty()) {
        SettingSource::Env
    } else if config_value.is_some() {
        SettingSource::Config
    } else {
        SettingSource::Default
    }
}

/// Безопасное представление прокси `схема://хост:порт` без логина/пароля,
/// пути, query и fragment. Некорректный URL в вывод не повторяется.
pub fn mask_proxy(raw: &str) -> String {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return "прокси (некорректный URL)".to_string();
    };
    let Some(host) = url.host_str() else {
        return "прокси (некорректный URL)".to_string();
    };
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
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

/// Приоритет зеркала: CLI > env > `config.toml` > дефолт, с нормализацией выбранного.
pub fn resolve_base_url(
    cli: Option<&str>,
    env: Option<String>,
    config: Option<&str>,
    default: &str,
) -> Result<String, ConfigError> {
    let chosen = cli
        .map(str::to_string)
        .or_else(|| env.filter(|v| !v.trim().is_empty()))
        .or_else(|| config.map(str::to_string))
        .unwrap_or_else(|| default.to_string());
    normalize_base_url(&chosen)
}

/// Приоритет прокси: CLI > env > `config.toml` > fallback.
pub fn resolve_proxy(
    cli: Option<&str>,
    env: Option<String>,
    config: Option<&str>,
    fallback: Option<String>,
) -> Result<Option<String>, ConfigError> {
    if let Some(cli) = cli {
        return normalize_proxy_url(cli);
    }
    if let Some(env) = env.filter(|v| !v.trim().is_empty()) {
        return normalize_proxy_url(&env);
    }
    if let Some(config) = config {
        return normalize_proxy_url(config);
    }
    match fallback {
        Some(value) => normalize_proxy_url(&value),
        None => Ok(None),
    }
}

/// Приоритет каталога библиотеки: CLI > `FLIBUSTA_LIBRARY` > `config.toml` > `~/Books`.
pub fn resolve_library(
    cli: Option<PathBuf>,
    env: Option<String>,
    config: Option<&str>,
    home: Option<&Path>,
) -> PathBuf {
    if let Some(cli) = cli {
        return cli;
    }
    if let Some(env) = env.filter(|value| !value.trim().is_empty()) {
        return PathBuf::from(env);
    }
    if let Some(config) = config.filter(|value| !value.trim().is_empty()) {
        return PathBuf::from(config);
    }
    home.map(|home| home.join("Books"))
        .unwrap_or_else(|| PathBuf::from("Books"))
}

/// Разбор cred-файла формата `KEY=value` (по строке на пару).
/// Ведущие и хвостовые пробелы в `FLIBUSTA_PASS` сохраняются.
pub fn parse_creds(text: &str) -> Option<(String, String)> {
    let mut user = None;
    let mut pass = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "FLIBUSTA_USER" => user = Some(v.trim().to_string()),
                "FLIBUSTA_PASS" => pass = Some(v.to_string()),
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
    load_creds_with_events(path, None)
}

/// Вариант [`load_creds`] с отправкой предупреждения о правах через [`crate::events::EventSink`].
pub fn load_creds_with_events(
    path: &Path,
    events: Option<&dyn crate::events::EventSink>,
) -> Result<(String, String), ConfigError> {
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
                let message = format!(
                    "{} доступен другим пользователям; рекомендуется chmod 600",
                    path.display()
                );
                if let Some(sink) = events {
                    sink.emit(crate::events::RunEvent::Warning {
                        code: crate::errors::ErrorCode::PermissionDenied,
                        message,
                        hint: Some("выполните chmod 600 на файле учётных данных".to_string()),
                    });
                } else {
                    eprintln!("предупреждение: {message}");
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = events;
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
            resolve_base_url(None, None, None, DEFAULT_BASE_URL).unwrap(),
            DEFAULT_BASE_URL
        );
        assert_eq!(
            resolve_proxy(None, None, None, Some("http://fallback:3128/".into())).unwrap(),
            Some("http://fallback:3128".to_string())
        );
        assert_eq!(
            resolve_proxy(None, Some("  ".into()), None, None).unwrap(),
            None
        );
    }

    #[test]
    fn proxy_value_never_appears_in_errors() {
        let secret = "http://user:SUPERSECRET@bad proxy url";
        let error = resolve_proxy(Some(secret), None, None, None).unwrap_err();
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

    fn write_config(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn config_file_layer_sits_between_env_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "base_url = \"https://config-mirror/\"\nproxy = \"socks5://config-proxy:1080\"\nlibrary = \"/config/Books\"\n",
        );
        let env_none = |_: &str| None;
        let cfg = Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            env_none,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://config-mirror");
        assert_eq!(cfg.proxy.as_deref(), Some("socks5://config-proxy:1080"));
        assert_eq!(cfg.library, Path::new("/config/Books"));
        assert_eq!(cfg.sources.base_url, SettingSource::Config);
        assert_eq!(cfg.sources.proxy, SettingSource::Config);
        assert_eq!(cfg.sources.library, SettingSource::Config);

        // env перекрывает config.toml.
        let env = |key: &str| match key {
            "FLIBUSTA_BASE_URL" => Some("https://env-mirror".to_string()),
            "FLIBUSTA_PROXY" => Some("http://env-proxy:3128".to_string()),
            "FLIBUSTA_LIBRARY" => Some("/env/Books".to_string()),
            _ => None,
        };
        let cfg = Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            env,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://env-mirror");
        assert_eq!(cfg.proxy.as_deref(), Some("http://env-proxy:3128"));
        assert_eq!(cfg.library, Path::new("/env/Books"));
        assert_eq!(cfg.sources.base_url, SettingSource::Env);
        assert_eq!(cfg.sources.proxy, SettingSource::Env);
        assert_eq!(cfg.sources.library, SettingSource::Env);

        // CLI перекрывает и env, и config.
        let env = |key: &str| match key {
            "FLIBUSTA_BASE_URL" => Some("https://env-mirror".to_string()),
            "FLIBUSTA_PROXY" => Some("http://env-proxy:3128".to_string()),
            "FLIBUSTA_LIBRARY" => Some("/env/Books".to_string()),
            _ => None,
        };
        let cfg = Config::from_options_with_env_home_and_config(
            None,
            Some(PathBuf::from("/cli/Books")),
            Some("https://cli-mirror"),
            Some("http://cli-proxy:3128"),
            env,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://cli-mirror");
        assert_eq!(cfg.proxy.as_deref(), Some("http://cli-proxy:3128"));
        assert_eq!(cfg.library, Path::new("/cli/Books"));
        assert_eq!(cfg.sources.base_url, SettingSource::Cli);
        assert_eq!(cfg.sources.proxy, SettingSource::Cli);
        assert_eq!(cfg.sources.library, SettingSource::Cli);
    }

    #[test]
    fn config_file_validation_reports_path_and_hides_proxy_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(dir.path(), "proxy = \"ftp://user:SUPERSECRET@bad:21\"\n");
        let error = Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            |_: &str| None,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("proxy"), "{error}");
        assert!(!error.contains("SUPERSECRET"), "{error}");

        let path = write_config(dir.path(), "base_url = \"not a url\"\n");
        let error = Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            |_: &str| None,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("base_url"), "{error}");

        let path = write_config(dir.path(), "library = \"\"\n");
        assert!(Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            |_: &str| None,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .is_err());
    }

    #[test]
    fn loopback_base_disables_config_proxy_and_cred_explicit_is_tracked() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "base_url = \"http://127.0.0.1:8080\"\nproxy = \"http://proxy:3128\"\n",
        );
        let cfg = Config::from_options_with_env_home_and_config(
            Some(dir.path().join("explicit.cred")),
            None,
            None,
            None,
            |_: &str| None,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .unwrap();
        assert!(cfg.cred_explicit);
        assert_eq!(cfg.proxy, None);
        assert_eq!(cfg.base_url, "http://127.0.0.1:8080");
    }

    #[test]
    fn parse_creds_preserves_leading_and_trailing_password_spaces() {
        let text = "FLIBUSTA_USER=alice\nFLIBUSTA_PASS= secret \n";
        assert_eq!(
            parse_creds(text),
            Some(("alice".to_string(), " secret ".to_string()))
        );
        let text_crlf = "FLIBUSTA_USER=alice\r\nFLIBUSTA_PASS=  pw with spaces  \r\n";
        assert_eq!(
            parse_creds(text_crlf),
            Some(("alice".to_string(), "  pw with spaces  ".to_string()))
        );
        assert_eq!(
            parse_creds("FLIBUSTA_USER=alice\nFLIBUSTA_PASS=a=b \n"),
            Some(("alice".to_string(), "a=b ".to_string()))
        );
    }

    #[test]
    fn config_file_with_utf8_bom_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "\u{feff}base_url = \"https://bom-mirror.example/\"\nlibrary = \"/bom/Books\"\n",
        );
        let cfg = Config::from_options_with_env_home_and_config(
            None,
            None,
            None,
            None,
            |_: &str| None,
            Some(dir.path().to_path_buf()),
            Some(&path),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://bom-mirror.example");
        assert_eq!(cfg.library, Path::new("/bom/Books"));
    }

    #[test]
    fn library_dir_configured_ignores_invalid_network_keys_and_accepts_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_config(
            dir.path(),
            "\u{feff}base_url = \"ftp://bad-mirror\"\nproxy = \"ftp://user:SECRET@bad:21\"\nlibrary = \"/cfg/Books\"\n",
        );
        let resolved =
            library_dir_configured_with(None, |_| None, Some(dir.path()), Some(&path)).unwrap();
        assert_eq!(resolved, Path::new("/cfg/Books"));

        // Отсутствие library в конфиге с битыми сетевыми ключами откатывается на ~/Books.
        let path_no_lib = write_config(
            dir.path(),
            "base_url = \"not-a-url\"\nproxy = \"not-a-proxy\"\n",
        );
        let resolved =
            library_dir_configured_with(None, |_| None, Some(dir.path()), Some(&path_no_lib))
                .unwrap();
        assert_eq!(resolved, dir.path().join("Books"));

        // Невалидный сам library всё ещё возвращается как ошибка.
        let path_bad_lib = write_config(dir.path(), "library = \"  \"\n");
        assert!(
            library_dir_configured_with(None, |_| None, Some(dir.path()), Some(&path_bad_lib))
                .is_err()
        );

        // Невалидный TOML всё ещё возвращается как ошибка, без утечки секрета.
        let path_bad_toml = write_config(dir.path(), "proxy = \"SUPERSECRET\n");
        let err =
            library_dir_configured_with(None, |_| None, Some(dir.path()), Some(&path_bad_toml))
                .unwrap_err()
                .to_string();
        assert!(!err.contains("SUPERSECRET"), "{err}");
    }

    #[test]
    fn load_creds_with_events_keeps_existing_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds");
        std::fs::write(&path, "FLIBUSTA_USER=alice\nFLIBUSTA_PASS= secret \n").unwrap();
        #[cfg(unix)]
        let (sink, mut rx) = crate::events::ChannelEventSink::channel(4);
        #[cfg(not(unix))]
        let (sink, _rx) = crate::events::ChannelEventSink::channel(4);
        let pair = load_creds_with_events(&path, Some(&sink)).unwrap();
        assert_eq!(pair, ("alice".to_string(), " secret ".to_string()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let _ = load_creds_with_events(&path, Some(&sink)).unwrap();
            assert!(matches!(
                rx.try_recv(),
                Some(crate::events::RunEvent::Warning { .. })
            ));
        }
    }
}
