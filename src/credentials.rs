//! Хранилище учётных данных Флибусты.
//!
//! Приоритет чтения: явный `--cred <FILE>` > системное хранилище (keyring) >
//! легаси-файл `~/.flibusta.cred`. Значение в keyring — JSON
//! `{ "username": "...", "password": "..." }` под сервисом `flibusta-rs`.
//! Пароли и содержимое cred-файлов никогда не попадают в сообщения об ошибках.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{
    config,
    errors::{classify_io_error, error_hint, ErrorCode},
    events::{EventSink, RunEvent},
    settings::write_atomic_private,
};

fn emit_warning(
    events: Option<&dyn EventSink>,
    code: ErrorCode,
    message: String,
    hint: Option<String>,
) {
    if let Some(sink) = events {
        sink.emit(RunEvent::Warning {
            code,
            message,
            hint,
        });
    } else {
        eprintln!("предупреждение: {message}");
    }
}

pub const KEYRING_SERVICE: &str = "flibusta-rs";
pub const KEYRING_ACCOUNT: &str = "default";

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("файл с учётными данными не найден: {0}")]
    Missing(String),
    #[error("в файле {0} нет FLIBUSTA_USER или FLIBUSTA_PASS")]
    Incomplete(String),
    #[error("не удалось прочитать {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("не удалось записать файл учётных данных {path}: {source}")]
    WriteIo {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("логин и пароль должны быть непустыми и без управляющих символов")]
    InvalidValue,
    #[error("системное хранилище учётных данных недоступно: {0}")]
    KeyringUnavailable(String),
    #[error("не удалось сохранить учётные данные в системном хранилище: {0}")]
    KeyringWrite(String),
    #[error("не удалось удалить учётные данные из системного хранилища: {0}")]
    KeyringDelete(String),
    #[error("некорректный формат записи в системном хранилище")]
    KeyringFormat,
}

impl CredentialError {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing(_))
    }

    pub fn is_keyring_failure(&self) -> bool {
        matches!(
            self,
            Self::KeyringUnavailable(_) | Self::KeyringWrite(_) | Self::KeyringDelete(_)
        )
    }

    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::Missing(_) => ErrorCode::CredentialsMissing,
            Self::Incomplete(_) | Self::InvalidValue => ErrorCode::ConfigInvalid,
            Self::KeyringUnavailable(_) | Self::KeyringWrite(_) | Self::KeyringDelete(_) => {
                ErrorCode::KeyringUnavailable
            }
            Self::KeyringFormat => ErrorCode::KeyringFormat,
            Self::Io { source, .. } | Self::WriteIo { source, .. } => {
                classify_io_error(source).to_error_code()
            }
        }
    }
}

/// Предупреждение о деградации источника учётных данных (например, fallback с keyring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialWarning {
    pub code: ErrorCode,
    pub message: String,
    pub hint: Option<String>,
}

impl CredentialWarning {
    fn from_keyring_error(error: &CredentialError) -> Self {
        let code = error.error_code();
        Self {
            code,
            message: format!("{error}; использован запасной файл учётных данных"),
            hint: error_hint(code).map(str::to_string),
        }
    }
}

impl fmt::Display for CredentialWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Откуда взяты эффективные учётные данные.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    ExplicitFile(PathBuf),
    Keyring,
    LegacyFile(PathBuf),
}

impl CredentialSource {
    /// Короткая машиночитаемая метка (`doctor --json`).
    pub fn label(&self) -> String {
        match self {
            Self::ExplicitFile(path) => format!("--cred {}", path.display()),
            Self::Keyring => "keyring".to_string(),
            Self::LegacyFile(path) => format!("legacy {}", path.display()),
        }
    }

    /// Человекочитаемое описание без секретов.
    pub fn description(&self) -> String {
        match self {
            Self::ExplicitFile(path) => format!("файл --cred {}", path.display()),
            Self::Keyring => "системное хранилище (keyring)".to_string(),
            Self::LegacyFile(path) => format!("файл {}", path.display()),
        }
    }
}

pub trait CredentialStore: Send + Sync {
    /// `Ok(None)` — записи нет; `Err` — хранилище недоступно или данные битые.
    fn load(&self) -> Result<Option<(String, String)>, CredentialError>;
    fn save(&self, username: &str, password: &str) -> Result<(), CredentialError>;
    fn delete(&self) -> Result<(), CredentialError>;
}

/// Учётные данные в защищённом контейнере: пароль зануляется при drop и скрыт в `Debug`.
pub struct Credentials {
    username: String,
    password: Zeroizing<String>,
}

