//! Мастер первичной настройки `flibusta-rs setup`.
//!
//! В интерактивном режиме запрашивает недостающие значения (пароль — без эха),
//! в неинтерактивном — принимает их флагами/stdin. Перед сохранением проверяет
//! зеркало и вход (если не указан `--no-verify`); при ошибке настройки не
//! меняются. Секреты не выводятся в stdout/stderr.

use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use zeroize::Zeroizing;

use crate::{
    cli::{CredentialStoreKind, SetupArgs},
    config,
    credentials::{self, CredentialSource, CredentialStore, KeyringStore},
    errors::{error_hint, ErrorCode},
    session::{Session, SessionError, Timeouts},
    settings::{self, FileConfig},
    transport::Transport,
    ExitCode,
};

const EXIT_SETUP_ERROR: ExitCode = 2;
const MAX_AUTH_ATTEMPTS: usize = 3;
const VERIFY_TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(10),
    per_book: Duration::from_secs(20),
};

/// Ввод для интерактивного мастера (в тестах подменяется скриптом).
pub trait SetupPrompt {
    fn line(&mut self, prompt: &str) -> io::Result<Option<String>>;
    fn secret(&mut self, prompt: &str) -> io::Result<Option<String>>;
}

struct TerminalPrompt;

impl SetupPrompt for TerminalPrompt {
    fn line(&mut self, prompt: &str) -> io::Result<Option<String>> {
        eprint!("{prompt}");
        io::stderr().flush()?;
        let mut line = String::new();
        let read = io::stdin().read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
    }

    fn secret(&mut self, prompt: &str) -> io::Result<Option<String>> {
        match rpassword::prompt_password(prompt) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub struct SetupParams<'a> {
    pub args: &'a SetupArgs,
    pub home: Option<PathBuf>,
    pub config_path: PathBuf,
    /// Значение `--password-stdin`, уже прочитанное из stdin (если флаг задан).
    pub provided_password: Option<String>,
    pub interactive: bool,
    pub transport: Option<Arc<dyn Transport>>,
    pub keyring: &'a dyn CredentialStore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFailure {
    pub summary: String,
    pub hint: String,
    pub retry_credentials: bool,
}

/// Точка входа бинарника: реальные env/HOME/stdin/терминал/keyring.
pub async fn run_setup(
    args: &SetupArgs,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<ExitCode> {
    let env = |key: &str| std::env::var(key).ok();
    let home = std::env::home_dir();
    let Some(config_path) = settings::config_path(&env) else {
        writeln!(
            stderr,
            "ошибка: не удалось определить путь config.toml (задайте FLIBUSTA_CONFIG)"
        )?;
        return Ok(EXIT_SETUP_ERROR);
    };
    let provided_password = if args.password_stdin {
        if io::stdin().is_terminal() {
            writeln!(
                stderr,
                "ошибка: --password-stdin предназначен для неинтерактивного ввода (pipe/файл), а не терминала"
            )?;
            writeln!(
                stderr,
                "подсказка: передайте пароль через pipe или запустите `flibusta-rs setup` без --password-stdin"
            )?;
            return Ok(EXIT_SETUP_ERROR);
        }
        let mut line = String::new();
        match io::stdin().read_line(&mut line) {
            Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
            Err(error) => {
                writeln!(
                    stderr,
                    "ошибка: не удалось прочитать пароль из stdin: {error}"
                )?;
                return Ok(EXIT_SETUP_ERROR);
            }
        }
    } else {
        None
    };
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let keyring = KeyringStore;
    let mut prompt = TerminalPrompt;
    let params = SetupParams {
        args,
        home,
        config_path,
        provided_password,
        interactive,
        transport: None,
        keyring: &keyring,
    };
    run_setup_with(params, &mut prompt, stdout, stderr).await
}

pub async fn run_setup_with<P: SetupPrompt>(
    params: SetupParams<'_>,
    prompt: &mut P,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<ExitCode> {
    let args = params.args;
    // Читаем только config.toml + CLI, не подмешивая временные FLIBUSTA_* env-переменные,
    // чтобы они не «запеклись» в сохранённый конфиг.
    let file_config = match settings::load_file_config(&params.config_path) {
        Ok(cfg) => cfg.unwrap_or_default(),
        Err(error) => {
            return setup_error(stderr, format!("ошибка конфигурации: {error}"), None);
        }
    };
    let cfg_base = match config::resolve_base_url(
        args.base_url.as_deref(),
        None,
        file_config.base_url.as_deref(),
        config::DEFAULT_BASE_URL,
    ) {
        Ok(value) => value,
        Err(error) => {
            return setup_error(stderr, format!("ошибка конфигурации: {error}"), None);
        }
    };
    let cfg_proxy = match config::resolve_proxy(
        args.proxy.as_deref(),
        None,
        file_config.proxy.as_deref(),
        None,
    ) {
        Ok(value) => value,
        Err(error) => {
            return setup_error(stderr, format!("ошибка конфигурации: {error}"), None);
        }
    };
    let cfg_library = config::resolve_library(
        args.library.clone(),
        None,
        file_config.library.as_deref(),
        params.home.as_deref(),
    );
    let legacy_path = params
        .home
        .as_deref()
        .map(|home| home.join(".flibusta.cred"))
        .unwrap_or_default();
    // Если неинтерактивно переданы и логин, и пароль, keyring/легаси-файл для
    // значений по умолчанию не нужны (и системное хранилище не дёргается).
    let need_existing = params.interactive
        || args.username.is_none()
        || !args.password_stdin
        || args.credential_store.is_none();
    let existing = if need_existing {
        credentials::load_credentials(None, &legacy_path, params.keyring).ok()
    } else {
        None
    };
    let existing_source = existing.as_ref().map(|creds| creds.source.clone());
    let existing_pair = existing.as_ref().map(|creds| {
        (
            creds.username().to_string(),
            creds.password_zeroizing().clone(),
        )
    });

    let mut username = match args.username.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return setup_error(stderr, "логин не должен быть пустым", None);
            }
            Some(trimmed.to_string())
        }
        None => existing.as_ref().map(|creds| creds.username().to_string()),
    };
    let mut password: Option<Zeroizing<String>> = if args.password_stdin {
        match params.provided_password.as_deref() {
            Some(raw) if !raw.is_empty() => Some(Zeroizing::new(raw.to_string())),
            _ => {
                return setup_error(
                    stderr,
                    "не указан пароль: --password-stdin получил пустую строку",
                    None,
                )
            }
        }
    } else {
        existing
            .as_ref()
            .map(|creds| creds.password_zeroizing().clone())
    };

