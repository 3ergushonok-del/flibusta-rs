//! Опциональный интерактивный TUI-интерфейс (`ratatui` + `crossterm`, feature `tui`).

pub mod state;
pub mod ui;

use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use async_trait::async_trait;
use crossterm::{
    cursor::{Hide, Show},
    event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_util::StreamExt;
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time,
};
use zeroize::Zeroizing;

use crate::{
    cli::{Cli, DoctorArgs},
    config::{self, Config},
    credentials::{self, Credentials, KeyringStore},
    doctor,
    events::{
        AuthFailureReason, CancelController, CancelSignal, ChannelEventSink, Interaction,
        RunContext,
    },
    pipeline,
    settings::{self, FileConfig},
    setup,
    transport::Transport,
    ExitCode,
};

use state::{ActiveTab, AppState, AuthField, DoctorView, LogLevel, SettingsField, SettingsForm};

/// Запрос от ядра к UI (интерактивный ввод пароля / подтверждение).
#[derive(Debug)]
pub enum UiRequest {
    NeedCredentials {
        reason: AuthFailureReason,
        current_user: Option<String>,
        attempt: u32,
        max_attempts: u32,
        reply: oneshot::Sender<Option<Credentials>>,
    },
    ConfirmSave {
        target: String,
        reply: oneshot::Sender<bool>,
    },
}

/// Реализация [`Interaction`], пересылающая запросы в UI через канал и ожидающая `oneshot`.
#[derive(Debug, Clone)]
pub struct TuiInteraction {
    tx: mpsc::Sender<UiRequest>,
}

impl TuiInteraction {
    pub fn new(tx: mpsc::Sender<UiRequest>) -> Self {
        Self { tx }
    }
}

#[async_trait]
impl Interaction for TuiInteraction {
    async fn prompt_credentials(
        &self,
        reason: AuthFailureReason,
        current_user: Option<&str>,
        attempt: u32,
        max_attempts: u32,
    ) -> Option<Credentials> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = UiRequest::NeedCredentials {
            reason,
            current_user: current_user.map(str::to_string),
            attempt,
            max_attempts,
            reply: reply_tx,
        };
        if self.tx.send(req).await.is_err() {
            return None;
        }
        reply_rx.await.ok().flatten()
    }

    async fn confirm_save_credentials(&self, target: &str) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = UiRequest::ConfirmSave {
            target: target.to_string(),
            reply: reply_tx,
        };
        if self.tx.send(req).await.is_err() {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }
}

fn restore_terminal(restored: &AtomicBool) {
    if restored.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, Show);
}

/// Guard терминала: включает raw mode / alt-screen / скрывает курсор и
/// гарантированно восстанавливает состояние при нормальном выходе, ошибке или панике.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    restored: Arc<AtomicBool>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, Hide) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
                return Err(err);
            }
        };
        let restored = Arc::new(AtomicBool::new(false));
        let hook_flag = Arc::clone(&restored);
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal(&hook_flag);
            prev_hook(info);
        }));
        Ok(Self { terminal, restored })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(&self.restored);
    }
}

