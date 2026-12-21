//! Контракт событий выполнения, интерактивных запросов и сигнала отмены.
//!
//! Позволяет CLI, JSON/JSONL-режимам и опциональному TUI работать поверх
//! одного ядра без прямой привязки к `stderr`.

use std::{
    future,
    io::{self, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

pub use crate::report::PlanBook;
use crate::{
    credentials::Credentials,
    errors::{error_hint, ErrorCode, ErrorDetail},
    report::{BookReport, ErrorKind, QueryFailure, Summary},
};

/// Крупная фаза выполнения пакета.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Config,
    Resolving,
    Auth,
    CheckingExisting,
    Downloading,
    Done,
}

/// Состояние разрешения одного поискового запроса.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryState {
    Resolving,
    Resolved {
        count: usize,
    },
    Failed {
        error: String,
        code: Option<ErrorCode>,
    },
}

/// Текущая стадия обработки одной книги.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookPhase {
    Queued,
    WaitingLock,
    Locked,
    Downloading,
    Validating,
    Saving,
    Done,
}

/// Причина повторного запроса учётных данных у пользователя.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFailureReason {
    WrongCredentials,
    SessionExpired,
    CredentialsMissing,
    CaptchaRequired,
    Forbidden,
    Other(String),
}

impl AuthFailureReason {
    pub fn description(&self) -> &str {
        match self {
            Self::WrongCredentials => "неверный логин или пароль",
            Self::SessionExpired => "сессия истекла",
            Self::CredentialsMissing => "учётные данные не найдены",
            Self::CaptchaRequired => "зеркало запросило капчу",
            Self::Forbidden => "доступ отклонён (403 Forbidden)",
            Self::Other(msg) => msg.as_str(),
        }
    }
}

/// Структурированное событие, публикуемое ядром во время запуска.
#[derive(Debug)]
pub enum RunEvent {
    PhaseChanged(RunPhase),
    QueryProgress {
        query: String,
        state: QueryState,
    },
    PlanReady {
        books: Vec<PlanBook>,
        query_errors: Vec<QueryFailure>,
    },
    ExistingCheck {
        id: u64,
        valid: bool,
        reason: Option<String>,
    },
    DownloadProgress {
        index: usize,
        total: usize,
        id: u64,
        received: u64,
        total_bytes: Option<u64>,
    },
    DownloadState {
        id: u64,
        state: BookPhase,
    },
    RetryScheduled {
        id: u64,
        attempt: u32,
        delay: Duration,
        code: ErrorCode,
    },
    BookFinished(BookReport),
    AuthStatus {
        ok: bool,
        source: Option<String>,
        error: Option<ErrorDetail>,
    },
    Warning {
        code: ErrorCode,
        message: String,
        hint: Option<String>,
    },
    Fatal {
        error: ErrorDetail,
    },
    Finished(Summary),
}

impl RunEvent {
    /// Высокочастотные события прогресса, которые допустимо дропать при перегрузке UI.
    pub fn is_progress(&self) -> bool {
        matches!(self, Self::DownloadProgress { .. })
    }
}

/// Приёмник событий выполнения.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: RunEvent);
}

/// Приёмник по умолчанию для CLI/JSON/JSONL: печатает человекочитаемые сообщения в `stderr`.
#[derive(Debug, Default)]
pub struct StderrEventSink {
    seen_hints: Mutex<Vec<ErrorKind>>,
}

impl StderrEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    fn emit_hint_once(&self, kind: ErrorKind, hint: Option<&str>) {
        let Some(hint) = hint else {
            return;
        };
        let mut seen = self.seen_hints.lock().unwrap_or_else(|p| p.into_inner());
        if !seen.contains(&kind) {
            seen.push(kind);
            let _ = writeln!(io::stderr(), "подсказка: {hint}");
        }
    }
}