    if params.interactive {
        if args.username.is_none() {
            username = prompt_username(prompt, username.as_deref(), stderr)?;
        }
        if !args.password_stdin {
            let has_current = password.as_deref().is_some_and(|value| !value.is_empty());
            loop {
                let prompt_text = if has_current {
                    "Пароль Флибусты (пусто — оставить текущий): "
                } else {
                    "Пароль Флибусты: "
                };
                let Some(answer) = prompt.secret(prompt_text)? else {
                    return setup_error(stderr, "ввод пароля отменён", None);
                };
                let answer = Zeroizing::new(answer.trim_end_matches(['\r', '\n']).to_string());
                if answer.is_empty() {
                    if has_current {
                        break;
                    }
                    writeln!(stderr, "ошибка: пароль не может быть пустым")?;
                    continue;
                }
                password = Some(answer);
                break;
            }
        }
    }

    let Some(username_value) = username.filter(|value| !value.trim().is_empty()) else {
        return setup_error(
            stderr,
            "не указан логин",
            Some("добавьте --username <LOGIN> или запустите setup в терминале"),
        );
    };
    let Some(password_value) = password.filter(|value| !value.is_empty()) else {
        return setup_error(
            stderr,
            "не указан пароль",
            Some(
                "добавьте --password-stdin (пароль одной строкой в stdin) или запустите setup в терминале",
            ),
        );
    };
    let mut username_value = username_value;
    let mut password_value = password_value;
    if let Err(error) = credentials::validate_credential_parts(&username_value, &password_value) {
        return setup_error(stderr, error.to_string(), None);
    }

    let mut base_url = cfg_base;
    let mut proxy = cfg_proxy;
    let mut library = cfg_library;

    if params.interactive {
        if args.base_url.is_none() {
            let Some(next_base) = prompt_base_url(prompt, &base_url, stderr)? else {
                return Ok(EXIT_SETUP_ERROR);
            };
            base_url = next_base;
        }
        if args.proxy.is_none() {
            let Some(next_proxy) = prompt_proxy(prompt, proxy.as_deref(), stderr)? else {
                return Ok(EXIT_SETUP_ERROR);
            };
            proxy = next_proxy;
        }
        if args.library.is_none() {
            let Some(next_library) = prompt_library(prompt, &library, stderr)? else {
                return Ok(EXIT_SETUP_ERROR);
            };
            library = next_library;
        }
    }
    base_url = match config::normalize_base_url(&base_url) {
        Ok(value) => value,
        Err(error) => return setup_error(stderr, error.to_string(), None),
    };
    proxy = match proxy {
        Some(raw) => match config::normalize_proxy_url(&raw) {
            Ok(value) => value,
            Err(_) => {
                return setup_error(
                    stderr,
                    "некорректный URL прокси (нужен http/https/socks5/socks5h с хостом)",
                    None,
                )
            }
        },
        None => None,
    };
    let effective_proxy = if config::is_loopback_base(&base_url) {
        if proxy.is_some() {
            writeln!(
                stderr,
                "предупреждение: для loopback-зеркала прокси не используется при проверке входа, но значение сохранено в config.toml (для очистки передайте --proxy \"\")"
            )?;
        }
        None
    } else {
        proxy.as_deref()
    };
    let library_text = match library.to_str() {
        Some(text) if !text.trim().is_empty() && !text.contains('\0') => text.to_string(),
        Some(_) => return setup_error(stderr, "путь библиотеки не должен быть пустым", None),
        None => return setup_error(stderr, "путь библиотеки должен быть в UTF-8", None),
    };
    if let Ok(meta) = std::fs::metadata(&library) {
        if !meta.is_dir() {
            return setup_error(
                stderr,
                format!(
                    "путь библиотеки существует, но это не каталог: {}",
                    library.display()
                ),
                Some("выберите другую папку через --library"),
            );
        }
    }

