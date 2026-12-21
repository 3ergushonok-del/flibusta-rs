//! Чистое состояние TUI и reducer `AppState::apply(&mut self, event: RunEvent)`.
//!
//! Не содержит прямого I/O, поэтому легко тестируется юнит-тестами и через
//! `ratatui::backend::TestBackend`.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
};

use tokio::sync::oneshot;
use zeroize::Zeroizing;

use crate::{
    config,
    credentials::Credentials,
    errors::{error_hint, ErrorCategory, ErrorCode, ErrorDetail},
    events::{AuthFailureReason, BookPhase, RunEvent, RunPhase},
    report::{BookReport, QueryFailure, Status, Summary},
};

/// Максимальный размер кольцевого буфера лога событий.
pub const MAX_LOG_ENTRIES: usize = 2000;

/// Активная вкладка TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveTab {
    #[default]
    Queue,
    Log,
    Errors,
    Doctor,
    Settings,
}

impl ActiveTab {
    pub const ALL: [ActiveTab; 5] = [
        Self::Queue,
        Self::Log,
        Self::Errors,
        Self::Doctor,
        Self::Settings,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Queue => 0,
            Self::Log => 1,
            Self::Errors => 2,
            Self::Doctor => 3,
            Self::Settings => 4,
        }
    }

    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Queue),
            1 => Some(Self::Log),
            2 => Some(Self::Errors),
            3 => Some(Self::Doctor),
            4 => Some(Self::Settings),
            _ => None,
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Queue => "1 Очередь",
            Self::Log => "2 Лог",
            Self::Errors => "3 Ошибки",
            Self::Doctor => "4 Doctor",
            Self::Settings => "5 Настройки",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Queue => Self::Log,
            Self::Log => Self::Errors,
            Self::Errors => Self::Doctor,
            Self::Doctor => Self::Settings,
            Self::Settings => Self::Queue,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::Queue => Self::Settings,
            Self::Log => Self::Queue,
            Self::Errors => Self::Log,
            Self::Doctor => Self::Errors,
            Self::Settings => Self::Doctor,
        }
    }
}

/// Уровень записи в логе событий.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// Фильтр лога событий.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFilter {
    #[default]
    All,
    Warn,
    Error,
}

impl LogFilter {
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Warn => "Warn",
            Self::Error => "Error",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Warn,
            Self::Warn => Self::Error,
            Self::Error => Self::All,
        }
    }

    pub const fn matches(self, level: LogLevel) -> bool {
        match self {
            Self::All => true,
            Self::Warn => matches!(level, LogLevel::Warn | LogLevel::Error),
            Self::Error => matches!(level, LogLevel::Error),
        }
    }
}

/// Одна запись кольцевого лога (пароль и секреты сюда не попадают).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub level: LogLevel,
    pub code: Option<ErrorCode>,
    pub message: String,
    pub hint: Option<String>,
}

/// Строка таблицы очереди загрузок.
#[derive(Debug, Clone)]
pub struct BookRow {
    pub id: u64,
    pub title: String,
    pub author: Option<String>,
    pub phase: BookPhase,
    pub status: Option<Status>,
    pub received: u64,
    pub total_bytes: Option<u64>,
    pub attempts: u32,
    pub error: Option<String>,
    pub detail: Option<ErrorDetail>,
    pub path: Option<String>,
}

impl BookRow {
    fn from_id(id: u64) -> Self {
        Self {
            id,
            title: String::new(),
            author: None,
            phase: BookPhase::Queued,
            status: None,
            received: 0,
            total_bytes: None,
            attempts: 0,
            error: None,
            detail: None,
            path: None,
        }
    }

    pub fn progress_ratio(&self) -> f64 {
        match self.status {
            Some(Status::Ok | Status::Exists) => 1.0,
            _ => match self.total_bytes.filter(|size| *size > 0) {
                Some(total) => (self.received as f64 / total as f64).clamp(0.0, 1.0),
                None => 0.0,
            },
        }
    }
}

/// Строка вкладки «Ошибки».
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorRow {
    pub id: Option<u64>,
    pub query: Option<String>,
    pub message: String,
    pub code: Option<ErrorCode>,
    pub category: Option<ErrorCategory>,
    pub hint: Option<String>,
    pub retryable: bool,
    pub attempts: u32,
}