impl EventSink for StderrEventSink {
    fn emit(&self, event: RunEvent) {
        match event {
            RunEvent::PlanReady { books, .. } => {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "план: {} книг(и)", books.len());
                for book in books {
                    let order = book
                        .order
                        .map(|number| format!("{number}. "))
                        .unwrap_or_default();
                    let author = book
                        .author
                        .as_deref()
                        .map(|name| format!(" — {name}"))
                        .unwrap_or_default();
                    let title = if book.title.is_empty() {
                        "(название уточнится при закачке)"
                    } else {
                        book.title.as_str()
                    };
                    let _ = writeln!(err, "  [{:>8}] {order}{title}{author}", book.id);
                }
            }
            RunEvent::DownloadProgress {
                index,
                total,
                id,
                received,
                total_bytes,
            } => {
                let line = crate::fetch::format_progress(index, total, id, received, total_bytes);
                let _ = writeln!(io::stderr(), "{line}");
            }
            RunEvent::Warning { message, hint, .. } => {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "предупреждение: {message}");
                if let Some(hint) = hint {
                    let _ = writeln!(err, "подсказка: {hint}");
                }
            }
            RunEvent::Fatal { error } => {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "{}", error.message);
                let hint = error.hint.as_deref().or_else(|| error_hint(error.code));
                if let Some(hint) = hint {
                    let _ = writeln!(err, "подсказка: {hint}");
                }
            }
            RunEvent::BookFinished(report) => {
                if let Some(kind) = report.error_kind {
                    let hint = report
                        .detail
                        .as_ref()
                        .and_then(|d| d.hint.as_deref().or_else(|| error_hint(d.code)));
                    self.emit_hint_once(kind, hint);
                }
            }
            RunEvent::QueryProgress {
                query,
                state: QueryState::Failed { error, code },
            } => {
                let _ = writeln!(
                    io::stderr(),
                    "не удалось разрешить запрос «{query}»: {error}"
                );
                if let Some(code) = code {
                    self.emit_hint_once(code.kind(), error_hint(code));
                }
            }
            RunEvent::PhaseChanged(_)
            | RunEvent::QueryProgress { .. }
            | RunEvent::ExistingCheck { .. }
            | RunEvent::DownloadState { .. }
            | RunEvent::RetryScheduled { .. }
            | RunEvent::AuthStatus { .. }
            | RunEvent::Finished(_) => {}
        }
    }
}

/// Приёмник-заглушка (для тихих запусков и unit-тестов).
#[derive(Debug, Default, Clone, Copy)]
pub struct SilentEventSink;

impl EventSink for SilentEventSink {
    fn emit(&self, _event: RunEvent) {}
}

/// Канальный приёмник для TUI:
/// - частые `DownloadProgress` идут в bounded-канал через `try_send` (не блокируя воркеры);
/// - остальные управляющие события идут в unbounded-канал с гарантированной доставкой.
#[derive(Debug, Clone)]
pub struct ChannelEventSink {
    progress_tx: mpsc::Sender<RunEvent>,
    control_tx: mpsc::UnboundedSender<RunEvent>,
    dropped_progress: Arc<AtomicU64>,
}

/// Потребитель событий из [`ChannelEventSink`].
pub struct EventReceiver {
    progress_rx: mpsc::Receiver<RunEvent>,
    control_rx: mpsc::UnboundedReceiver<RunEvent>,
    dropped_progress: Arc<AtomicU64>,
}

impl ChannelEventSink {
    /// Создаёт пару `(sink, receiver)` с заданной ёмкостью канала прогресса.
    pub fn channel(progress_capacity: usize) -> (Self, EventReceiver) {
        let cap = progress_capacity.max(1);
        let (progress_tx, progress_rx) = mpsc::channel(cap);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let dropped_progress = Arc::new(AtomicU64::new(0));
        let sink = Self {
            progress_tx,
            control_tx,
            dropped_progress: Arc::clone(&dropped_progress),
        };
        let receiver = EventReceiver {
            progress_rx,
            control_rx,
            dropped_progress,
        };
        (sink, receiver)
    }

    /// Сколько промежуточных событий прогресса было отброшено из-за медленного потребителя.
    pub fn dropped_progress(&self) -> u64 {
        self.dropped_progress.load(Ordering::Relaxed)
    }
}

impl EventSink for ChannelEventSink {
    fn emit(&self, event: RunEvent) {
        if event.is_progress() {
            if let Err(mpsc::error::TrySendError::Full(_)) = self.progress_tx.try_send(event) {
                self.dropped_progress.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            let _ = self.control_tx.send(event);
        }
    }
}

impl EventReceiver {
    /// Ожидает следующее событие с приоритетом управляющего канала над прогрессом.
    /// Возвращает `None`, когда оба канала закрыты и опустошены.
    pub async fn recv(&mut self) -> Option<RunEvent> {
        // Сначала забираем готовые управляющие события без ожидания.
        if let Ok(event) = self.control_rx.try_recv() {
            return Some(event);
        }
        tokio::select! {
            biased;
            ctrl = self.control_rx.recv() => match ctrl {
                Some(event) => Some(event),
                None => self.progress_rx.recv().await,
            },
            prog = self.progress_rx.recv() => match prog {
                Some(event) => Some(event),
                None => self.control_rx.recv().await,
            },
        }
    }

    /// Неблокирующее чтение (управляющие события приоритетнее прогресса).
    pub fn try_recv(&mut self) -> Option<RunEvent> {
        self.control_rx
            .try_recv()
            .ok()
            .or_else(|| self.progress_rx.try_recv().ok())
    }

    /// Количество отброшенных событий прогресса.
    pub fn dropped_progress(&self) -> u64 {
        self.dropped_progress.load(Ordering::Relaxed)
    }