    if !args.no_verify {
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let creds = (username_value.clone(), (*password_value).clone());
            match verify_login(&base_url, effective_proxy, &creds, params.transport.clone()).await {
                Ok(()) => break,
                Err(failure) => {
                    writeln!(stderr, "ошибка: {}", failure.summary)?;
                    writeln!(stderr, "подсказка: {}", failure.hint)?;
                    if params.interactive && failure.retry_credentials {
                        if attempts >= MAX_AUTH_ATTEMPTS {
                            return setup_error(
                                stderr,
                                format!("превышено число попыток входа ({MAX_AUTH_ATTEMPTS})"),
                                Some("проверьте логин и пароль и повторите запуск setup"),
                            );
                        }
                        let Some(new_username) =
                            prompt_username(prompt, Some(&username_value), stderr)?
                        else {
                            return Ok(EXIT_SETUP_ERROR);
                        };
                        username_value = new_username.trim().to_string();
                        let retry_password = loop {
                            let Some(answer) = prompt.secret("Пароль Флибусты: ")?
                            else {
                                return setup_error(stderr, "ввод пароля отменён", None);
                            };
                            let answer =
                                Zeroizing::new(answer.trim_end_matches(['\r', '\n']).to_string());
                            if answer.is_empty() {
                                writeln!(stderr, "ошибка: пароль не может быть пустым")?;
                                continue;
                            }
                            break answer;
                        };
                        password_value = retry_password;
                        if let Err(error) =
                            credentials::validate_credential_parts(&username_value, &password_value)
                        {
                            return setup_error(stderr, error.to_string(), None);
                        }
                        continue;
                    }
                    return Ok(EXIT_SETUP_ERROR);
                }
            }
        }
    }

    // Пароль сохраняется первым: при недоступном хранилище конфиг не меняется.
    let creds_unchanged = existing_pair.as_ref().is_some_and(|(old_user, old_pass)| {
        old_user == &username_value && old_pass.as_str() == password_value.as_str()
    });
    let store_description = match args.credential_store {
        Some(CredentialStoreKind::Keyring) => {
            if let Err(_error) = params.keyring.save(&username_value, &password_value) {
                return setup_error(
                    stderr,
                    "не удалось сохранить пароль в системном хранилище учётных данных",
                    Some("используйте --credential-store file или проверьте системный keyring"),
                );
            }
            "системное хранилище (keyring)".to_string()
        }
        Some(CredentialStoreKind::File) => {
            if let Err(error) = save_legacy_file(&legacy_path, &username_value, &password_value) {
                return setup_error(
                    stderr,
                    format!("не удалось сохранить пароль в файл: {error}"),
                    Some("проверьте права на домашний каталог"),
                );
            }
            format!("файл {} (права 0600)", legacy_path.display())
        }
        None if matches!(existing_source, Some(CredentialSource::LegacyFile(_))) => {
            if !creds_unchanged {
                if let Err(error) = save_legacy_file(&legacy_path, &username_value, &password_value)
                {
                    return setup_error(
                        stderr,
                        format!("не удалось сохранить пароль в файл: {error}"),
                        Some("проверьте права на домашний каталог"),
                    );
                }
            }
            format!("файл {} (права 0600)", legacy_path.display())
        }
        None if matches!(existing_source, Some(CredentialSource::Keyring)) && creds_unchanged => {
            "системное хранилище (keyring)".to_string()
        }
        None => match params.keyring.save(&username_value, &password_value) {
            Ok(()) => "системное хранилище (keyring)".to_string(),
            Err(_) => {
                if params.interactive {
                    writeln!(
                        stderr,
                        "предупреждение: системное хранилище учётных данных недоступно"
                    )?;
                    if legacy_path.as_os_str().is_empty() {
                        return setup_error(
                            stderr,
                            "не удалось определить путь ~/.flibusta.cred",
                            Some("задайте домашний каталог или используйте системный keyring"),
                        );
                    }
                    let question = format!(
                        "Записать пароль в файл {} с правами 0600? [y/N]: ",
                        legacy_path.display()
                    );
                    let Some(answer) = prompt.line(&question)? else {
                        return setup_error(stderr, "пароль не сохранён: ввод отменён", None);
                    };
                    if !matches!(
                        answer.trim().to_ascii_lowercase().as_str(),
                        "y" | "yes" | "д" | "да"
                    ) {
                        return setup_error(
                            stderr,
                            "пароль не сохранён: файловое хранение не подтверждено",
                            Some("используйте --credential-store file для явного файлового режима"),
                        );
                    }
                    if let Err(error) =
                        save_legacy_file(&legacy_path, &username_value, &password_value)
                    {
                        return setup_error(
                            stderr,
                            format!("не удалось сохранить пароль в файл: {error}"),
                            Some("проверьте права на домашний каталог"),
                        );
                    }
                    format!("файл {} (права 0600)", legacy_path.display())
                } else {
                    return setup_error(
                        stderr,
                        "системное хранилище учётных данных недоступно",
                        Some(
                            "повторите с --credential-store file (пароль будет записан в ~/.flibusta.cred с правами 0600)",
                        ),
                    );
                }
            }
        },
    };

    let file_config = FileConfig {
        base_url: Some(base_url.clone()),
        proxy: proxy.clone(),
        library: Some(library_text.clone()),
    };
    if let Err(error) = settings::save_file_config(&params.config_path, &file_config) {
        return setup_error(
            stderr,
            format!("не удалось сохранить настройки: {error}"),
            Some("проверьте права на каталог конфигурации или путь FLIBUSTA_CONFIG"),
        );
    }

    writeln!(stdout, "настройки сохранены")?;
    writeln!(stdout, "зеркало: {base_url}")?;
    writeln!(
        stdout,
        "прокси: {}",
        proxy
            .as_deref()
            .map(config::mask_proxy)
            .unwrap_or_else(|| "не задан".to_string())
    )?;
    writeln!(stdout, "библиотека: {library_text}")?;
    writeln!(stdout, "учётные данные: {store_description}")?;
    writeln!(stdout, "конфиг: {}", params.config_path.display())?;
    stdout.flush()?;
    Ok(0)
}

fn setup_error(
    stderr: &mut impl Write,
    message: impl AsRef<str>,
    hint: Option<&str>,
) -> io::Result<ExitCode> {
    writeln!(stderr, "ошибка: {}", message.as_ref())?;
    if let Some(hint) = hint {
        writeln!(stderr, "подсказка: {hint}")?;
    }
    Ok(EXIT_SETUP_ERROR)
}

fn save_legacy_file(
    path: &std::path::Path,
    username: &str,
    password: &str,
) -> Result<(), credentials::CredentialError> {
    if path.as_os_str().is_empty() {
        return Err(credentials::CredentialError::InvalidValue);
    }
    credentials::FileStore::new(path).save(username, password)
}