impl Credentials {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: Zeroizing::new(password.into()),
        }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn password_zeroizing(&self) -> &Zeroizing<String> {
        &self.password
    }

    pub fn pair(&self) -> (String, String) {
        (self.username.clone(), (*self.password).clone())
    }

    pub fn into_parts(self) -> (String, Zeroizing<String>) {
        (self.username, self.password)
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// Учётные данные, успешно прочитанные из выбранного источника.
///
/// Пароль хранится в `Zeroizing<String>`, а `Debug` маскирует его как `"[REDACTED]"`.
pub struct LoadedCredentials {
    username: String,
    password: Zeroizing<String>,
    pub source: CredentialSource,
    pub warnings: Vec<CredentialWarning>,
}

impl fmt::Debug for LoadedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedCredentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("source", &self.source)
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl LoadedCredentials {
    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn password_zeroizing(&self) -> &Zeroizing<String> {
        &self.password
    }

    pub fn credentials(&self) -> Credentials {
        Credentials {
            username: self.username.clone(),
            password: self.password.clone(),
        }
    }

    pub fn pair(&self) -> (String, String) {
        (self.username.clone(), (*self.password).clone())
    }

    pub fn into_pair(self) -> (String, String) {
        (self.username, (*self.password).clone())
    }

    pub fn warnings(&self) -> &[CredentialWarning] {
        &self.warnings
    }

    pub fn keyring_warning(&self) -> Option<&CredentialWarning> {
        self.warnings.first()
    }
}

pub fn validate_credential_parts(username: &str, password: &str) -> Result<(), CredentialError> {
    let valid = |value: &str| {
        !value.is_empty()
            && !value
                .chars()
                .any(|ch| ch == '\n' || ch == '\r' || ch == '\0')
    };
    if valid(username) && valid(password) {
        Ok(())
    } else {
        Err(CredentialError::InvalidValue)
    }
}

/// Легаси-файл `KEY=value` (`FLIBUSTA_USER` / `FLIBUSTA_PASS`).
#[derive(Debug, Clone)]
pub struct FileStore {
    path: PathBuf,
}

impl FileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_with_events(
        &self,
        events: Option<&dyn EventSink>,
    ) -> Result<Option<(String, String)>, CredentialError> {
        if self.path.as_os_str().is_empty() {
            return Err(CredentialError::Missing(
                "~/.flibusta.cred (домашняя директория не определена)".to_string(),
            ));
        }
        let path_text = self.path.display().to_string();
        let meta = match fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(CredentialError::Io {
                    path: path_text,
                    source,
                })
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                emit_warning(
                    events,
                    ErrorCode::PermissionDenied,
                    format!(
                        "{} доступен другим пользователям; рекомендуется chmod 600",
                        self.path.display()
                    ),
                    Some("выполните chmod 600 на файле учётных данных".to_string()),
                );
            }
        }
        #[cfg(not(unix))]
        let _ = (meta, events);
        let text = fs::read_to_string(&self.path).map_err(|source| CredentialError::Io {
            path: path_text.clone(),
            source,
        })?;
        config::parse_creds(&text)
            .map(Some)
            .ok_or(CredentialError::Incomplete(path_text))
    }
}

impl CredentialStore for FileStore {
    fn load(&self) -> Result<Option<(String, String)>, CredentialError> {
        self.load_with_events(None)
    }

    fn save(&self, username: &str, password: &str) -> Result<(), CredentialError> {
        validate_credential_parts(username, password)?;
        if self.path.as_os_str().is_empty() {
            return Err(CredentialError::InvalidValue);
        }
        let mut text = String::new();
        text.push_str("FLIBUSTA_USER=");
        text.push_str(username);
        text.push_str("\nFLIBUSTA_PASS=");
        text.push_str(password);
        text.push('\n');
        write_atomic_private(&self.path, text.as_bytes()).map_err(|source| {
            CredentialError::WriteIo {
                path: self.path.display().to_string(),
                source,
            }
        })
    }

    fn delete(&self) -> Result<(), CredentialError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(CredentialError::WriteIo {
                path: self.path.display().to_string(),
                source,
            }),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct KeyringPayload {
    username: String,
    password: String,
}

/// Системное хранилище: Keychain / Windows Credential Manager / Secret Service.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl KeyringStore {
    pub fn new() -> Self {
        Self
    }

    fn entry() -> Result<keyring::Entry, CredentialError> {
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .map_err(|error| CredentialError::KeyringUnavailable(error.to_string()))
    }
}