/// Запускает интерактивный TUI поверх общего ядра `pipeline::run_with_transport_context`.
pub async fn run_tui(
    cli: Cli,
    base: Option<String>,
    transport: Option<Arc<dyn Transport>>,
) -> io::Result<ExitCode> {
    let mut guard = TerminalGuard::enter()?;

    let initial_settings = initial_settings_form(&cli);
    let mut state = AppState::new(initial_settings);
    let (event_sink, mut event_rx) = ChannelEventSink::channel(64);
    let event_sink = Arc::new(event_sink);
    let (ui_req_tx, mut ui_req_rx) = mpsc::channel::<UiRequest>(8);
    let interaction = Arc::new(TuiInteraction::new(ui_req_tx));

    let (doctor_tx, mut doctor_rx) = mpsc::unbounded_channel::<Result<DoctorView, String>>();
    let (settings_tx, mut settings_rx) =
        mpsc::unbounded_channel::<Result<(String, Option<String>, String), String>>();

    let mut active_cancel: Option<CancelController> = None;
    let mut active_task: Option<JoinHandle<io::Result<ExitCode>>> = None;
    let mut last_exit_code: ExitCode = 0;
    let mut should_quit = false;

    let has_initial_work = !cli.books.is_empty() || cli.from_report.is_some() || cli.check;
    if has_initial_work {
        let mut run_cli = cli.clone();
        run_cli.command = None;
        let (controller, signal) = CancelSignal::channel();
        let ctx = RunContext::silent()
            .with_events(event_sink.clone())
            .with_interaction(interaction.clone())
            .with_cancel(signal);
        active_cancel = Some(controller);
        state.running = true;
        active_task = Some(spawn_pipeline_task(
            run_cli,
            base.clone(),
            transport.clone(),
            ctx,
        ));
    } else {
        state.push_log(
            LogLevel::Info,
            None,
            "TUI запущен. Нажмите n (или Enter) на экране Очередь, чтобы ввести ID книги или поисковый запрос и начать загрузку. Переключение вкладок: 1..5 / Tab.".to_string(),
            None,
        );
    }

    let mut events = EventStream::new();
    let mut ticker = time::interval(Duration::from_millis(100));
    let mut ctrl_c_count: u8 = 0;

    loop {
        guard.terminal.draw(|frame| ui::render(frame, &state))?;

        if let Some(task) = active_task.as_ref() {
            if task.is_finished() {
                if let Some(finished) = active_task.take() {
                    active_cancel = None;
                    state.running = false;
                    state.cancelling = false;
                    match finished.await {
                        Ok(Ok(code)) => last_exit_code = code,
                        Ok(Err(err)) => {
                            last_exit_code = 1;
                            state.push_log(
                                LogLevel::Error,
                                None,
                                format!("ошибка выполнения: {err}"),
                                None,
                            );
                        }
                        Err(join_err) => {
                            last_exit_code = 1;
                            state.push_log(
                                LogLevel::Error,
                                None,
                                format!("задача загрузки прервана: {join_err}"),
                                None,
                            );
                        }
                    }
                    if should_quit {
                        break;
                    }
                }
            }
        } else if should_quit {
            break;
        }

        tokio::select! {
            _ = ticker.tick() => {}
            _ = tokio::signal::ctrl_c() => {
                ctrl_c_count = ctrl_c_count.saturating_add(1);
                if ctrl_c_count >= 2 || active_task.is_none() {
                    last_exit_code = 130;
                    break;
                }
                initiate_shutdown(&mut state, &active_cancel, &mut should_quit);
            }
            maybe_event = event_rx.recv() => {
                if let Some(ev) = maybe_event {
                    state.apply(ev);
                }
            }
            Some(req) = ui_req_rx.recv() => {
                handle_ui_request(&mut state, req);
            }
            Some(result) = doctor_rx.recv() => {
                state.doctor_running = false;
                match result {
                    Ok(view) => {
                        state.doctor_error = None;
                        state.doctor_report = Some(view);
                        state.push_log(LogLevel::Info, None, "диагностика doctor завершена".into(), None);
                    }
                    Err(err) => {
                        state.doctor_error = Some(err.clone());
                        state.push_log(LogLevel::Error, None, format!("doctor: {err}"), None);
                    }
                }
            }
            Some(result) = settings_rx.recv() => {
                state.settings.saving = false;
                match result {
                    Ok((base_url, proxy_masked, library)) => {
                        state.settings.base_url = base_url;
                        if let Some(masked) = proxy_masked {
                            state.settings.proxy_masked = masked;
                        }
                        state.settings.proxy_override = None;
                        state.settings.library = library;
                        state.settings.status = Some("настройки проверены и сохранены".into());
                        state.push_log(LogLevel::Info, None, "config.toml обновлён".into(), None);
                    }
                    Err(err) => {
                        state.settings.status = Some(format!("ошибка: {err}"));
                        state.push_log(LogLevel::Error, None, format!("сохранение настроек: {err}"), None);
                    }
                }
            }
            maybe_term = events.next() => {
                let Some(Ok(Event::Key(key))) = maybe_term else {
                    continue;
                };
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
                    ctrl_c_count = ctrl_c_count.saturating_add(1);
                    if ctrl_c_count >= 2 || active_task.is_none() {
                        last_exit_code = 130;
                        break;
                    }
                    initiate_shutdown(&mut state, &active_cancel, &mut should_quit);
                    continue;
                }
                let action = handle_key(&mut state, key);
                match action {
                    KeyAction::None => {}
                    KeyAction::Quit => {
                        if active_task.is_none() {
                            break;
                        }
                        initiate_shutdown(&mut state, &active_cancel, &mut should_quit);
                    }
                    KeyAction::RetryBooks(ids) => {
                        if active_task.is_some() || ids.is_empty() {
                            continue;
                        }
                        state.prepare_retry(&ids);
                        let retry_cli = build_retry_cli(&cli, &ids);
                        let (controller, signal) = CancelSignal::channel();
                        let ctx = RunContext::silent()
                            .with_events(event_sink.clone())
                            .with_interaction(interaction.clone())
                            .with_cancel(signal);
                        active_cancel = Some(controller);
                        active_task = Some(spawn_pipeline_task(
                            retry_cli,
                            base.clone(),
                            transport.clone(),
                            ctx,
                        ));
                    }
                    KeyAction::StartDownload(queries) => {
                        if active_task.is_some() || queries.is_empty() {
                            continue;
                        }
                        state.begin_new_run(&queries);
                        let run_cli = build_download_cli(&cli, &queries);
                        let (controller, signal) = CancelSignal::channel();
                        let ctx = RunContext::silent()
                            .with_events(event_sink.clone())
                            .with_interaction(interaction.clone())
                            .with_cancel(signal);
                        active_cancel = Some(controller);
                        active_task = Some(spawn_pipeline_task(
                            run_cli,
                            base.clone(),
                            transport.clone(),
                            ctx,
                        ));
                    }
                    KeyAction::RunDoctor => {
                        if state.doctor_running {
                            continue;
                        }
                        state.doctor_running = true;
                        state.doctor_error = None;
                        let tx = doctor_tx.clone();
                        let doc_cli = cli.clone();
                        let doc_transport = transport.clone();
                        tokio::spawn(async move {
                            let res = run_doctor_view(&doc_cli, doc_transport).await;
                            let _ = tx.send(res);
                        });
                    }
                    KeyAction::SaveSettings => {
                        if state.settings.saving {
                            continue;
                        }
                        state.settings.saving = true;
                        state.settings.status = None;
                        let tx = settings_tx.clone();
                        let base_url = state.settings.base_url.clone();
                        let proxy_override = state.settings.effective_proxy_raw();
                        let library = state.settings.library.clone();
                        let cred = cli.cred.clone();
                        let s_transport = transport.clone();
                        tokio::spawn(async move {
                            let res = verify_and_save_settings(
                                base_url,
                                proxy_override,
                                library,
                                cred,
                                s_transport,
                            )
                            .await;
                            let _ = tx.send(res);
                        });
                    }
                }
            }
        }
    }

    drop(guard);
    Ok(last_exit_code)
}