fn prompt_username<P: SetupPrompt>(
    prompt: &mut P,
    current: Option<&str>,
    stderr: &mut impl Write,
) -> io::Result<Option<String>> {
    loop {
        let current = current.filter(|value| !value.trim().is_empty());
        let prompt_text = match current {
            Some(value) => format!("Логин Флибусты [{value}]: "),
            None => "Логин Флибусты: ".to_string(),
        };
        let Some(answer) = prompt.line(&prompt_text)? else {
            setup_error(stderr, "ввод логина отменён", None)?;
            return Ok(None);
        };
        let answer = answer.trim();
        if !answer.is_empty() {
            return Ok(Some(answer.to_string()));
        }
        if let Some(current) = current {
            return Ok(Some(current.to_string()));
        }
        writeln!(stderr, "ошибка: логин не может быть пустым")?;
    }
}

fn prompt_base_url<P: SetupPrompt>(
    prompt: &mut P,
    current: &str,
    stderr: &mut impl Write,
) -> io::Result<Option<String>> {
    loop {
        let Some(answer) = prompt.line(&format!("Зеркало [{current}]: "))? else {
            setup_error(stderr, "ввод зеркала отменён", None)?;
            return Ok(None);
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(Some(current.to_string()));
        }
        match config::normalize_base_url(answer) {
            Ok(value) => return Ok(Some(value)),
            Err(error) => {
                writeln!(stderr, "ошибка: {error}")?;
            }
        }
    }
}

fn prompt_proxy<P: SetupPrompt>(
    prompt: &mut P,
    current: Option<&str>,
    stderr: &mut impl Write,
) -> io::Result<Option<Option<String>>> {
    loop {
        let shown = current
            .map(config::mask_proxy)
            .unwrap_or_else(|| "не задан".to_string());
        let Some(answer) = prompt.secret(&format!(
            "Прокси [{shown}] (пусто — оставить, - — отключить): "
        ))?
        else {
            setup_error(stderr, "ввод прокси отменён", None)?;
            return Ok(None);
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(Some(current.map(str::to_string)));
        }
        if answer == "-" {
            return Ok(Some(None));
        }
        match config::normalize_proxy_url(answer) {
            Ok(value) => return Ok(Some(value)),
            Err(_) => {
                writeln!(
                    stderr,
                    "ошибка: некорректный URL прокси (нужен http/https/socks5/socks5h с хостом)"
                )?;
            }
        }
    }
}

fn prompt_library<P: SetupPrompt>(
    prompt: &mut P,
    current: &std::path::Path,
    stderr: &mut impl Write,
) -> io::Result<Option<PathBuf>> {
    loop {
        let Some(answer) = prompt.line(&format!("Папка библиотеки [{}]: ", current.display()))?
        else {
            setup_error(stderr, "ввод пути библиотеки отменён", None)?;
            return Ok(None);
        };
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(Some(current.to_path_buf()));
        }
        let path = PathBuf::from(answer);
        if path.as_os_str().is_empty() {
            writeln!(stderr, "ошибка: путь библиотеки не должен быть пустым")?;
            continue;
        }
        return Ok(Some(path));
    }
}

pub async fn verify_login(
    base: &str,
    proxy: Option<&str>,
    creds: &(String, String),
    transport: Option<Arc<dyn Transport>>,
) -> Result<(), VerifyFailure> {
    let session = match transport {
        Some(custom) => Session::with_transport(base, VERIFY_TIMEOUTS, custom),
        None => Session::new_with_proxy(base, VERIFY_TIMEOUTS, proxy),
    }
    .map_err(|error| VerifyFailure {
        summary: format!(
            "не удалось подготовить проверку входа: {}",
            sanitized_session_error(&error)
        ),
        hint: "проверьте зеркало --base-url, прокси --proxy и их настройки".to_string(),
        retry_credentials: false,
    })?;
    session
        .check_login(creds)
        .await
        .map_err(|error| classify_login_error(&error, base, proxy))
}

fn sanitized_session_error(error: &SessionError) -> String {
    match error.error_code() {
        ErrorCode::CaptchaRequired => "требуется капча".to_string(),
        ErrorCode::CloudflareChallenge => "Cloudflare challenge".to_string(),
        ErrorCode::Forbidden => "доступ запрещён (HTTP 403)".to_string(),
        ErrorCode::RateLimited => "слишком много запросов (HTTP 429)".to_string(),
        ErrorCode::WrongCredentials => "вход отклонён".to_string(),
        ErrorCode::PageTooLarge => "ответ зеркала слишком большой".to_string(),
        _ => match error {
            SessionError::Client(_) => "ошибка HTTP-клиента (зеркало/прокси)".to_string(),
            SessionError::LoginFormNotParsed => "форма входа не разобрана".to_string(),
            SessionError::Status(code) => format!("сервер вернул HTTP {}", code.as_u16()),
            _ => "сетевая ошибка".to_string(),
        },
    }
}