impl ErrorRow {
    fn from_book_report(report: &BookReport) -> Self {
        let code = report.detail.as_ref().map(|d| d.code);
        let category = report.detail.as_ref().map(|d| d.category);
        let hint = report.detail.as_ref().and_then(|d| {
            d.hint
                .clone()
                .or_else(|| error_hint(d.code).map(str::to_string))
        });
        let retryable = matches!(category, Some(ErrorCategory::Retryable))
            || matches!(
                report.error_kind,
                Some(crate::report::ErrorKind::Network | crate::report::ErrorKind::Cloudflare)
            );
        Self {
            id: Some(report.id),
            query: None,
            message: report
                .error
                .clone()
                .unwrap_or_else(|| "ошибка загрузки".to_string()),
            code,
            category,
            hint,
            retryable,
            attempts: report.attempts,
        }
    }

    fn from_query_failure(failure: &QueryFailure) -> Self {
        let code = failure.detail.as_ref().map(|d| d.code);
        let category = failure.detail.as_ref().map(|d| d.category);
        let hint = failure.detail.as_ref().and_then(|d| {
            d.hint
                .clone()
                .or_else(|| error_hint(d.code).map(str::to_string))
        });
        let retryable = matches!(category, Some(ErrorCategory::Retryable));
        Self {
            id: None,
            query: Some(failure.query.clone()),
            message: failure.error.clone(),
            code,
            category,
            hint,
            retryable,
            attempts: 0,
        }
    }
}

/// Строка проверки `doctor` для отображения в TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheckRow {
    pub id: String,
    pub status: String,
    pub summary: String,
    pub hint: Option<String>,
}

/// Задел под будущую таблицу статуса зеркал (`MirrorPool`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorStatusRow {
    pub url: String,
    pub status: String,
}

/// Owned-представление `DoctorReport`, разобранное из JSON-вывода `run_doctor_with`.
#[derive(Debug, Clone, Default)]
pub struct DoctorView {
    pub ok: bool,
    pub checks: Vec<DoctorCheckRow>,
    pub base_url: String,
    pub proxy: Option<String>,
    pub library: String,
    pub credential_source: String,
    pub mirrors: Vec<MirrorStatusRow>,
}

impl DoctorView {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| format!("ошибка разбора отчёта doctor: {e}"))?;
        let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let checks = value
            .get("checks")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .map(|item| DoctorCheckRow {
                        id: item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string(),
                        status: item
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("fail")
                            .to_string(),
                        summary: item
                            .get("summary")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        hint: item
                            .get("hint")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let cfg = value.get("config");
        let base_url = cfg
            .and_then(|c| c.get("base_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("—")
            .to_string();
        let proxy = cfg
            .and_then(|c| c.get("proxy"))
            .and_then(|v| v.as_str())
            .map(config::mask_proxy);
        let library = cfg
            .and_then(|c| c.get("library"))
            .and_then(|v| v.as_str())
            .unwrap_or("—")
            .to_string();
        let credential_source = cfg
            .and_then(|c| c.get("credential_source"))
            .and_then(|v| v.as_str())
            .unwrap_or("none")
            .to_string();
        let mirrors = if base_url == "—" {
            Vec::new()
        } else {
            let network_status = value
                .get("checks")
                .and_then(|v| v.as_array())
                .and_then(|items| {
                    items
                        .iter()
                        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some("network"))
                })
                .and_then(|c| c.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            vec![MirrorStatusRow {
                url: base_url.clone(),
                status: network_status,
            }]
        };
        Ok(Self {
            ok,
            checks,
            base_url,
            proxy,
            library,
            credential_source,
            mirrors,
        })
    }
}

/// Поле редактирования в форме настроек.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsField {
    #[default]
    BaseUrl,
    Proxy,
    Library,
}

impl SettingsField {
    pub const ALL: [SettingsField; 3] = [Self::BaseUrl, Self::Proxy, Self::Library];

    pub const fn next(self) -> Self {
        match self {
            Self::BaseUrl => Self::Proxy,
            Self::Proxy => Self::Library,
            Self::Library => Self::BaseUrl,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::BaseUrl => Self::Library,
            Self::Proxy => Self::BaseUrl,
            Self::Library => Self::Proxy,
        }
    }
}

/// Форма настроек (прокси отображается только в маскированном виде).
pub struct SettingsForm {
    pub base_url: String,
    pub proxy_masked: String,
    pub proxy_override: Option<Zeroizing<String>>,
    pub library: String,
    pub active_field: SettingsField,
    pub editing: bool,
    pub saving: bool,
    pub status: Option<String>,
}

impl fmt::Debug for SettingsForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsForm")
            .field("base_url", &self.base_url)
            .field("proxy_masked", &self.proxy_masked)
            .field(
                "proxy_override",
                &self.proxy_override.as_ref().map(|_| "[REDACTED]"),
            )
            .field("library", &self.library)
            .field("active_field", &self.active_field)
            .field("editing", &self.editing)
            .field("saving", &self.saving)
            .field("status", &self.status)
            .finish()
    }
}