enum KeyAction {
    None,
    Quit,
    StartDownload(Vec<String>),
    RetryBooks(Vec<u64>),
    RunDoctor,
    SaveSettings,
}

fn initiate_shutdown(
    state: &mut AppState,
    active_cancel: &Option<CancelController>,
    should_quit: &mut bool,
) {
    *should_quit = true;
    state.cancelling = true;
    if let Some(controller) = active_cancel {
        controller.cancel();
    }
    state.push_log(
        LogLevel::Warn,
        None,
        "остановка: завершаем активное сохранение (повторный Ctrl+C — немедленный выход)".into(),
        None,
    );
}

fn handle_ui_request(state: &mut AppState, req: UiRequest) {
    match req {
        UiRequest::NeedCredentials {
            reason,
            current_user,
            attempt,
            max_attempts,
            reply,
        } => {
            state.open_auth_modal(reason, current_user, attempt, max_attempts, reply);
        }
        UiRequest::ConfirmSave { target, reply } => {
            state.confirm_modal = Some(state::ConfirmModalState {
                target,
                reply: Some(reply),
            });
        }
    }
}

fn handle_key(state: &mut AppState, key: KeyEvent) -> KeyAction {
    if state.query_modal.is_some() {
        return handle_query_modal_key(state, key);
    }
    if state.auth_modal.is_some() {
        handle_auth_modal_key(state, key);
        return KeyAction::None;
    }
    if state.confirm_modal.is_some() {
        handle_confirm_modal_key(state, key);
        return KeyAction::None;
    }
    if state.show_help {
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q')
        ) {
            state.show_help = false;
        }
        return KeyAction::None;
    }
    if state.active_tab == ActiveTab::Settings && state.settings.editing {
        handle_settings_edit_key(state, key);
        return KeyAction::None;
    }

    match key.code {
        KeyCode::Char('q') => KeyAction::Quit,
        KeyCode::Char('?') => {
            state.show_help = true;
            KeyAction::None
        }
        KeyCode::Tab => {
            state.active_tab = state.active_tab.next();
            KeyAction::None
        }
        KeyCode::BackTab => {
            state.active_tab = state.active_tab.prev();
            KeyAction::None
        }
        KeyCode::Char(ch @ '1'..='5') => {
            let idx = (ch as u8 - b'1') as usize;
            if let Some(tab) = ActiveTab::from_index(idx) {
                state.active_tab = tab;
            }
            KeyAction::None
        }
        KeyCode::Char('j') | KeyCode::Down => {
            state.select_next();
            KeyAction::None
        }
        KeyCode::Char('k') | KeyCode::Up => {
            state.select_prev();
            KeyAction::None
        }
        KeyCode::Char('f') if state.active_tab == ActiveTab::Log => {
            state.log_filter = state.log_filter.next();
            state.log_scroll = 0;
            KeyAction::None
        }
        KeyCode::Char('r') if state.active_tab == ActiveTab::Errors => {
            match state.selected_error_book_id() {
                Some(id) => KeyAction::RetryBooks(vec![id]),
                None => KeyAction::None,
            }
        }
        KeyCode::Char('R') if state.active_tab == ActiveTab::Errors => {
            let ids = state.retryable_error_ids();
            if ids.is_empty() {
                KeyAction::None
            } else {
                KeyAction::RetryBooks(ids)
            }
        }
        KeyCode::Char('n') | KeyCode::Enter if state.active_tab == ActiveTab::Queue => {
            state.open_query_modal();
            KeyAction::None
        }
        KeyCode::Char('d') if state.active_tab == ActiveTab::Doctor => KeyAction::RunDoctor,
        KeyCode::Enter if state.active_tab == ActiveTab::Settings => {
            state.settings.editing = true;
            if state.settings.active_field == SettingsField::Proxy
                && state.settings.proxy_override.is_none()
            {
                state.settings.proxy_override = Some(Zeroizing::new(String::new()));
            }
            KeyAction::None
        }
        KeyCode::Char('s') if state.active_tab == ActiveTab::Settings => KeyAction::SaveSettings,
        _ => KeyAction::None,
    }
}