fn classify_login_error(error: &SessionError, base: &str, proxy: Option<&str>) -> VerifyFailure {
    let proxy_note = proxy
        .map(|value| format!(" через прокси {}", config::mask_proxy(value)))
        .unwrap_or_default();
    let code = error.error_code();
    match code {
        ErrorCode::WrongCredentials => VerifyFailure {
            summary: "неверный логин или пароль".to_string(),
            hint: "проверьте учётные данные и повторите ввод".to_string(),
            retry_credentials: true,
        },
        ErrorCode::CaptchaRequired => VerifyFailure {
            summary: format!("зеркало {base}{proxy_note} запросило капчу"),
            hint: error_hint(code).map(str::to_string).unwrap_or_else(|| {
                "откройте зеркало в браузере или смените прокси (--proxy) / зеркало (--base-url)"
                    .to_string()
            }),
            retry_credentials: false,
        },
        ErrorCode::CloudflareChallenge => VerifyFailure {
            summary: format!("зеркало {base}{proxy_note} закрыто Cloudflare/защитой"),
            hint: "попробуйте рабочий прокси (--proxy) или другое зеркало (--base-url)"
                .to_string(),
            retry_credentials: false,
        },
        ErrorCode::Forbidden => VerifyFailure {
            summary: format!("зеркало {base}{proxy_note} отклонило доступ (HTTP 403 Forbidden)"),
            hint: error_hint(code).map(str::to_string).unwrap_or_else(|| {
                "проверьте права аккаунта, прокси (--proxy) или другое зеркало (--base-url)"
                    .to_string()
            }),
            retry_credentials: false,
        },
        ErrorCode::RateLimited => {
            let wait_note = match error {
                SessionError::RateLimited {
                    retry_after: Some(duration),
                } => format!(", повторите через {} с", duration.as_secs().max(1)),
                _ => String::new(),
            };
            VerifyFailure {
                summary: format!(
                    "слишком много запросов к зеркалу {base}{proxy_note} (HTTP 429{wait_note})"
                ),
                hint: error_hint(code).map(str::to_string).unwrap_or_else(|| {
                    "подождите и повторите позже или попробуйте другое зеркало (--base-url)"
                        .to_string()
                }),
                retry_credentials: false,
            }
        }
        ErrorCode::DnsResolution => VerifyFailure {
            summary: format!("DNS: имя зеркала {base}{proxy_note} не разрешается"),
            hint: error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте домен зеркала (--base-url), DNS или --proxy".to_string()),
            retry_credentials: false,
        },
        ErrorCode::TlsError => VerifyFailure {
            summary: format!("TLS: не удалось установить защищённое соединение с {base}{proxy_note}"),
            hint: error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте системное время/сертификаты или смените зеркало".to_string()),
            retry_credentials: false,
        },
        ErrorCode::ConnectTimeout | ErrorCode::ReadTimeout => VerifyFailure {
            summary: format!("таймаут подключения к зеркалу {base}{proxy_note}"),
            hint: error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "повторите позже или попробуйте другой --proxy / --base-url".to_string()),
            retry_credentials: false,
        },
        ErrorCode::ProxyError => VerifyFailure {
            summary: format!("ошибка прокси при подключении к зеркалу {base}{proxy_note}"),
            hint: error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте URL и доступность прокси (--proxy)".to_string()),
            retry_credentials: false,
        },
        ErrorCode::BlockedRedirect => VerifyFailure {
            summary: format!("редирект с зеркала {base}{proxy_note} заблокирован политикой безопасности"),
            hint: error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте зеркало (--base-url) или прокси (--proxy)".to_string()),
            retry_credentials: false,
        },
        ErrorCode::PageTooLarge => VerifyFailure {
            summary: "ответ зеркала превышает допустимый размер".to_string(),
            hint: "проверьте зеркало (--base-url)".to_string(),
            retry_credentials: false,
        },
        _ => match error {
            SessionError::Status(status) if *status == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                VerifyFailure {
                    summary: format!(
                        "зеркало {base}{proxy_note} временно недоступно (HTTP 503)"
                    ),
                    hint: "повторите позже или попробуйте другой прокси (--proxy) / зеркало (--base-url)"
                        .to_string(),
                    retry_credentials: false,
                }
            }
            SessionError::Status(status) => VerifyFailure {
                summary: format!(
                    "сервер вернул HTTP {} при проверке входа",
                    status.as_u16()
                ),
                hint: "проверьте зеркало (--base-url) или повторите позже".to_string(),
                retry_credentials: false,
            },
            SessionError::LoginFormNotParsed => VerifyFailure {
                summary: "не удалось разобрать форму входа на зеркале".to_string(),
                hint: "проверьте зеркало (--base-url) или попробуйте другой прокси (--proxy)"
                    .to_string(),
                retry_credentials: false,
            },
            _ => VerifyFailure {
                summary: format!(
                    "не удалось подключиться к зеркалу {base}{proxy_note} (сеть/DNS/TLS)"
                ),
                hint: error_hint(code).map(str::to_string).unwrap_or_else(|| {
                    "проверьте доступность зеркала и укажите прокси (--proxy) или другое зеркало (--base-url)"
                        .to_string()
                }),
                retry_credentials: false,
            },
        },
    }
}