    /// Разделяет приёмник на сырые каналы (для интеграции в `tokio::select!` UI).
    pub fn split(self) -> (mpsc::Receiver<RunEvent>, mpsc::UnboundedReceiver<RunEvent>) {
        (self.progress_rx, self.control_rx)
    }
}

/// Абстракция интерактивной обратной связи из ядра (повторный ввод пароля и подтверждения).
#[async_trait]
pub trait Interaction: Send + Sync {
    /// Запрашивает новые учётные данные у пользователя. `None` — отмена или неинтерактивный режим.
    async fn prompt_credentials(
        &self,
        reason: AuthFailureReason,
        current_user: Option<&str>,
        attempt: u32,
        max_attempts: u32,
    ) -> Option<Credentials>;

    /// Запрашивает подтверждение сохранения учётных данных в указанное хранилище.
    async fn confirm_save_credentials(&self, target: &str) -> bool;
}

/// Неинтерактивная реализация для CLI/CI/JSON: всегда отказывает без ожидания.
#[derive(Debug, Default, Clone, Copy)]
pub struct NonInteractive;

#[async_trait]
impl Interaction for NonInteractive {
    async fn prompt_credentials(
        &self,
        _reason: AuthFailureReason,
        _current_user: Option<&str>,
        _attempt: u32,
        _max_attempts: u32,
    ) -> Option<Credentials> {
        None
    }

    async fn confirm_save_credentials(&self, _target: &str) -> bool {
        false
    }
}

/// Кооперативный сигнал отмены поверх `tokio::sync::watch<bool>`.
#[derive(Debug, Clone)]
pub struct CancelSignal {
    inner: CancelInner,
}

#[derive(Debug, Clone)]
enum CancelInner {
    Watch(watch::Receiver<bool>),
    Never,
}

/// Управляющая сторона [`CancelSignal`].
#[derive(Debug, Clone)]
pub struct CancelController {
    tx: watch::Sender<bool>,
}

impl CancelSignal {
    /// Создаёт пару `(controller, signal)`.
    pub fn channel() -> (CancelController, Self) {
        let (tx, rx) = watch::channel(false);
        (
            CancelController { tx },
            Self {
                inner: CancelInner::Watch(rx),
            },
        )
    }

    /// Сигнал, который никогда не срабатывает (для неинтерактивных вызовов/тестов).
    pub fn never() -> Self {
        Self {
            inner: CancelInner::Never,
        }
    }

    /// Мгновенная проверка состояния отмены.
    pub fn is_cancelled(&self) -> bool {
        match &self.inner {
            CancelInner::Watch(rx) => *rx.borrow(),
            CancelInner::Never => false,
        }
    }

    /// Асинхронно ожидает наступления отмены.
    pub async fn cancelled(&mut self) {
        match &mut self.inner {
            CancelInner::Never => future::pending::<()>().await,
            CancelInner::Watch(rx) => {
                if *rx.borrow_and_update() {
                    return;
                }
                while rx.changed().await.is_ok() {
                    if *rx.borrow_and_update() {
                        return;
                    }
                }
                // Если контроллер уже дропнут без отправки `true`, считаем что отмена не пришла.
                future::pending::<()>().await;
            }
        }
    }

    /// Доступ к сырому `watch::Receiver<bool>`, если сигнал создан из `channel()`.
    pub fn as_watch(&self) -> Option<watch::Receiver<bool>> {
        match &self.inner {
            CancelInner::Watch(rx) => Some(rx.clone()),
            CancelInner::Never => None,
        }
    }
}

impl CancelController {
    /// Переводит сигнал в отменённое состояние.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub fn subscribe(&self) -> CancelSignal {
        CancelSignal {
            inner: CancelInner::Watch(self.tx.subscribe()),
        }
    }
}

impl From<watch::Receiver<bool>> for CancelSignal {
    fn from(rx: watch::Receiver<bool>) -> Self {
        Self {
            inner: CancelInner::Watch(rx),
        }
    }
}

/// Общий контекст запуска ядра: события, интерактивные запросы и сигнал отмены.
#[derive(Clone)]
pub struct RunContext {
    pub events: Arc<dyn EventSink>,
    pub interaction: Arc<dyn Interaction>,
    pub cancel: CancelSignal,
}

impl RunContext {
    /// Стандартный контекст CLI: вывод в `stderr`, без интерактивных модалок и без отмены.
    pub fn cli() -> Self {
        Self {
            events: Arc::new(StderrEventSink::new()),
            interaction: Arc::new(NonInteractive),
            cancel: CancelSignal::never(),
        }
    }

    /// Тихий контекст (удобен для тестов и встраивания).
    pub fn silent() -> Self {
        Self {
            events: Arc::new(SilentEventSink),
            interaction: Arc::new(NonInteractive),
            cancel: CancelSignal::never(),
        }
    }