fn handle_query_modal_key(state: &mut AppState, key: KeyEvent) -> KeyAction {
    match key.code {
        KeyCode::Esc => {
            state.cancel_query_modal();
            KeyAction::None
        }
        KeyCode::Enter => match state.submit_query_modal() {
            Some(queries) => KeyAction::StartDownload(queries),
            None => KeyAction::None,
        },
        KeyCode::Backspace => {
            if let Some(modal) = state.query_modal.as_mut() {
                modal.input.pop();
                modal.error = None;
            }
            KeyAction::None
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(modal) = state.query_modal.as_mut() {
                modal.input.push(ch);
                modal.error = None;
            }
            KeyAction::None
        }
        _ => KeyAction::None,
    }
}

fn handle_auth_modal_key(state: &mut AppState, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => state.cancel_auth_modal(),
        KeyCode::Enter => {
            let _ = state.submit_auth_modal();
        }
        KeyCode::Tab => {
            if let Some(modal) = state.auth_modal.as_mut() {
                modal.active_field = modal.active_field.next();
            }
        }
        KeyCode::BackTab => {
            if let Some(modal) = state.auth_modal.as_mut() {
                modal.active_field = modal.active_field.prev();
            }
        }
        KeyCode::Char(' ') => {
            if let Some(modal) = state.auth_modal.as_mut() {
                match modal.active_field {
                    AuthField::SaveToggle => modal.save_credentials = !modal.save_credentials,
                    AuthField::Password => modal.password.push(' '),
                    AuthField::Username => modal.username.push(' '),
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(modal) = state.auth_modal.as_mut() {
                match modal.active_field {
                    AuthField::Username => {
                        modal.username.pop();
                    }
                    AuthField::Password => {
                        modal.password.pop();
                    }
                    AuthField::SaveToggle => {}
                }
            }
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some(modal) = state.auth_modal.as_mut() {
                match modal.active_field {
                    AuthField::Username => modal.username.push(ch),
                    AuthField::Password => modal.password.push(ch),
                    AuthField::SaveToggle => {}
                }
            }
        }
        _ => {}
    }
}

fn handle_confirm_modal_key(state: &mut AppState, key: KeyEvent) {
    let decision = match key.code {
        KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => Some(true),
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => Some(false),
        _ => None,
    };
    if let Some(answer) = decision {
        if let Some(mut modal) = state.confirm_modal.take() {
            if let Some(reply) = modal.reply.take() {
                let _ = reply.send(answer);
            }
        }
    }
}

fn handle_settings_edit_key(state: &mut AppState, key: KeyEvent) {
    match key.code {
        KeyCode::Enter | KeyCode::Esc => {
            state.settings.editing = false;
        }
        KeyCode::Backspace => match state.settings.active_field {
            SettingsField::BaseUrl => {
                state.settings.base_url.pop();
            }
            SettingsField::Proxy => {
                if let Some(buf) = state.settings.proxy_override.as_mut() {
                    buf.pop();
                }
            }
            SettingsField::Library => {
                state.settings.library.pop();
            }
        },
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            match state.settings.active_field {
                SettingsField::BaseUrl => state.settings.base_url.push(ch),
                SettingsField::Proxy => {
                    let buf = state
                        .settings
                        .proxy_override
                        .get_or_insert_with(|| Zeroizing::new(String::new()));
                    buf.push(ch);
                }
                SettingsField::Library => state.settings.library.push(ch),
            }
        }
        _ => {}
    }
}