impl CredentialStore for KeyringStore {
    fn load(&self) -> Result<Option<(String, String)>, CredentialError> {
        let entry = Self::entry()?;
        let raw = match entry.get_password() {
            Ok(raw) => Zeroizing::new(raw),
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(CredentialError::KeyringUnavailable(error.to_string())),
        };
        let payload: KeyringPayload =
            serde_json::from_str(&raw).map_err(|_| CredentialError::KeyringFormat)?;
        let password = Zeroizing::new(payload.password);
        validate_credential_parts(&payload.username, &password)
            .map_err(|_| CredentialError::KeyringFormat)?;
        Ok(Some((payload.username, (*password).clone())))
    }

    fn save(&self, username: &str, password: &str) -> Result<(), CredentialError> {
        validate_credential_parts(username, password)?;
        let entry = Self::entry()?;
        let payload = KeyringPayload {
            username: username.to_string(),
            password: password.to_string(),
        };
        let raw = serde_json::to_string(&payload).map_err(|_| CredentialError::KeyringFormat)?;
        entry
            .set_password(&raw)
            .map_err(|error| CredentialError::KeyringWrite(error.to_string()))
    }

    fn delete(&self) -> Result<(), CredentialError> {
        let entry = Self::entry()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(CredentialError::KeyringDelete(error.to_string())),
        }
    }
}

#[derive(Default)]
struct MemoryState {
    value: Option<(String, String)>,
    unavailable: bool,
    fail_load: bool,
    fail_save: bool,
    saves: usize,
}

/// In-memory хранилище для unit-тестов без зависимости от системного keyring.
#[derive(Default)]
pub struct MemoryStore {
    state: Mutex<MemoryState>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_credentials(username: &str, password: &str) -> Self {
        let store = Self::default();
        store.state.lock().unwrap().value = Some((username.to_string(), password.to_string()));
        store
    }

    pub fn unavailable() -> Self {
        let store = Self::default();
        store.state.lock().unwrap().unavailable = true;
        store
    }

    pub fn fail_load(self) -> Self {
        self.state.lock().unwrap().fail_load = true;
        self
    }

    pub fn fail_save(self) -> Self {
        self.state.lock().unwrap().fail_save = true;
        self
    }

    pub fn saves(&self) -> usize {
        self.state.lock().unwrap().saves
    }

    pub fn saved(&self) -> Option<(String, String)> {
        self.state.lock().unwrap().value.clone()
    }
}

impl CredentialStore for MemoryStore {
    fn load(&self) -> Result<Option<(String, String)>, CredentialError> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.unavailable {
            return Err(CredentialError::KeyringUnavailable("mock".into()));
        }
        if state.fail_load {
            return Err(CredentialError::KeyringFormat);
        }
        Ok(state.value.clone())
    }

    fn save(&self, username: &str, password: &str) -> Result<(), CredentialError> {
        validate_credential_parts(username, password)?;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.unavailable {
            return Err(CredentialError::KeyringUnavailable("mock".into()));
        }
        if state.fail_save {
            return Err(CredentialError::KeyringWrite("mock".into()));
        }
        state.value = Some((username.to_string(), password.to_string()));
        state.saves += 1;
        Ok(())
    }

    fn delete(&self) -> Result<(), CredentialError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.unavailable {
            return Err(CredentialError::KeyringUnavailable("mock".into()));
        }
        state.value = None;
        Ok(())
    }
}

/// Читает учётные данные по приоритету `--cred` > keyring > легаси-файл.
///
/// Сбои keyring не проглатываются: при наличии легаси-файла возвращается
/// предупреждение в `LoadedCredentials::warnings`, а при отсутствии файла —
/// сама ошибка keyring (с подсказкой про `--credential-store file`).
pub fn load_credentials(
    explicit: Option<&Path>,
    legacy: &Path,
    keyring: &dyn CredentialStore,
) -> Result<LoadedCredentials, CredentialError> {
    load_credentials_with_events(explicit, legacy, keyring, None)
}