    pub fn with_events(mut self, events: Arc<dyn EventSink>) -> Self {
        self.events = events;
        self
    }

    pub fn with_interaction(mut self, interaction: Arc<dyn Interaction>) -> Self {
        self.interaction = interaction;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelSignal) -> Self {
        self.cancel = cancel;
        self
    }
}

impl Default for RunContext {
    fn default() -> Self {
        Self::cli()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress_event(id: u64, received: u64) -> RunEvent {
        RunEvent::DownloadProgress {
            index: 1,
            total: 1,
            id,
            received,
            total_bytes: Some(1000),
        }
    }

    #[tokio::test]
    async fn slow_consumer_never_blocks_progress_and_receives_all_control_events() {
        let (sink, mut rx) = ChannelEventSink::channel(4);

        // Заливаем 1000 событий прогресса, ничего не читая: emit не должен блокироваться.
        for i in 0..1000u64 {
            sink.emit(progress_event(42, i));
        }
        assert!(sink.dropped_progress() > 0);
        assert_eq!(rx.dropped_progress(), sink.dropped_progress());

        // Критичные управляющие события должны дойти гарантированно и без потерь.
        sink.emit(RunEvent::BookFinished(BookReport::ok(
            42,
            "/books/a.fb2".into(),
            1000,
            1,
        )));
        sink.emit(RunEvent::Fatal {
            error: ErrorDetail::from_code(ErrorCode::DiskFull, "нет места"),
        });
        sink.emit(RunEvent::Finished(Summary {
            total: 1,
            ok: 1,
            ..Default::default()
        }));

        // Управляющие события имеют приоритет над переполненной очередью прогресса.
        assert!(matches!(rx.recv().await, Some(RunEvent::BookFinished(_))));
        assert!(matches!(rx.recv().await, Some(RunEvent::Fatal { .. })));
        assert!(matches!(rx.recv().await, Some(RunEvent::Finished(_))));

        // Оставшиеся в bounded-буфере 4 прогресс-события читаются после управляющих.
        let mut progress_left = 0usize;
        while let Some(event) = rx.try_recv() {
            assert!(matches!(event, RunEvent::DownloadProgress { .. }));
            progress_left += 1;
        }
        assert_eq!(progress_left, 4);
    }

    #[tokio::test]
    async fn channel_closes_cleanly_after_sender_drop() {
        let (sink, mut rx) = ChannelEventSink::channel(2);
        sink.emit(RunEvent::PhaseChanged(RunPhase::Downloading));
        drop(sink);

        assert!(matches!(
            rx.recv().await,
            Some(RunEvent::PhaseChanged(RunPhase::Downloading))
        ));
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn non_interactive_returns_none_and_false() {
        let ni = NonInteractive;
        assert!(ni
            .prompt_credentials(AuthFailureReason::WrongCredentials, Some("alice"), 1, 3)
            .await
            .is_none());
        assert!(!ni.confirm_save_credentials("keyring").await);
    }

    #[tokio::test]
    async fn cancel_signal_propagates_and_never_does_not_fire() {
        let (controller, mut signal) = CancelSignal::channel();
        let mut cloned = controller.subscribe();
        assert!(!signal.is_cancelled());
        assert!(!cloned.is_cancelled());

        let waiter = tokio::spawn(async move {
            signal.cancelled().await;
            true
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        controller.cancel();
        assert!(controller.is_cancelled());
        assert!(cloned.is_cancelled());
        assert!(tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap());
        cloned.cancelled().await;

        let mut never = CancelSignal::never();
        assert!(!never.is_cancelled());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), never.cancelled())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn cancel_signal_from_watch_receiver_works() {
        let (tx, rx) = watch::channel(false);
        let mut signal = CancelSignal::from(rx);
        assert!(signal.as_watch().is_some());
        assert!(!signal.is_cancelled());
        let _ = tx.send(true);
        assert!(signal.is_cancelled());
        signal.cancelled().await;
    }

    #[test]
    fn dropped_control_receiver_does_not_panic_and_auth_reason_describes() {
        let (sink, rx) = ChannelEventSink::channel(1);
        drop(rx);
        sink.emit(RunEvent::PhaseChanged(RunPhase::Done));
        sink.emit(progress_event(1, 1));
        assert!(AuthFailureReason::WrongCredentials
            .description()
            .contains("пароль"));
        assert_eq!(
            AuthFailureReason::Other("oops".into()).description(),
            "oops"
        );
    }

    #[test]
    fn run_context_builders_and_silent_sink_work() {
        let ctx = RunContext::silent()
            .with_events(Arc::new(SilentEventSink))
            .with_interaction(Arc::new(NonInteractive))
            .with_cancel(CancelSignal::never());
        ctx.events.emit(RunEvent::PhaseChanged(RunPhase::Config));
        assert!(!ctx.cancel.is_cancelled());
    }
}