fn spawn_pipeline_task(
    cli: Cli,
    base: Option<String>,
    transport: Option<Arc<dyn Transport>>,
    ctx: RunContext,
) -> JoinHandle<io::Result<ExitCode>> {
    tokio::spawn(async move {
        let mut sink = io::sink();
        pipeline::run_with_transport_context(&cli, base.as_deref(), transport, &mut sink, &ctx)
            .await
    })
}

fn build_download_cli(base_cli: &Cli, queries: &[String]) -> Cli {
    let mut cli = base_cli.clone();
    cli.command = None;
    cli.books = queries.to_vec();
    cli.from_report = None;
    cli.from_report_all = false;
    cli.check = false;
    cli.dry_run = false;
    cli.author = false;
    cli.cycle = false;
    cli.title = false;
    cli.tui = false;
    cli.no_tui = false;
    cli
}

fn build_retry_cli(base_cli: &Cli, ids: &[u64]) -> Cli {
    let mut cli = base_cli.clone();
    cli.command = None;
    cli.books = ids.iter().map(u64::to_string).collect();
    cli.from_report = None;
    cli.from_report_all = false;
    cli.check = false;
    cli.dry_run = false;
    cli.force = false;
    cli.author = false;
    cli.cycle = false;
    cli.title = false;
    cli
}

