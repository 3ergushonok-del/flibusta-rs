//! Несекретная пользовательская конфигурация `config.toml`.
//!
//! Путь по умолчанию — `ProjectDirs("ru", "3ergushonok", "flibusta-rs")/config.toml`
//! (`~/.config/flibusta-rs/config.toml` на Linux). Переменная `FLIBUSTA_CONFIG`
//! позволяет указать другой файл (удобно для тестов и переносимых установок).
//! Пароль здесь не хранится; файл всё равно создаётся атомарно с правами `0600`
//! на Unix, потому что URL прокси может содержать логин и пароль.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::config::{self, ConfigError};

pub const CONFIG_ENV: &str = "FLIBUSTA_CONFIG";

/// Содержимое `config.toml`: только несекретные (или не более чем прокси)
/// настройки. Учётные данные Флибусты сюда не попадают.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
}

/// Путь из `FLIBUSTA_CONFIG` (если задан непустым), без обращения к ProjectDirs.
pub fn explicit_config_path<E: Fn(&str) -> Option<String> + ?Sized>(env: &E) -> Option<PathBuf> {
    env(CONFIG_ENV)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from)
}

/// Путь конфигурации по умолчанию через `ProjectDirs`.
pub fn default_config_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("ru", "3ergushonok", "flibusta-rs")
        .map(|dirs| dirs.config_dir().join("config.toml"))
}

/// `FLIBUSTA_CONFIG` или путь ProjectDirs (если платформа его даёт).
pub fn config_path<E: Fn(&str) -> Option<String> + ?Sized>(env: &E) -> Option<PathBuf> {
    explicit_config_path(env).or_else(default_config_path)
}

/// Читает `config.toml`. Отсутствующий файл — не ошибка (`Ok(None)`), но
/// ошибки чтения/валидации содержат путь и никогда не повторяют значения
/// (в прокси может быть пароль).
pub fn load_file_config(path: &Path) -> Result<Option<FileConfig>, ConfigError> {
    let path_text = path.display().to_string();
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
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
            source: io::Error::new(io::ErrorKind::InvalidInput, "ожидался файл, а не каталог"),
        });
    }
    let text = fs::read_to_string(path).map_err(|source| ConfigError::ConfigIo {
        path: path_text.clone(),
        source,
    })?;
    parse_file_config(path, &text).map(Some)
}

/// Разбирает TOML вручную через `toml::Table`, чтобы сообщения об ошибках
/// не печатали исходные строки (там может быть прокси с паролем).
pub fn parse_file_config(path: &Path, text: &str) -> Result<FileConfig, ConfigError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let path_text = path.display().to_string();
    let table: toml::Table = toml::from_str(text).map_err(|error| {
        let (line, column) = line_column(text, error.span());
        ConfigError::ConfigParse {
            path: path_text.clone(),
            message: format!(
                "некорректный TOML (строка {line}, столбец {column}): {}",
                error.message()
            ),
        }
    })?;
    let mut config = FileConfig::default();
    for (key, value) in &table {
        let reason = match key.as_str() {
            "base_url" => {
                let raw = expect_string(&path_text, key, value)?;
                config::normalize_base_url(&raw).map_err(|error| ConfigError::ConfigValue {
                    path: path_text.clone(),
                    key: key.clone(),
                    reason: error.to_string(),
                })?;
                config.base_url = Some(raw);
                continue;
            }
            "proxy" => {
                let raw = expect_string(&path_text, key, value)?;
                config::normalize_proxy_url(&raw).map_err(|_| ConfigError::ConfigValue {
                    path: path_text.clone(),
                    key: key.clone(),
                    reason: "нужен URL http/https/socks5/socks5h с хостом".to_string(),
                })?;
                config.proxy = Some(raw);
                continue;
            }
            "library" => {
                let raw = expect_string(&path_text, key, value)?;
                if raw.trim().is_empty() {
                    return Err(ConfigError::ConfigValue {
                        path: path_text.clone(),
                        key: key.clone(),
                        reason: "путь библиотеки не должен быть пустым".to_string(),
                    });
                }
                if raw.contains('\0') {
                    return Err(ConfigError::ConfigValue {
                        path: path_text.clone(),
                        key: key.clone(),
                        reason: "путь библиотеки содержит NUL".to_string(),
                    });
                }
                config.library = Some(raw);
                continue;
            }
            _ => "неизвестный ключ конфигурации (допустимы base_url, proxy, library)".to_string(),
        };
        return Err(ConfigError::ConfigValue {
            path: path_text.clone(),
            key: key.clone(),
            reason,
        });
    }
    Ok(config)
}

fn expect_string(path: &str, key: &str, value: &toml::Value) -> Result<String, ConfigError> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ConfigError::ConfigValue {
            path: path.to_string(),
            key: key.to_string(),
            reason: "ожидается строка".to_string(),
        })
}

fn line_column(text: &str, span: Option<std::ops::Range<usize>>) -> (usize, usize) {
    let mut start = span.map(|range| range.start.min(text.len())).unwrap_or(0);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let prefix = &text[..start];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .map(|tail| tail.chars().count() + 1)
        .unwrap_or(1);
    (line, column)
}