impl SettingsForm {
    pub fn from_values(base_url: String, proxy: Option<&str>, library: String) -> Self {
        let proxy_masked = proxy
            .filter(|v| !v.trim().is_empty())
            .map(config::mask_proxy)
            .unwrap_or_else(|| "не задан".to_string());
        Self {
            base_url,
            proxy_masked,
            proxy_override: None,
            library,
            active_field: SettingsField::BaseUrl,
            editing: false,
            saving: false,
            status: None,
        }
    }

    /// Значение прокси для редактирования в текущем поле (вводится без эха/маской).
    pub fn effective_proxy_raw(&self) -> Option<String> {
        self.proxy_override.as_ref().map(|p| (**p).clone())
    }
}

/// Активное поле ввода в модальном окне авторизации.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthField {
    Username,
    #[default]
    Password,
    SaveToggle,
}

impl AuthField {
    pub const fn next(self) -> Self {
        match self {
            Self::Username => Self::Password,
            Self::Password => Self::SaveToggle,
            Self::SaveToggle => Self::Username,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::Username => Self::SaveToggle,
            Self::Password => Self::Username,
            Self::SaveToggle => Self::Password,
        }
    }
}

/// Состояние модального окна повторного ввода логина/пароля.
/// Пароль хранится строго в `Zeroizing<String>` и маскируется в `Debug`.
pub struct AuthModalState {
    pub reason: AuthFailureReason,
    pub username: String,
    pub password: Zeroizing<String>,
    pub attempt: u32,
    pub max_attempts: u32,
    pub save_credentials: bool,
    pub active_field: AuthField,
    pub reply: Option<oneshot::Sender<Option<Credentials>>>,
}

impl fmt::Debug for AuthModalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthModalState")
            .field("reason", &self.reason)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("attempt", &self.attempt)
            .field("max_attempts", &self.max_attempts)
            .field("save_credentials", &self.save_credentials)
            .field("active_field", &self.active_field)
            .finish()
    }
}

/// Модальное подтверждение сохранения учётных данных.
pub struct ConfirmModalState {
    pub target: String,
    pub reply: Option<oneshot::Sender<bool>>,
}

impl fmt::Debug for ConfirmModalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfirmModalState")
            .field("target", &self.target)
            .finish()
    }
}

/// Модальное состояние ввода запроса для запуска новой загрузки.
#[derive(Debug, Clone, Default)]
pub struct QueryModalState {
    pub input: String,
    pub error: Option<String>,
}

/// Разбирает строку запроса из TUI: несколько числовых ID через пробел
/// превращаются в отдельные запросы, любой другой текст — в один поисковый запрос.
pub fn parse_queries(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens
        .iter()
        .all(|token| !token.is_empty() && token.chars().all(|ch| ch.is_ascii_digit()))
        && tokens.iter().all(|token| token.parse::<u64>().is_ok())
    {
        tokens.into_iter().map(str::to_string).collect()
    } else {
        vec![trimmed.to_string()]
    }
}

/// Счётчики книг для заголовка очереди.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueCounts {
    pub total: usize,
    pub ok: usize,
    pub exists: usize,
    pub failed: usize,
    pub active: usize,
}

/// Главное owned-состояние TUI.
#[derive(Debug)]
pub struct AppState {
    pub active_tab: ActiveTab,
    pub phase: RunPhase,
    pub session_status: String,
    pub auth_source: Option<String>,
    pub books: Vec<BookRow>,
    book_positions: BTreeMap<u64, usize>,
    pub queue_selected: usize,
    pub logs: VecDeque<LogEntry>,
    pub log_filter: LogFilter,
    pub log_scroll: usize,
    pub errors: Vec<ErrorRow>,
    pub error_selected: usize,
    pub doctor_report: Option<DoctorView>,
    pub doctor_running: bool,
    pub doctor_error: Option<String>,
    pub settings: SettingsForm,
    pub auth_modal: Option<AuthModalState>,
    pub confirm_modal: Option<ConfirmModalState>,
    pub query_modal: Option<QueryModalState>,
    pub summary: Option<Summary>,
    pub cancelling: bool,
    pub running: bool,
    pub show_help: bool,
    pub last_status: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(SettingsForm::from_values(
            crate::config::DEFAULT_BASE_URL.to_string(),
            None,
            "Books".to_string(),
        ))
    }
}