fn initial_settings_form(cli: &Cli) -> SettingsForm {
    match Config::from_options(
        cli.cred.clone(),
        cli.library.clone(),
        cli.base_url.as_deref(),
        cli.proxy.as_deref(),
    ) {
        Ok(cfg) => SettingsForm::from_values(
            cfg.base_url,
            cfg.proxy.as_deref(),
            cfg.library.display().to_string(),
        ),
        Err(_) => SettingsForm::from_values(
            cli.base_url
                .clone()
                .unwrap_or_else(|| config::DEFAULT_BASE_URL.to_string()),
            cli.proxy.as_deref(),
            cli.library
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Books".to_string()),
        ),
    }
}

async fn run_doctor_view(
    cli: &Cli,
    transport: Option<Arc<dyn Transport>>,
) -> Result<DoctorView, String> {
    let env = |key: &str| std::env::var(key).ok();
    let home = std::env::home_dir();
    let config_path = settings::config_path(&env);
    let keyring = KeyringStore;
    let args = DoctorArgs {
        json: true,
        cred: cli.cred.clone(),
        base_url: cli.base_url.clone(),
        proxy: cli.proxy.clone(),
        library: cli.library.clone(),
    };
    let params = doctor::DoctorParams {
        args: &args,
        env: &env,
        home,
        config_path,
        transport,
        keyring: &keyring,
    };
    let mut buf = Vec::new();
    doctor::run_doctor_with(params, &mut buf)
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8(buf).map_err(|e| e.to_string())?;
    DoctorView::from_json_str(&text)
}