/// Атомарно сохраняет `config.toml` (tempfile в том же каталоге + rename) с
/// правами `0600` на Unix. Родительский каталог создаётся при необходимости.
pub fn save_file_config(path: &Path, config: &FileConfig) -> Result<(), ConfigError> {
    let text = toml::to_string_pretty(config).map_err(|_| ConfigError::ConfigWrite {
        path: path.display().to_string(),
        reason: "не удалось сериализовать TOML".to_string(),
    })?;
    let mut bytes = text.into_bytes();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    write_atomic_private(path, &bytes).map_err(|source| ConfigError::ConfigWriteIo {
        path: path.display().to_string(),
        source,
    })
}

/// Общая атомарная запись приватного файла (`0600` на Unix).
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".flibusta-rs.")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_raw(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn missing_file_is_none_and_invalid_toml_is_clear() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_file_config(&dir.path().join("missing.toml"))
            .unwrap()
            .is_none());
        let path = write_raw(dir.path(), "base_url = \"https://flibusta.is\"\nproxy = [");
        let error = load_file_config(&path).unwrap_err().to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("строка"), "{error}");
    }

    #[test]
    fn parses_and_round_trips_toml_without_secret_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let config = FileConfig {
            base_url: Some("https://flibusta.su".into()),
            proxy: Some("socks5://127.0.0.1:1080".into()),
            library: Some("/home/user/Books".into()),
        };
        save_file_config(&path, &config).unwrap();
        let loaded = load_file_config(&path).unwrap().unwrap();
        assert_eq!(loaded, config);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("base_url"));
        assert!(!text.contains("password"));
        assert!(!text.contains("FLIBUSTA_PASS"));
    }

    #[test]
    fn rejects_bad_values_and_unknown_keys_without_echoing_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let bad_proxy = write_raw(dir.path(), "proxy = \"ftp://user:SUPERSECRET@host:21\"\n");
        let error = load_file_config(&bad_proxy).unwrap_err().to_string();
        assert!(error.contains("proxy"), "{error}");
        assert!(!error.contains("SUPERSECRET"), "{error}");
        assert!(!error.contains("user"), "{error}");

        let bad_url = write_raw(dir.path(), "base_url = \"not-a-url\"\n");
        let error = load_file_config(&bad_url).unwrap_err().to_string();
        assert!(error.contains("base_url"), "{error}");

        let empty_library = write_raw(dir.path(), "library = \"  \"\n");
        assert!(load_file_config(&empty_library).is_err());

        let unknown = write_raw(dir.path(), "password = \"SECRET\"\n");
        let error = load_file_config(&unknown).unwrap_err().to_string();
        assert!(error.contains("password"), "{error}");
        assert!(!error.contains("SECRET"), "{error}");

        let wrong_type = write_raw(dir.path(), "library = 42\n");
        let error = load_file_config(&wrong_type).unwrap_err().to_string();
        assert!(error.contains("library"), "{error}");
        assert!(!error.contains("42"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn saved_config_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save_file_config(
            &path,
            &FileConfig {
                base_url: Some("https://flibusta.is".into()),
                proxy: None,
                library: None,
            },
        )
        .unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn config_path_prefers_env_override() {
        let env = |key: &str| (key == CONFIG_ENV).then(|| "/tmp/custom-flibusta.toml".to_string());
        assert_eq!(
            config_path(&env),
            Some(PathBuf::from("/tmp/custom-flibusta.toml"))
        );
        assert_eq!(explicit_config_path(&|_: &str| Some("  ".into())), None);
    }

    #[test]
    fn readme_config_example_matches_schema() {
        // На Windows git может отдать CRLF; пример ищем в нормализованном тексте.
        let readme = include_str!("../README.md").replace("\r\n", "\n");
        let readme = readme.as_str();
        let start = readme
            .find("```toml\n")
            .expect("в README должен быть пример config.toml в блоке ```toml");
        let rest = &readme[start + "```toml\n".len()..];
        let end = rest.find("\n```").expect("закрывающий ```");
        let example = &rest[..end];
        let parsed: toml::Table = toml::from_str(example).unwrap();
        let keys: Vec<&str> = parsed.keys().map(String::as_str).collect();
        for key in &keys {
            assert!(
                matches!(*key, "base_url" | "proxy" | "library"),
                "неизвестный ключ в примере README: {key}"
            );
        }
        assert!(keys.contains(&"base_url"));
        let config = parse_file_config(Path::new("README.md"), example).unwrap();
        assert!(config.base_url.is_some());
    }

    #[test]
    fn parse_file_config_strips_utf8_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_raw(
            dir.path(),
            "\u{feff}base_url = \"https://flibusta.is\"\nlibrary = \"/tmp/Books\"\n",
        );
        let config = load_file_config(&path).unwrap().unwrap();
        assert_eq!(config.base_url.as_deref(), Some("https://flibusta.is"));
        assert_eq!(config.library.as_deref(), Some("/tmp/Books"));
    }
}