/// Вариант [`load_credentials`] с маршрутизацией предупреждений через [`EventSink`].
pub fn load_credentials_with_events(
    explicit: Option<&Path>,
    legacy: &Path,
    keyring: &dyn CredentialStore,
    events: Option<&dyn EventSink>,
) -> Result<LoadedCredentials, CredentialError> {
    if let Some(path) = explicit {
        let store = FileStore::new(path);
        return match store.load_with_events(events)? {
            Some((username, password)) => Ok(LoadedCredentials {
                username,
                password: Zeroizing::new(password),
                source: CredentialSource::ExplicitFile(path.to_path_buf()),
                warnings: Vec::new(),
            }),
            None => Err(CredentialError::Missing(path.display().to_string())),
        };
    }
    let keyring_error = match keyring.load() {
        Ok(Some((username, password))) => {
            return Ok(LoadedCredentials {
                username,
                password: Zeroizing::new(password),
                source: CredentialSource::Keyring,
                warnings: Vec::new(),
            });
        }
        Ok(None) => None,
        Err(error) => Some(error),
    };
    let legacy_store = FileStore::new(legacy);
    match legacy_store.load_with_events(events) {
        Ok(Some((username, password))) => {
            let mut warnings = Vec::new();
            if let Some(error) = keyring_error {
                let warning = CredentialWarning::from_keyring_error(&error);
                emit_warning(
                    events,
                    warning.code,
                    warning.message.clone(),
                    warning.hint.clone(),
                );
                warnings.push(warning);
            }
            Ok(LoadedCredentials {
                username,
                password: Zeroizing::new(password),
                source: CredentialSource::LegacyFile(legacy.to_path_buf()),
                warnings,
            })
        }
        Ok(None) => {
            if let Some(error) = keyring_error {
                return Err(error);
            }
            if legacy.as_os_str().is_empty() {
                Err(CredentialError::Missing(
                    "~/.flibusta.cred (домашняя директория не определена)".to_string(),
                ))
            } else {
                Err(CredentialError::Missing(legacy.display().to_string()))
            }
        }
        Err(legacy_error) => {
            if let Some(error) = keyring_error {
                let code = error.error_code();
                emit_warning(
                    events,
                    code,
                    error.to_string(),
                    error_hint(code).map(str::to_string),
                );
            }
            Err(legacy_error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_file(dir: &Path, user: &str, pass: &str) -> PathBuf {
        let path = dir.join("legacy.cred");
        FileStore::new(&path).save(user, pass).unwrap();
        path
    }

    #[test]
    fn explicit_cred_wins_over_keyring_and_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = legacy_file(dir.path(), "legacy-user", "legacy-pass");
        let explicit = dir.path().join("explicit.cred");
        FileStore::new(&explicit)
            .save("explicit-user", "explicit-pass")
            .unwrap();
        let keyring = MemoryStore::with_credentials("keyring-user", "keyring-pass");
        let loaded = load_credentials(Some(&explicit), &legacy, &keyring).unwrap();
        assert_eq!(
            loaded.pair(),
            ("explicit-user".into(), "explicit-pass".into())
        );
        assert_eq!(loaded.source, CredentialSource::ExplicitFile(explicit));
    }

    #[test]
    fn keyring_wins_over_legacy_and_legacy_still_works_when_keyring_empty() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = legacy_file(dir.path(), "legacy-user", "legacy-pass");
        let keyring = MemoryStore::with_credentials("keyring-user", "keyring-pass");
        let loaded = load_credentials(None, &legacy, &keyring).unwrap();
        assert_eq!(
            loaded.pair(),
            ("keyring-user".into(), "keyring-pass".into())
        );
        assert_eq!(loaded.source, CredentialSource::Keyring);

        // Нет записи в keyring — читается привычный файл.
        let empty_keyring = MemoryStore::new();
        let loaded = load_credentials(None, &legacy, &empty_keyring).unwrap();
        assert_eq!(loaded.pair(), ("legacy-user".into(), "legacy-pass".into()));
        assert_eq!(loaded.source, CredentialSource::LegacyFile(legacy));
    }

    #[test]
    fn unavailable_keyring_falls_back_to_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = legacy_file(dir.path(), "legacy-user", "legacy-pass");
        let keyring = MemoryStore::unavailable();
        let loaded = load_credentials(None, &legacy, &keyring).unwrap();
        assert_eq!(loaded.username(), "legacy-user");
        assert_eq!(loaded.source, CredentialSource::LegacyFile(legacy));
        assert_eq!(loaded.warnings().len(), 1);
        assert_eq!(loaded.warnings()[0].code, ErrorCode::KeyringUnavailable);
    }

    #[test]
    fn keyring_unavailable_without_legacy_returns_keyring_error() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("missing.cred");
        let err = load_credentials(None, &legacy, &MemoryStore::unavailable())
            .err()
            .unwrap();
        assert!(matches!(err, CredentialError::KeyringUnavailable(_)));
        assert_eq!(err.error_code(), ErrorCode::KeyringUnavailable);
        let hint = error_hint(err.error_code()).unwrap();
        assert!(hint.contains("--credential-store file"), "{hint}");
    }

    #[test]
    fn keyring_format_error_surfaces_with_and_without_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.cred");
        let err = load_credentials(None, &missing, &MemoryStore::new().fail_load())
            .err()
            .unwrap();
        assert!(matches!(err, CredentialError::KeyringFormat));
        assert_eq!(err.error_code(), ErrorCode::KeyringFormat);

        let legacy = legacy_file(dir.path(), "legacy-user", "legacy-pass");
        let loaded = load_credentials(None, &legacy, &MemoryStore::new().fail_load()).unwrap();
        assert_eq!(loaded.source, CredentialSource::LegacyFile(legacy));
        assert_eq!(loaded.warnings().len(), 1);
        assert_eq!(loaded.warnings()[0].code, ErrorCode::KeyringFormat);
    }

    #[test]
    fn debug_formatting_redacts_passwords() {
        let creds = Credentials::new("alice", "TOP_SECRET_123");
        let debug_creds = format!("{creds:?}");
        assert!(debug_creds.contains("alice"), "{debug_creds}");
        assert!(debug_creds.contains("[REDACTED]"), "{debug_creds}");
        assert!(!debug_creds.contains("TOP_SECRET_123"), "{debug_creds}");

        let loaded = LoadedCredentials {
            username: "bob".into(),
            password: Zeroizing::new("ANOTHER_SECRET".into()),
            source: CredentialSource::Keyring,
            warnings: Vec::new(),
        };
        let debug_loaded = format!("{loaded:?}");
        assert!(debug_loaded.contains("bob"), "{debug_loaded}");
        assert!(debug_loaded.contains("[REDACTED]"), "{debug_loaded}");
        assert!(!debug_loaded.contains("ANOTHER_SECRET"), "{debug_loaded}");
    }

    #[test]
    fn load_credentials_with_events_emits_warning_to_sink() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = legacy_file(dir.path(), "legacy-user", "legacy-pass");
        let (sink, mut rx) = crate::events::ChannelEventSink::channel(8);
        let loaded =
            load_credentials_with_events(None, &legacy, &MemoryStore::unavailable(), Some(&sink))
                .unwrap();
        assert_eq!(loaded.source, CredentialSource::LegacyFile(legacy));
        let event = rx.try_recv().expect("expected warning event");
        match event {
            RunEvent::Warning { code, message, .. } => {
                assert_eq!(code, ErrorCode::KeyringUnavailable);
                assert!(message.contains("запасной файл"), "{message}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn missing_legacy_file_reports_path_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("missing.cred");
        let err = load_credentials(None, &legacy, &MemoryStore::new())
            .err()
            .unwrap();
        assert!(err.is_missing());
        assert!(err.to_string().contains("missing.cred"), "{err}");
        assert!(!err.to_string().contains("pass"));

        let err = load_credentials(
            Some(&legacy),
            &dir.path().join("other.cred"),
            &MemoryStore::unavailable(),
        )
        .err()
        .unwrap();
        assert!(matches!(err, CredentialError::Missing(_)));
    }

    #[test]
    fn incomplete_legacy_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("bad.cred");
        fs::write(&legacy, "FLIBUSTA_USER=only-user\n").unwrap();
        let err = load_credentials(None, &legacy, &MemoryStore::new())
            .err()
            .unwrap();
        assert!(matches!(err, CredentialError::Incomplete(_)));
        assert!(!err.to_string().contains("only-user"));
    }

    #[cfg(unix)]
    #[test]
    fn file_store_saves_atomically_with_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(".flibusta.cred");
        let store = FileStore::new(&path);
        store.save("alice", "s3cret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            store.load().unwrap(),
            Some(("alice".to_string(), "s3cret".to_string()))
        );
        // Перезапись не оставляет временных файлов рядом.
        store.save("alice", "newpass").unwrap();
        assert_eq!(
            store.load().unwrap(),
            Some(("alice".to_string(), "newpass".to_string()))
        );
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
    }

    #[test]
    fn file_store_rejects_newlines_and_filename_is_not_in_error_secret() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("cred"));
        let err = store.save("user\nINJECT", "pass").unwrap_err();
        assert!(!err.to_string().contains("INJECT"));
        assert!(matches!(err, CredentialError::InvalidValue));
    }

    #[test]
    fn memory_store_records_saves_and_can_fail() {
        let store = MemoryStore::new();
        assert_eq!(store.load().unwrap(), None);
        store.save("u", "p").unwrap();
        assert_eq!(store.saves(), 1);
        assert_eq!(store.load().unwrap(), Some(("u".into(), "p".into())));
        store.delete().unwrap();
        assert_eq!(store.load().unwrap(), None);

        let failing = MemoryStore::new().fail_save();
        assert!(failing.save("u", "p").unwrap_err().is_keyring_failure());
        let failing = MemoryStore::new().fail_load();
        assert!(failing.load().is_err());
    }
}