impl AppState {
    pub fn new(settings: SettingsForm) -> Self {
        Self {
            active_tab: ActiveTab::Queue,
            phase: RunPhase::Config,
            session_status: "ожидание".to_string(),
            auth_source: None,
            books: Vec::new(),
            book_positions: BTreeMap::new(),
            queue_selected: 0,
            logs: VecDeque::new(),
            log_filter: LogFilter::All,
            log_scroll: 0,
            errors: Vec::new(),
            error_selected: 0,
            doctor_report: None,
            doctor_running: false,
            doctor_error: None,
            settings,
            auth_modal: None,
            confirm_modal: None,
            query_modal: None,
            summary: None,
            cancelling: false,
            running: false,
            show_help: false,
            last_status: None,
        }
    }

    /// Чистый reducer: обновляет состояние на основе одного [`RunEvent`].
    pub fn apply(&mut self, event: RunEvent) {
        match event {
            RunEvent::PhaseChanged(phase) => {
                self.phase = phase;
                if phase == RunPhase::Done {
                    self.running = false;
                }
                let label = match phase {
                    RunPhase::Config => "конфигурация",
                    RunPhase::Resolving => "поиск",
                    RunPhase::Auth => "авторизация",
                    RunPhase::CheckingExisting => "проверка библиотеки",
                    RunPhase::Downloading => "загрузка",
                    RunPhase::Done => "завершено",
                };
                self.push_log(LogLevel::Info, None, format!("фаза: {label}"), None);
            }
            RunEvent::QueryProgress { query, state } => match state {
                crate::events::QueryState::Resolving => {
                    self.push_log(
                        LogLevel::Info,
                        None,
                        format!("поиск по запросу «{query}»…"),
                        None,
                    );
                }
                crate::events::QueryState::Resolved { count } => {
                    self.push_log(
                        LogLevel::Info,
                        None,
                        format!("запрос «{query}»: найдено {count}"),
                        None,
                    );
                }
                crate::events::QueryState::Failed { error, code } => {
                    let hint = code.and_then(error_hint).map(str::to_string);
                    self.push_log(
                        LogLevel::Error,
                        code,
                        format!("запрос «{query}» не разрешён: {error}"),
                        hint.clone(),
                    );
                    let category = code.map(|c| c.category());
                    self.errors.push(ErrorRow {
                        id: None,
                        query: Some(query),
                        message: error,
                        code,
                        category,
                        hint,
                        retryable: matches!(category, Some(ErrorCategory::Retryable)),
                        attempts: 0,
                    });
                }
            },
            RunEvent::PlanReady {
                books,
                query_errors,
            } => {
                for plan_book in books {
                    let row = self.ensure_book(plan_book.id);
                    if !plan_book.title.is_empty() {
                        row.title = plan_book.title;
                    }
                    if plan_book.author.is_some() {
                        row.author = plan_book.author;
                    }
                }
                for qerr in &query_errors {
                    // Не дублируем уже добавленную ошибку того же запроса.
                    if !self
                        .errors
                        .iter()
                        .any(|e| e.query.as_deref() == Some(qerr.query.as_str()))
                    {
                        self.errors.push(ErrorRow::from_query_failure(qerr));
                    }
                }
                self.push_log(
                    LogLevel::Info,
                    None,
                    format!(
                        "план готов: {} книг(и), ошибок запросов: {}",
                        self.books.len(),
                        query_errors.len()
                    ),
                    None,
                );
            }
            RunEvent::ExistingCheck { id, valid, reason } => {
                if !valid {
                    let msg = match reason {
                        Some(r) => format!("книга {id}: существующий файл повреждён ({r})"),
                        None => format!("книга {id}: существующий файл не прошёл проверку"),
                    };
                    self.push_log(LogLevel::Warn, None, msg, None);
                }
            }
            RunEvent::DownloadProgress {
                id,
                received,
                total_bytes,
                ..
            } => {
                let row = self.ensure_book(id);
                row.received = received;
                if total_bytes.is_some() {
                    row.total_bytes = total_bytes;
                }
                if row.phase == BookPhase::Queued || row.phase == BookPhase::Locked {
                    row.phase = BookPhase::Downloading;
                }
            }
            RunEvent::DownloadState { id, state } => {
                let row = self.ensure_book(id);
                row.phase = state;
            }
            RunEvent::RetryScheduled {
                id,
                attempt,
                delay,
                code,
            } => {
                let row = self.ensure_book(id);
                row.attempts = attempt;
                self.push_log(
                    LogLevel::Warn,
                    Some(code),
                    format!(
                        "книга {id}: повтор #{attempt} через {} мс ({code:?})",
                        delay.as_millis()
                    ),
                    error_hint(code).map(str::to_string),
                );
            }
            RunEvent::BookFinished(report) => {
                let is_failed = report.status == Status::Failed;
                let row = self.ensure_book(report.id);
                row.phase = BookPhase::Done;
                row.status = Some(report.status);
                row.attempts = report.attempts;
                if report.bytes > 0 {
                    row.received = report.bytes;
                    row.total_bytes = Some(report.bytes);
                }
                row.path = report.path.clone();
                row.error = report.error.clone();
                row.detail = report.detail.clone();

                if is_failed {
                    let code = report.detail.as_ref().map(|d| d.code);
                    let hint = report.detail.as_ref().and_then(|d| {
                        d.hint
                            .clone()
                            .or_else(|| error_hint(d.code).map(str::to_string))
                    });
                    self.push_log(
                        LogLevel::Error,
                        code,
                        format!(
                            "книга {}: ошибка ({})",
                            report.id,
                            report.error.as_deref().unwrap_or("неизвестно")
                        ),
                        hint,
                    );
                    if let Some(existing) = self.errors.iter_mut().find(|e| e.id == Some(report.id))
                    {
                        *existing = ErrorRow::from_book_report(&report);
                    } else {
                        self.errors.push(ErrorRow::from_book_report(&report));
                    }
                } else {
                    self.errors.retain(|e| e.id != Some(report.id));
                    let label = if report.status == Status::Exists {
                        "уже в библиотеке"
                    } else {
                        "скачана"
                    };
                    self.push_log(
                        LogLevel::Info,
                        None,
                        format!("книга {}: {label} ({} байт)", report.id, report.bytes),
                        None,
                    );
                }
            }
            RunEvent::AuthStatus { ok, source, error } => {
                self.auth_source = source;
                if ok {
                    self.session_status = "авторизован".to_string();
                    self.push_log(
                        LogLevel::Info,
                        None,
                        "авторизация подтверждена".into(),
                        None,
                    );
                } else {
                    let msg = error
                        .as_ref()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "ошибка входа".to_string());
                    self.session_status = format!("ошибка: {msg}");
                    self.push_log(
                        LogLevel::Error,
                        error.as_ref().map(|d| d.code),
                        format!("ошибка авторизации: {msg}"),
                        error.and_then(|d| d.hint),
                    );
                }
            }
            RunEvent::Warning {
                code,
                message,
                hint,
            } => {
                self.push_log(LogLevel::Warn, Some(code), message, hint);
            }
            RunEvent::Fatal { error } => {
                self.running = false;
                self.phase = RunPhase::Done;
                self.last_status = Some(error.message.clone());
                self.push_log(
                    LogLevel::Error,
                    Some(error.code),
                    format!("фатальная ошибка: {}", error.message),
                    error.hint,
                );
            }
            RunEvent::Finished(summary) => {
                self.summary = Some(summary);
                self.running = false;
                self.cancelling = false;
                self.phase = RunPhase::Done;
                self.last_status = Some(format!(
                    "готово: ok={}, exists={}, failed={}",
                    summary.ok, summary.exists, summary.failed
                ));
                self.push_log(
                    LogLevel::Info,
                    None,
                    format!(
                        "завершено: total={}, ok={}, exists={}, failed={}, unresolved={}",
                        summary.total,
                        summary.ok,
                        summary.exists,
                        summary.failed,
                        summary.unresolved_queries
                    ),
                    None,
                );
            }
        }
    }

    /// Подготавливает состояние к повторному запуску указанных книг.
    pub fn prepare_retry(&mut self, ids: &[u64]) {
        for &id in ids {
            let row = self.ensure_book(id);
            row.phase = BookPhase::Queued;
            row.status = None;
            row.received = 0;
            row.error = None;
            row.detail = None;
            self.errors.retain(|e| e.id != Some(id));
        }
        self.error_selected = self.error_selected.min(self.errors.len().saturating_sub(1));
        self.summary = None;
        self.running = true;
        self.cancelling = false;
        self.phase = RunPhase::Downloading;
        self.push_log(
            LogLevel::Info,
            None,
            format!("запущен повтор для {} книг(и)", ids.len()),
            None,
        );
    }

    fn ensure_book(&mut self, id: u64) -> &mut BookRow {
        if let Some(&pos) = self.book_positions.get(&id) {
            return &mut self.books[pos];
        }
        let pos = self.books.len();
        self.books.push(BookRow::from_id(id));
        self.book_positions.insert(id, pos);
        &mut self.books[pos]
    }

    pub fn push_log(
        &mut self,
        level: LogLevel,
        code: Option<ErrorCode>,
        message: String,
        hint: Option<String>,
    ) {
        while self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry {
            level,
            code,
            message,
            hint,
        });
    }

    pub fn filtered_logs(&self) -> Vec<&LogEntry> {
        self.logs
            .iter()
            .filter(|entry| self.log_filter.matches(entry.level))
            .collect()
    }

    pub fn counts(&self) -> QueueCounts {
        let mut counts = QueueCounts {
            total: self.books.len(),
            ..Default::default()
        };
        for book in &self.books {
            match book.status {
                Some(Status::Ok) => counts.ok += 1,
                Some(Status::Exists) => counts.exists += 1,
                Some(Status::Failed) => counts.failed += 1,
                None => {
                    if matches!(
                        book.phase,
                        BookPhase::WaitingLock
                            | BookPhase::Locked
                            | BookPhase::Downloading
                            | BookPhase::Validating
                            | BookPhase::Saving
                    ) {
                        counts.active += 1;
                    }
                }
            }
        }
        counts
    }

    pub fn total_progress_ratio(&self) -> f64 {
        if self.books.is_empty() {
            return 0.0;
        }
        let sum: f64 = self.books.iter().map(BookRow::progress_ratio).sum();
        (sum / self.books.len() as f64).clamp(0.0, 1.0)
    }

    pub fn selected_error_book_id(&self) -> Option<u64> {
        self.errors.get(self.error_selected).and_then(|e| e.id)
    }

    pub fn retryable_error_ids(&self) -> Vec<u64> {
        self.errors
            .iter()
            .filter(|e| e.retryable)
            .filter_map(|e| e.id)
            .collect()
    }

    pub fn select_next(&mut self) {
        match self.active_tab {
            ActiveTab::Queue => {
                if !self.books.is_empty() {
                    self.queue_selected = (self.queue_selected + 1).min(self.books.len() - 1);
                }
            }
            ActiveTab::Log => {
                let len = self.filtered_logs().len();
                if len > 0 {
                    self.log_scroll = (self.log_scroll + 1).min(len - 1);
                }
            }
            ActiveTab::Errors => {
                if !self.errors.is_empty() {
                    self.error_selected = (self.error_selected + 1).min(self.errors.len() - 1);
                }
            }
            ActiveTab::Settings if !self.settings.editing => {
                self.settings.active_field = self.settings.active_field.next();
            }
            ActiveTab::Doctor | ActiveTab::Settings => {}
        }
    }

    pub fn select_prev(&mut self) {
        match self.active_tab {
            ActiveTab::Queue => {
                self.queue_selected = self.queue_selected.saturating_sub(1);
            }
            ActiveTab::Log => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
            ActiveTab::Errors => {
                self.error_selected = self.error_selected.saturating_sub(1);
            }
            ActiveTab::Settings if !self.settings.editing => {
                self.settings.active_field = self.settings.active_field.prev();
            }
            ActiveTab::Doctor | ActiveTab::Settings => {}
        }
    }

    pub fn open_auth_modal(
        &mut self,
        reason: AuthFailureReason,
        current_user: Option<String>,
        attempt: u32,
        max_attempts: u32,
        reply: oneshot::Sender<Option<Credentials>>,
    ) {
        let username = current_user.unwrap_or_default();
        let active_field = if username.is_empty() {
            AuthField::Username
        } else {
            AuthField::Password
        };
        self.auth_modal = Some(AuthModalState {
            reason,
            username,
            password: Zeroizing::new(String::new()),
            attempt,
            max_attempts,
            save_credentials: false,
            active_field,
            reply: Some(reply),
        });
    }

    /// Отправляет введённые данные и немедленно очищает пароль из состояния.
    pub fn submit_auth_modal(&mut self) -> Option<(Credentials, bool)> {
        let mut modal = self.auth_modal.take()?;
        let username = modal.username.trim().to_string();
        if username.is_empty() || modal.password.is_empty() {
            // Возвращаем модалку открытой, чтобы пользователь заполнил поля.
            self.auth_modal = Some(modal);
            return None;
        }
        let creds = Credentials::new(username, (*modal.password).clone());
        let save = modal.save_credentials;
        if let Some(reply) = modal.reply.take() {
            let _ = reply.send(Some(Credentials::new(
                creds.username().to_string(),
                creds.password().to_string(),
            )));
        }
        // `modal.password` зануляется при drop `Zeroizing<String>`.
        Some((creds, save))
    }

    /// Открывает модальное окно ввода запроса для новой загрузки.
    pub fn open_query_modal(&mut self) {
        if self.running {
            self.last_status =
                Some("Дождитесь завершения текущей загрузки или отмените её (Ctrl+C)".to_string());
            return;
        }
        self.query_modal = Some(QueryModalState::default());
    }

    /// Закрывает модальное окно ввода запроса без запуска.
    pub fn cancel_query_modal(&mut self) {
        self.query_modal = None;
    }

    /// Подтверждает ввод запроса; при пустом вводе оставляет окно открытым с подсказкой.
    pub fn submit_query_modal(&mut self) -> Option<Vec<String>> {
        let modal = self.query_modal.as_ref()?;
        let queries = parse_queries(&modal.input);
        if queries.is_empty() {
            if let Some(modal) = self.query_modal.as_mut() {
                modal.error = Some("Введите ID книги или поисковый запрос".to_string());
            }
            return None;
        }
        self.query_modal = None;
        Some(queries)
    }

    /// Сбрасывает результаты прошлого запуска и помечает начало новой загрузки.
    pub fn begin_new_run(&mut self, queries: &[String]) {
        self.books.clear();
        self.book_positions.clear();
        self.queue_selected = 0;
        self.errors.clear();
        self.error_selected = 0;
        self.summary = None;
        self.running = true;
        self.cancelling = false;
        self.phase = RunPhase::Config;
        self.last_status = None;
        self.push_log(
            LogLevel::Info,
            None,
            format!("Запуск загрузки: {}", queries.join(", ")),
            None,
        );
    }

    /// Отменяет ввод пароля и зануляет буфер.
    pub fn cancel_auth_modal(&mut self) {
        if let Some(mut modal) = self.auth_modal.take() {
            if let Some(reply) = modal.reply.take() {
                let _ = reply.send(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::QueryState;

    #[test]
    fn reducer_applies_progress_finish_and_caps_log_at_2000() {
        let mut state = AppState::default();
        state.apply(RunEvent::PhaseChanged(RunPhase::Downloading));
        state.apply(RunEvent::PlanReady {
            books: vec![crate::report::PlanBook {
                id: 42,
                title: "Книга".into(),
                author: Some("Автор".into()),
                order: None,
            }],
            query_errors: Vec::new(),
        });
        state.apply(RunEvent::DownloadProgress {
            index: 1,
            total: 1,
            id: 42,
            received: 50,
            total_bytes: Some(100),
        });
        assert_eq!(state.books.len(), 1);
        assert!((state.books[0].progress_ratio() - 0.5).abs() < f64::EPSILON);
        assert_eq!(state.counts().active, 1);

        state.apply(RunEvent::BookFinished(BookReport::ok(
            42,
            "/books/42.fb2".into(),
            100,
            1,
        )));
        assert_eq!(state.counts().ok, 1);
        assert_eq!(state.counts().active, 0);

        for i in 0..2100usize {
            state.push_log(LogLevel::Info, None, format!("msg {i}"), None);
        }
        assert_eq!(state.logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(state.logs.back().unwrap().message, "msg 2099");
    }

    #[test]
    fn reducer_tracks_retryable_errors_and_prepares_retry() {
        let mut state = AppState::default();
        let detail = ErrorDetail::from_code(ErrorCode::RateLimited, "429");
        let report =
            BookReport::failed_with_kind(7, "429".into(), crate::report::ErrorKind::Status, 2)
                .with_detail(detail);
        state.apply(RunEvent::BookFinished(report));
        state.apply(RunEvent::QueryProgress {
            query: "не найдено".into(),
            state: QueryState::Failed {
                error: "пусто".into(),
                code: Some(ErrorCode::QueryNotFound),
            },
        });
        assert_eq!(state.errors.len(), 2);
        assert_eq!(state.retryable_error_ids(), vec![7]);
        assert_eq!(state.selected_error_book_id(), Some(7));

        state.prepare_retry(&[7]);
        assert!(state.retryable_error_ids().is_empty());
        assert_eq!(state.errors.len(), 1);
        assert_eq!(state.books[0].phase, BookPhase::Queued);
        assert!(state.books[0].status.is_none());
    }

    #[test]
    fn auth_modal_redacts_password_in_debug_and_clears_on_submit_and_cancel() {
        let mut state = AppState::default();
        let (tx, rx) = oneshot::channel();
        state.open_auth_modal(
            AuthFailureReason::WrongCredentials,
            Some("alice".into()),
            1,
            3,
            tx,
        );
        state
            .auth_modal
            .as_mut()
            .unwrap()
            .password
            .push_str("SUPER_SECRET_123");
        let dbg = format!("{:?}", state.auth_modal.as_ref().unwrap());
        assert!(!dbg.contains("SUPER_SECRET_123"));
        assert!(dbg.contains("[REDACTED]"));

        let (_creds, save) = state.submit_auth_modal().unwrap();
        assert!(!save);
        assert!(state.auth_modal.is_none());
        let received = rx.blocking_recv().unwrap().unwrap();
        assert_eq!(received.username(), "alice");
        assert_eq!(received.password(), "SUPER_SECRET_123");

        // Пароль не должен утечь в лог событий.
        assert!(state
            .logs
            .iter()
            .all(|entry| !entry.message.contains("SUPER_SECRET_123")));

        // Отмена.
        let (tx2, rx2) = oneshot::channel();
        state.open_auth_modal(AuthFailureReason::SessionExpired, None, 2, 3, tx2);
        state
            .auth_modal
            .as_mut()
            .unwrap()
            .password
            .push_str("TEMP_PASS");
        state.cancel_auth_modal();
        assert!(state.auth_modal.is_none());
        assert!(rx2.blocking_recv().unwrap().is_none());
    }

    #[test]
    fn log_filter_filters_entries() {
        let mut state = AppState::default();
        state.push_log(LogLevel::Info, None, "info".into(), None);
        state.push_log(LogLevel::Warn, None, "warn".into(), None);
        state.push_log(LogLevel::Error, None, "err".into(), None);

        state.log_filter = LogFilter::All;
        assert_eq!(state.filtered_logs().len(), 3);
        state.log_filter = LogFilter::Warn;
        assert_eq!(state.filtered_logs().len(), 2);
        state.log_filter = LogFilter::Error;
        assert_eq!(state.filtered_logs().len(), 1);
    }

    #[test]
    fn doctor_view_parses_json_and_masks_proxy() {
        let json = r#"{
            "ok": true,
            "checks": [
                {"id":"config","status":"ok","summary":"ok","hint":null},
                {"id":"network","status":"ok","summary":"reachable","hint":null}
            ],
            "config": {
                "base_url":"https://flibusta.is",
                "proxy":"socks5://user:SECRET@127.0.0.1:1080",
                "library":"/books",
                "credential_source":"keyring"
            }
        }"#;
        let view = DoctorView::from_json_str(json).unwrap();
        assert!(view.ok);
        assert_eq!(view.checks.len(), 2);
        assert_eq!(view.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert!(!view.proxy.unwrap().contains("SECRET"));
        assert_eq!(view.mirrors.len(), 1);
    }

    #[test]
    fn parse_queries_accepts_ids_and_free_text_search() {
        assert_eq!(parse_queries("   "), Vec::<String>::new());
        assert_eq!(parse_queries("526549"), vec!["526549"]);
        assert_eq!(parse_queries("42  43\t44"), vec!["42", "43", "44"]);
        assert_eq!(parse_queries("  война и мир  "), vec!["война и мир"]);
        assert_eq!(parse_queries("42 война"), vec!["42 война"]);
    }

    #[test]
    fn query_modal_submits_or_reports_empty_input_and_new_run_clears_queue() {
        let mut state = AppState::default();
        state.apply(RunEvent::PlanReady {
            books: vec![crate::report::PlanBook {
                id: 1,
                title: "Старая".into(),
                author: None,
                order: None,
            }],
            query_errors: Vec::new(),
        });
        state.errors.push(ErrorRow {
            id: Some(1),
            query: None,
            message: "старая ошибка".into(),
            code: None,
            category: None,
            hint: None,
            retryable: false,
            attempts: 1,
        });

        state.open_query_modal();
        state.query_modal.as_mut().unwrap().input = "  ".into();
        assert!(state.submit_query_modal().is_none());
        assert!(state.query_modal.as_ref().unwrap().error.is_some());

        state.query_modal.as_mut().unwrap().input = "42 43".into();
        assert_eq!(
            state.submit_query_modal(),
            Some(vec!["42".into(), "43".into()])
        );
        assert!(state.query_modal.is_none());

        state.begin_new_run(&["42".into(), "43".into()]);
        assert!(state.books.is_empty());
        assert!(state.errors.is_empty());
        assert!(state.summary.is_none());
        assert!(state.running);
        assert_eq!(state.phase, RunPhase::Config);
    }

    #[test]
    fn query_modal_cannot_open_while_running() {
        let mut state = AppState {
            running: true,
            ..AppState::default()
        };
        state.open_query_modal();
        assert!(state.query_modal.is_none());
        assert!(state.last_status.is_some());
    }
}