/// Проверка «сухой» ошибки/подсказки для тестов и переиспользования.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryStore;
    use crate::transport::{
        MockTransport, ResponseMeta, StreamResponse, TextResponse, TransportError,
    };
    use async_trait::async_trait;
    use clap::Parser;
    use std::collections::{HashMap, VecDeque};
    use std::path::Path;

    const LOGIN_FORM: &str =
        r#"<form><input name="form_build_id" value="fixture"><input name="pass"></form>"#;
    const LOGOUT: &str = r#"<a href="/user/logout">Выйти</a>"#;

    struct ScriptedPrompt {
        lines: VecDeque<String>,
        secrets: VecDeque<String>,
    }

    impl ScriptedPrompt {
        fn new(lines: &[&str], secrets: &[&str]) -> Self {
            Self {
                lines: lines.iter().map(|s| s.to_string()).collect(),
                secrets: secrets.iter().map(|s| s.to_string()).collect(),
            }
        }
    }

    impl SetupPrompt for ScriptedPrompt {
        fn line(&mut self, _prompt: &str) -> io::Result<Option<String>> {
            Ok(self.lines.pop_front())
        }

        fn secret(&mut self, _prompt: &str) -> io::Result<Option<String>> {
            Ok(self.secrets.pop_front())
        }
    }

    fn args(parts: &[&str]) -> SetupArgs {
        let mut command = vec!["flibusta-rs", "setup"];
        command.extend_from_slice(parts);
        let cli = crate::Cli::parse_from(command);
        match cli.command {
            Some(crate::cli::Command::Setup(args)) => args,
            _ => panic!("expected setup"),
        }
    }

    fn env_none(_: &str) -> Option<String> {
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        setup_args: &SetupArgs,
        _env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        config_path: &Path,
        provided_password: Option<&str>,
        interactive: bool,
        transport: Option<Arc<dyn Transport>>,
        keyring: &dyn CredentialStore,
        prompt: &mut impl SetupPrompt,
    ) -> (ExitCode, String, String) {
        let params = SetupParams {
            args: setup_args,
            home: Some(home.to_path_buf()),
            config_path: config_path.to_path_buf(),
            provided_password: provided_password.map(str::to_string),
            interactive,
            transport,
            keyring,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_setup_with(params, prompt, &mut stdout, &mut stderr)
            .await
            .unwrap();
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    fn login_transport(accept: bool) -> MockTransport {
        let base = "http://mock.local";
        let post_body = if accept { LOGOUT } else { LOGIN_FORM };
        MockTransport::new()
            .with_text(
                &format!("{base}/p/login"),
                200,
                LOGIN_FORM.as_bytes().to_vec(),
            )
            .with_text(
                &format!("{base}/p/login?destination=p/login"),
                200,
                post_body.as_bytes().to_vec(),
            )
    }

    #[tokio::test]
    async fn setup_no_verify_saves_config_and_file_credentials_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let keyring = MemoryStore::unavailable();
        let setup_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
            "--base-url",
            "https://flibusta.is",
            "--proxy",
            "socks5://user:SUPERSECRET@proxy.example:1080",
            "--credential-store",
            "file",
            "--no-verify",
        ]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("PASSWORD123"),
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(!out.contains("PASSWORD123"), "{out}");
        assert!(!err.contains("PASSWORD123"), "{err}");
        assert!(!out.contains("SUPERSECRET"), "{out}");
        assert!(!err.contains("SUPERSECRET"), "{err}");
        assert!(out.contains("socks5://proxy.example:1080"), "{out}");
        assert!(!out.contains("user"), "{out}");

        let saved = settings::load_file_config(&config_path).unwrap().unwrap();
        assert_eq!(saved.base_url.as_deref(), Some("https://flibusta.is"));
        assert_eq!(
            saved.proxy.as_deref(),
            Some("socks5://user:SUPERSECRET@proxy.example:1080")
        );
        assert_eq!(
            saved.library.as_deref(),
            Some(dir.path().join("Books").to_str().unwrap())
        );
        let legacy = credentials::FileStore::new(dir.path().join(".flibusta.cred"));
        assert_eq!(
            legacy.load().unwrap(),
            Some(("alice".into(), "PASSWORD123".into()))
        );
        assert_eq!(keyring.saves(), 0);
        let config_text = std::fs::read_to_string(&config_path).unwrap();
        assert!(!config_text.contains("PASSWORD123"));
    }

    #[tokio::test]
    async fn setup_success_with_keyring_and_no_password_leak() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let keyring = MemoryStore::new();
        let setup_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--base-url",
            "http://mock.local",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
        ]);
        let transport = Arc::new(login_transport(true));
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("topsecret"),
            false,
            Some(transport),
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(!out.contains("topsecret") && !err.contains("topsecret"));
        assert_eq!(keyring.saves(), 1);
        assert_eq!(
            keyring.saved().unwrap(),
            ("alice".to_string(), "topsecret".to_string())
        );
        assert!(!dir.path().join(".flibusta.cred").exists());
        assert!(out.contains("keyring"));
        assert!(settings::load_file_config(&config_path).unwrap().is_some());
    }

    #[tokio::test]
    async fn wrong_password_does_not_change_existing_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let before = "base_url = \"https://existing.example\"\nlibrary = \"/existing/Books\"\n";
        std::fs::write(&config_path, before).unwrap();
        let keyring = MemoryStore::new();
        let setup_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--base-url",
            "http://mock.local",
            "--library",
            dir.path().join("NewBooks").to_str().unwrap(),
        ]);
        let transport = Arc::new(login_transport(false));
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("wrong-secret"),
            false,
            Some(transport),
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR, "out={out}\nerr={err}");
        assert!(err.contains("неверный логин или пароль"), "{err}");
        assert!(!out.contains("wrong-secret") && !err.contains("wrong-secret"));
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
        assert_eq!(keyring.saves(), 0);
        assert!(!dir.path().join(".flibusta.cred").exists());
    }

    #[tokio::test]
    async fn cloudflare_and_unreachable_mirror_do_not_save() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let keyring = MemoryStore::new();
        let setup_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--base-url",
            "http://mock.local",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
        ]);
        let cf_transport = Arc::new(MockTransport::new().with_text(
            "http://mock.local/p/login",
            403,
            b"Just a moment... cloudflare".to_vec(),
        ));
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, _out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("secret"),
            false,
            Some(cf_transport),
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR);
        assert!(
            err.contains("Cloudflare") || err.contains("защитой"),
            "{err}"
        );
        assert!(!err.contains("secret"));
        assert!(!config_path.exists());
        assert_eq!(keyring.saves(), 0);

        let dead_transport = Arc::new(MockTransport::new());
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, _out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("secret"),
            false,
            Some(dead_transport),
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR);
        assert!(err.contains("не удалось подключиться"), "{err}");
        assert!(err.contains("--proxy"), "{err}");
        assert!(!config_path.exists());
    }

    #[tokio::test]
    async fn missing_credentials_noninteractive_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "base_url = \"https://keep.example\"\n").unwrap();
        let keyring = MemoryStore::new();
        let setup_args = args(&[
            "--library",
            dir.path().join("Books").to_str().unwrap(),
            "--no-verify",
        ]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, _out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR);
        assert!(
            err.contains("не указан логин") || err.contains("не указан пароль"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "base_url = \"https://keep.example\"\n"
        );
        assert_eq!(keyring.saves(), 0);
        assert!(!dir.path().join(".flibusta.cred").exists());
    }

    #[tokio::test]
    async fn unavailable_keyring_requires_file_flag_noninteractive() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let keyring = MemoryStore::unavailable();
        let setup_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
            "--no-verify",
        ]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, _out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("secret"),
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR);
        assert!(err.contains("--credential-store file"), "{err}");
        assert!(!config_path.exists());
        assert!(!dir.path().join(".flibusta.cred").exists());

        let file_args = args(&[
            "--username",
            "alice",
            "--password-stdin",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
            "--credential-store",
            "file",
            "--no-verify",
        ]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &file_args,
            &env_none,
            dir.path(),
            &config_path,
            Some("secret"),
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(config_path.exists());
        assert!(dir.path().join(".flibusta.cred").exists());
    }

    #[tokio::test]
    async fn repeat_setup_changes_only_proxy_and_keeps_other_values() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        settings::save_file_config(
            &config_path,
            &FileConfig {
                base_url: Some("https://keep.example".into()),
                proxy: Some("http://old-proxy:3128".into()),
                library: Some("/old/Books".into()),
            },
        )
        .unwrap();
        let keyring = MemoryStore::with_credentials("saved-user", "saved-pass");
        let setup_args = args(&["--proxy", "http://new-proxy:3128", "--no-verify"]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(!out.contains("saved-pass") && !err.contains("saved-pass"));
        let saved = settings::load_file_config(&config_path).unwrap().unwrap();
        assert_eq!(saved.base_url.as_deref(), Some("https://keep.example"));
        assert_eq!(saved.proxy.as_deref(), Some("http://new-proxy:3128"));
        assert_eq!(saved.library.as_deref(), Some("/old/Books"));
        assert_eq!(
            keyring.saved().unwrap(),
            ("saved-user".to_string(), "saved-pass".to_string())
        );
    }

    #[tokio::test]
    async fn interactive_wrong_password_reprompts_and_keyring_fallback_asks_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        struct RetryTransport {
            posts: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl Transport for RetryTransport {
            async fn get_text(
                &self,
                url: &str,
                _max_bytes: usize,
            ) -> Result<TextResponse, TransportError> {
                Ok(TextResponse {
                    meta: ResponseMeta {
                        status: 200,
                        headers: HashMap::new(),
                        final_url: url.to_string(),
                        content_length: None,
                    },
                    body: LOGIN_FORM.as_bytes().to_vec(),
                })
            }
            async fn post_form_text(
                &self,
                url: &str,
                _form: &[(String, String)],
                _max_bytes: usize,
            ) -> Result<TextResponse, TransportError> {
                let count = self.posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let body = if count == 1 { LOGIN_FORM } else { LOGOUT };
                Ok(TextResponse {
                    meta: ResponseMeta {
                        status: 200,
                        headers: HashMap::new(),
                        final_url: url.to_string(),
                        content_length: None,
                    },
                    body: body.as_bytes().to_vec(),
                })
            }
            async fn get_stream(
                &self,
                _url: &str,
                _headers: &[(String, String)],
            ) -> Result<StreamResponse, TransportError> {
                unreachable!()
            }
        }

        let setup_args = args(&[
            "--username",
            "alice",
            "--base-url",
            "http://mock.local",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
        ]);
        // interactive: password, base_url not prompted (flag), proxy prompt, library not prompted
        // keyring unavailable -> confirm file fallback.
        let keyring = MemoryStore::unavailable();
        let mut prompt = ScriptedPrompt::new(&["", "y"], &["wrong", "", "right"]);
        let transport = Arc::new(RetryTransport {
            posts: std::sync::atomic::AtomicUsize::new(0),
        });
        let params = SetupParams {
            args: &setup_args,
            home: Some(dir.path().to_path_buf()),
            config_path: config_path.clone(),
            provided_password: None,
            interactive: true,
            transport: Some(transport),
            keyring: &keyring,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_setup_with(params, &mut prompt, &mut stdout, &mut stderr)
            .await
            .unwrap();
        let out = String::from_utf8(stdout).unwrap();
        let err = String::from_utf8(stderr).unwrap();
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(!out.contains("wrong") && !out.contains("right"));
        assert!(!err.contains("right"));
        assert!(dir.path().join(".flibusta.cred").exists());
        let saved = credentials::FileStore::new(dir.path().join(".flibusta.cred"))
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(saved, ("alice".into(), "right".into()));
        assert!(config_path.exists());
    }

    #[tokio::test]
    async fn setup_loopback_preserves_existing_proxy_and_warns() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        settings::save_file_config(
            &config_path,
            &FileConfig {
                base_url: Some("https://keep.example".into()),
                proxy: Some("http://proxy.example:3128".into()),
                library: Some("/old/Books".into()),
            },
        )
        .unwrap();
        let keyring = MemoryStore::with_credentials("alice", "secret");
        let setup_args = args(&["--base-url", "http://127.0.0.1:8080", "--no-verify"]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert!(err.contains("loopback"), "{err}");
        let saved = settings::load_file_config(&config_path).unwrap().unwrap();
        assert_eq!(saved.base_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(saved.proxy.as_deref(), Some("http://proxy.example:3128"));
    }

    #[tokio::test]
    async fn setup_does_not_persist_temporary_env_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        settings::save_file_config(
            &config_path,
            &FileConfig {
                base_url: Some("https://keep.example".into()),
                proxy: Some("http://saved-proxy:3128".into()),
                library: Some("/old/Books".into()),
            },
        )
        .unwrap();
        let env = |key: &str| match key {
            "FLIBUSTA_BASE_URL" => Some("https://temp-env.example".to_string()),
            "FLIBUSTA_PROXY" => Some("http://temp-env-proxy:9999".to_string()),
            "FLIBUSTA_LIBRARY" => Some("/temp/env/Books".to_string()),
            _ => None,
        };
        let keyring = MemoryStore::with_credentials("alice", "secret");
        let setup_args = args(&["--library", "/new/Books", "--no-verify"]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        let saved = settings::load_file_config(&config_path).unwrap().unwrap();
        assert_eq!(saved.base_url.as_deref(), Some("https://keep.example"));
        assert_eq!(saved.proxy.as_deref(), Some("http://saved-proxy:3128"));
        assert_eq!(saved.library.as_deref(), Some("/new/Books"));
    }

    #[tokio::test]
    async fn repeat_setup_preserves_legacy_file_store_without_touching_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        settings::save_file_config(
            &config_path,
            &FileConfig {
                base_url: Some("https://keep.example".into()),
                proxy: Some("http://old-proxy:3128".into()),
                library: Some("/old/Books".into()),
            },
        )
        .unwrap();
        credentials::FileStore::new(dir.path().join(".flibusta.cred"))
            .save("legacy-user", "legacy-pass")
            .unwrap();

        let keyring = MemoryStore::new();
        let setup_args = args(&["--proxy", "http://new-proxy:3128", "--no-verify"]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        assert_eq!(keyring.saves(), 0, "не должно копировать в keyring");
        assert!(out.contains(".flibusta.cred"), "{out}");

        let unavailable = MemoryStore::unavailable();
        let setup_args = args(&["--proxy", "http://newer-proxy:3128", "--no-verify"]);
        let mut prompt = ScriptedPrompt::new(&[], &[]);
        let (code, out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            false,
            None,
            &unavailable,
            &mut prompt,
        )
        .await;
        assert_eq!(code, 0, "out={out}\nerr={err}");
        let saved = settings::load_file_config(&config_path).unwrap().unwrap();
        assert_eq!(saved.proxy.as_deref(), Some("http://newer-proxy:3128"));
    }

    #[tokio::test]
    async fn interactive_eof_in_prompts_aborts_without_saving() {
        for (case, lines, secrets) in [
            ("base_url", vec![], vec!["secret"]),
            ("proxy", vec!["http://mock.local"], vec!["secret"]),
            ("library", vec!["http://mock.local"], vec!["secret", ""]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let config_path = dir.path().join("config.toml");
            let keyring = MemoryStore::new();
            let setup_args = args(&["--username", "alice", "--no-verify"]);
            let mut prompt = ScriptedPrompt::new(&lines, &secrets);
            let (code, _out, err) = run(
                &setup_args,
                &env_none,
                dir.path(),
                &config_path,
                None,
                true,
                None,
                &keyring,
                &mut prompt,
            )
            .await;
            assert_eq!(code, EXIT_SETUP_ERROR, "case={case}: err={err}");
            assert!(err.contains("отменён"), "case={case}: err={err}");
            assert!(!config_path.exists(), "case={case}");
            assert_eq!(keyring.saves(), 0, "case={case}");
        }
    }

    #[tokio::test]
    async fn interactive_stops_after_max_auth_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let keyring = MemoryStore::new();
        let setup_args = args(&[
            "--username",
            "alice",
            "--base-url",
            "http://mock.local",
            "--library",
            dir.path().join("Books").to_str().unwrap(),
        ]);
        // password ("bad1"), proxy ("" — оставить), затем 2 повтора: username + password.
        let mut prompt = ScriptedPrompt::new(&["", ""], &["bad1", "", "bad2", "bad3"]);
        let transport = Arc::new(login_transport(false));
        let (code, _out, err) = run(
            &setup_args,
            &env_none,
            dir.path(),
            &config_path,
            None,
            true,
            Some(transport),
            &keyring,
            &mut prompt,
        )
        .await;
        assert_eq!(code, EXIT_SETUP_ERROR, "{err}");
        assert!(err.contains("превышено число попыток входа (3)"), "{err}");
        assert!(!config_path.exists());
        assert_eq!(keyring.saves(), 0);
    }

    #[test]
    fn classify_login_error_distinguishes_403_cloudflare_captcha_429_503() {
        let base = "https://mock.example";
        let f_403 = classify_login_error(
            &SessionError::Forbidden(reqwest::StatusCode::FORBIDDEN),
            base,
            None,
        );
        assert!(!f_403.retry_credentials);
        assert!(f_403.summary.contains("403"), "{}", f_403.summary);

        let f_cf = classify_login_error(
            &SessionError::Cloudflare(reqwest::StatusCode::FORBIDDEN),
            base,
            None,
        );
        assert!(!f_cf.retry_credentials);
        assert!(f_cf.summary.contains("Cloudflare"), "{}", f_cf.summary);

        let f_cap = classify_login_error(
            &SessionError::Captcha(reqwest::StatusCode::FORBIDDEN),
            base,
            None,
        );
        assert!(!f_cap.retry_credentials);
        assert!(f_cap.summary.contains("капчу"), "{}", f_cap.summary);

        let f_429 = classify_login_error(
            &SessionError::RateLimited {
                retry_after: Some(Duration::from_secs(12)),
            },
            base,
            None,
        );
        assert!(!f_429.retry_credentials);
        assert!(f_429.summary.contains("429"), "{}", f_429.summary);
        assert!(f_429.summary.contains("12"), "{}", f_429.summary);

        let f_503 = classify_login_error(
            &SessionError::Status(reqwest::StatusCode::SERVICE_UNAVAILABLE),
            base,
            None,
        );
        assert!(!f_503.retry_credentials);
        assert!(f_503.summary.contains("503"), "{}", f_503.summary);
    }
}