async fn verify_and_save_settings(
    base_url: String,
    proxy_override: Option<String>,
    library: String,
    cred: Option<PathBuf>,
    transport: Option<Arc<dyn Transport>>,
) -> Result<(String, Option<String>, String), String> {
    let env = |key: &str| std::env::var(key).ok();
    let config_path = settings::config_path(&env).ok_or_else(|| {
        "не удалось определить путь config.toml (задайте FLIBUSTA_CONFIG)".to_string()
    })?;
    let existing = settings::load_file_config(&config_path)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    let normalized_base = config::normalize_base_url(&base_url).map_err(|e| e.to_string())?;
    let effective_proxy = match proxy_override {
        Some(raw) => config::normalize_proxy_url(&raw)
            .map_err(|_| "некорректный URL прокси (нужен http/https/socks5/socks5h)".to_string())?,
        None => existing.proxy.clone(),
    };
    let lib_trimmed = library.trim().to_string();
    if lib_trimmed.is_empty() || lib_trimmed.contains('\0') {
        return Err("путь библиотеки не должен быть пустым".to_string());
    }

    // Если учётные данные настроены, проверяем вход до сохранения (переиспользуем setup::verify_login).
    let home = std::env::home_dir();
    let legacy = cred
        .clone()
        .or_else(|| home.as_ref().map(|h| h.join(".flibusta.cred")))
        .unwrap_or_default();
    let keyring = KeyringStore;
    if let Ok(loaded) = credentials::load_credentials(cred.as_deref(), &legacy, &keyring) {
        let pair = loaded.pair();
        setup::verify_login(
            &normalized_base,
            effective_proxy.as_deref(),
            &pair,
            transport,
        )
        .await
        .map_err(|failure| format!("{} ({})", failure.summary, failure.hint))?;
    }

    let file_config = FileConfig {
        base_url: Some(normalized_base.clone()),
        proxy: effective_proxy.clone(),
        library: Some(lib_trimmed.clone()),
    };
    settings::save_file_config(&config_path, &file_config).map_err(|e| e.to_string())?;

    let proxy_masked = effective_proxy
        .as_deref()
        .map(config::mask_proxy)
        .or_else(|| Some("не задан".to_string()));
    Ok((normalized_base, proxy_masked, lib_trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        errors::{ErrorCode, ErrorDetail},
        events::{BookPhase, QueryState, RunEvent},
        report::{BookReport, ErrorKind, PlanBook},
    };
    use ratatui::{backend::TestBackend, Terminal};

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn renders_all_tabs_and_auth_modal_without_leaking_password() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = AppState::default();

        state.apply(RunEvent::PlanReady {
            books: vec![PlanBook {
                id: 526549,
                title: "Путь королей".into(),
                author: Some("Сандерсон".into()),
                order: None,
            }],
            query_errors: Vec::new(),
        });
        state.apply(RunEvent::DownloadState {
            id: 526549,
            state: BookPhase::Downloading,
        });
        state.apply(RunEvent::DownloadProgress {
            index: 1,
            total: 1,
            id: 526549,
            received: 42,
            total_bytes: Some(100),
        });

        // Queue
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        let queue_out = buffer_text(&terminal);
        assert!(queue_out.contains("526549"));
        assert!(queue_out.contains("42%"));

        // Log
        state.active_tab = ActiveTab::Log;
        state.apply(RunEvent::QueryProgress {
            query: "тест".into(),
            state: QueryState::Failed {
                error: "нет результатов".into(),
                code: Some(ErrorCode::QueryNotFound),
            },
        });
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        assert!(buffer_text(&terminal).contains("Лог событий"));

        // Errors
        state.active_tab = ActiveTab::Errors;
        state.apply(RunEvent::BookFinished(
            BookReport::failed_with_kind(7, "429".into(), ErrorKind::Status, 2)
                .with_detail(ErrorDetail::from_code(ErrorCode::RateLimited, "429")),
        ));
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        let errors_out = buffer_text(&terminal);
        assert!(errors_out.contains("#7"));
        assert!(errors_out.contains("RateLimited"));

        // Doctor
        state.active_tab = ActiveTab::Doctor;
        state.doctor_report = Some(
            DoctorView::from_json_str(
                r#"{"ok":true,"checks":[{"id":"network","status":"ok","summary":"ok","hint":null}],"config":{"base_url":"https://flibusta.is","proxy":null,"library":"/books","credential_source":"keyring"}}"#,
            )
            .unwrap(),
        );
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        assert!(buffer_text(&terminal).contains("https://flibusta.is"));

        // Settings
        state.active_tab = ActiveTab::Settings;
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        assert!(buffer_text(&terminal).contains("Настройки"));

        // Auth modal masks password
        let (tx, _rx) = oneshot::channel();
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
            .push_str("TOP_SECRET_PW");
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        let modal_out = buffer_text(&terminal);
        assert!(modal_out.contains("Требуется авторизация"));
        assert!(modal_out.contains("alice"));
        assert!(modal_out.contains("•••••"));
        assert!(!modal_out.contains("TOP_SECRET_PW"));
    }

    #[test]
    fn queue_key_n_opens_query_modal_and_enter_starts_download() {
        let mut state = AppState::default();
        let opened = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
        );
        assert!(matches!(opened, KeyAction::None));
        assert!(state.query_modal.is_some());

        for ch in "526549 526550".chars() {
            let action = handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            );
            assert!(matches!(action, KeyAction::None));
        }
        let started = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        match started {
            KeyAction::StartDownload(queries) => {
                assert_eq!(queries, vec!["526549".to_string(), "526550".to_string()]);
            }
            _ => panic!("expected StartDownload action"),
        }
        assert!(state.query_modal.is_none());
    }

    #[test]
    fn query_modal_renders_input_and_handles_empty_enter_and_esc() {
        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = AppState::default();
        state.open_query_modal();
        state.query_modal.as_mut().unwrap().input = "война и мир".into();
        terminal.draw(|f| ui::render(f, &state)).unwrap();
        let out = buffer_text(&terminal);
        assert!(out.contains("Новая загрузка"));
        assert!(out.contains("война и мир"));

        state.query_modal.as_mut().unwrap().input.clear();
        let empty_enter = handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(empty_enter, KeyAction::None));
        assert!(state.query_modal.is_some());
        assert!(state.query_modal.as_ref().unwrap().error.is_some());

        let escaped = handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(escaped, KeyAction::None));
        assert!(state.query_modal.is_none());
    }
}
