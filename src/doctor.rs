//! Самодиагностика `flibusta-rs doctor`.
//!
//! Проверки: конфигурация (включая источники значений), сеть/зеркало (DNS,
//! TCP/TLS, HTTP, Cloudflare, прокси), авторизация и запись в каталог
//! библиотеки. Пароли, userinfo прокси и cookie не попадают в вывод.
//! Код возврата: 0 — нет провалов, 1 — есть `fail`.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;

use crate::{
    cli::DoctorArgs,
    config::{self, Config, SettingSource},
    credentials::{self, CredentialStore, KeyringStore, LoadedCredentials},
    errors::{error_hint, ErrorCode, NetErrorKind},
    session::{is_cloudflare_meta, looks_like_cloudflare_body, Session, SessionError, Timeouts},
    settings,
    transport::{Transport, TransportError},
    ExitCode,
};

const DOCTOR_TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(10),
    per_book: Duration::from_secs(15),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DoctorCheckStatus {
    Ok,
    Fail,
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub status: DoctorCheckStatus,
    pub summary: String,
    /// Всегда присутствует в JSON (null, если подсказки нет).
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorConfigView {
    pub base_url: String,
    /// Маскированный прокси (`схема://хост:порт`) или null.
    pub proxy: Option<String>,
    pub library: String,
    pub credential_source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub config: DoctorConfigView,
}

impl DoctorReport {
    fn exit_code(&self) -> ExitCode {
        if self.ok {
            0
        } else {
            1
        }
    }
}

pub struct DoctorParams<'a> {
    pub args: &'a DoctorArgs,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    pub home: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub transport: Option<Arc<dyn Transport>>,
    pub keyring: &'a dyn CredentialStore,
}

/// Точка входа бинарника: реальные env/HOME/конфиг/keyring.
pub async fn run_doctor(args: &DoctorArgs, output: &mut impl Write) -> io::Result<ExitCode> {
    let env = |key: &str| std::env::var(key).ok();
    let home = std::env::home_dir();
    let config_path = settings::config_path(&env);
    let keyring = KeyringStore;
    let params = DoctorParams {
        args,
        env: &env,
        home,
        config_path,
        transport: None,
        keyring: &keyring,
    };
    run_doctor_with(params, output).await
}

pub async fn run_doctor_with(
    params: DoctorParams<'_>,
    output: &mut impl Write,
) -> io::Result<ExitCode> {
    let args = params.args;
    let resolved = Config::from_options_with_env_home_and_config(
        args.cred.clone(),
        args.library.clone(),
        args.base_url.as_deref(),
        args.proxy.as_deref(),
        |key| (params.env)(key),
        params.home.clone(),
        params.config_path.as_deref(),
    );
    let cfg = match resolved {
        Ok(cfg) => cfg,
        Err(error) => {
            let report = DoctorReport {
                ok: false,
                checks: vec![DoctorCheck {
                    id: "config",
                    status: DoctorCheckStatus::Fail,
                    summary: format!("ошибка конфигурации: {error}"),
                    hint: Some(
                        "исправьте config.toml / FLIBUSTA_* / --base-url, --proxy, --library или выполните setup"
                            .to_string(),
                    ),
                }],
                config: DoctorConfigView {
                    base_url: "не определено".to_string(),
                    proxy: None,
                    library: "не определено".to_string(),
                    credential_source: "none".to_string(),
                },
            };
            return write_report(output, args.json, &report);
        }
    };

    let explicit_cred = if cfg.cred_explicit {
        Some(cfg.cred.as_path())
    } else {
        None
    };
    let (loaded_cred, creds_error): (
        Option<LoadedCredentials>,
        Option<credentials::CredentialError>,
    ) = match credentials::load_credentials(explicit_cred, &cfg.cred, params.keyring) {
        Ok(loaded) => (Some(loaded), None),
        Err(error) => (None, Some(error)),
    };
    let credential_source = match (&loaded_cred, explicit_cred) {
        (Some(loaded), _) => loaded.source.label(),
        (None, Some(path)) => format!("--cred {} (не прочитан)", path.display()),
        (None, None) => "none".to_string(),
    };
    let config_view = DoctorConfigView {
        base_url: cfg.base_url.clone(),
        proxy: cfg.proxy.as_deref().map(config::mask_proxy),
        library: cfg.library.display().to_string(),
        credential_source,
    };

    let mut checks = Vec::new();
    let loopback_proxy_note =
        if config::is_loopback_base(&cfg.base_url) && cfg.sources.proxy != SettingSource::Default {
            " (для loopback прокси отключён)"
        } else {
            ""
        };
    checks.push(DoctorCheck {
        id: "config",
        status: DoctorCheckStatus::Ok,
        summary: format!(
            "конфигурация корректна (источники: зеркало={}, прокси={}, библиотека={}){}",
            cfg.sources.base_url.as_str(),
            cfg.sources.proxy.as_str(),
            cfg.sources.library.as_str(),
            loopback_proxy_note
        ),
        hint: None,
    });

    // Сеть/прокси: один короткий HTTP-запрос к корню зеркала через настроенный
    // маршрут. Ошибки классифицируются строго по типизированным кодам.
    let session = match params.transport.clone() {
        Some(custom) => Session::with_transport(&cfg.base_url, DOCTOR_TIMEOUTS, custom),
        None => Session::new_with_proxy(&cfg.base_url, DOCTOR_TIMEOUTS, cfg.proxy.as_deref()).map(
            |session| match crate::session::default_cookie_file() {
                Some(path) => session.with_cookie_file(path),
                None => session,
            },
        ),
    };
    let mut network_ok = false;
    let session = match session {
        Ok(session) => {
            match probe_mirror(&session, &cfg.base_url).await {
                Ok(_) => {
                    network_ok = true;
                    let proxy_note = cfg
                        .proxy
                        .as_deref()
                        .map(|value| format!(" через прокси {}", config::mask_proxy(value)))
                        .unwrap_or_default();
                    checks.push(DoctorCheck {
                        id: "network",
                        status: DoctorCheckStatus::Ok,
                        summary: format!("зеркало {}{} доступно", cfg.base_url, proxy_note),
                        hint: None,
                    });
                }
                Err(error) => {
                    let (summary, hint) =
                        network_failure(&error, &cfg.base_url, cfg.proxy.as_deref());
                    checks.push(DoctorCheck {
                        id: "network",
                        status: DoctorCheckStatus::Fail,
                        summary,
                        hint: Some(hint),
                    });
                }
            }
            Some(session)
        }
        Err(error) => {
            let (summary, hint) = network_failure(
                &ProbeError::Session(error),
                &cfg.base_url,
                cfg.proxy.as_deref(),
            );
            checks.push(DoctorCheck {
                id: "network",
                status: DoctorCheckStatus::Fail,
                summary,
                hint: Some(hint),
            });
            None
        }
    };

    // Авторизация.
    let auth_check = match (&loaded_cred, explicit_cred) {
        (None, None) => match creds_error.as_ref() {
            Some(error) if !error.is_missing() => DoctorCheck {
                id: "auth",
                status: DoctorCheckStatus::Fail,
                summary: format!("не удалось прочитать учётные данные: {error}"),
                hint: error_hint(error.error_code())
                    .map(str::to_string)
                    .or_else(|| {
                        Some("проверьте --cred <FILE> или выполните flibusta-rs setup".to_string())
                    }),
            },
            _ => DoctorCheck {
                id: "auth",
                status: DoctorCheckStatus::Skip,
                summary: "учётные данные не найдены; вход не проверялся".to_string(),
                hint: Some(
                    "запустите flibusta-rs setup или укажите файл через --cred <FILE>".to_string(),
                ),
            },
        },
        (None, Some(path)) => {
            let error = creds_error
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("файл {} не прочитан", path.display()));
            DoctorCheck {
                id: "auth",
                status: DoctorCheckStatus::Fail,
                summary: format!("не удалось прочитать учётные данные: {error}"),
                hint: Some("проверьте --cred <FILE> или выполните flibusta-rs setup".to_string()),
            }
        }
        (Some(loaded), _) => {
            let warning_note = loaded
                .keyring_warning()
                .map(|w| format!("; предупреждение: {}", w.message))
                .unwrap_or_default();
            let warning_hint = loaded.keyring_warning().and_then(|w| w.hint.clone());
            if !network_ok {
                DoctorCheck {
                    id: "auth",
                    status: DoctorCheckStatus::Skip,
                    summary: format!(
                        "проверка входа пропущена: зеркало/сеть недоступны{warning_note}"
                    ),
                    hint: Some(warning_hint.unwrap_or_else(|| {
                        "сначала устраните проблему из проверки network".to_string()
                    })),
                }
            } else if let Some(session) = session.as_ref() {
                match session.check_login(&loaded.pair()).await {
                    Ok(()) => DoctorCheck {
                        id: "auth",
                        status: DoctorCheckStatus::Ok,
                        summary: format!(
                            "вход выполнен ({}){warning_note}",
                            loaded.source.description()
                        ),
                        hint: warning_hint,
                    },
                    Err(error) => {
                        let (summary, hint) = auth_failure(&error);
                        DoctorCheck {
                            id: "auth",
                            status: DoctorCheckStatus::Fail,
                            summary: format!("{summary}{warning_note}"),
                            hint: Some(hint),
                        }
                    }
                }
            } else {
                DoctorCheck {
                    id: "auth",
                    status: DoctorCheckStatus::Skip,
                    summary: format!(
                        "проверка входа пропущена: HTTP-клиент не создан{warning_note}"
                    ),
                    hint: Some(warning_hint.unwrap_or_else(|| {
                        "сначала устраните проблему из проверки network".to_string()
                    })),
                }
            }
        }
    };
    checks.push(auth_check);

    let library_check = check_library(&cfg.library);
    checks.push(library_check);

    let ok = checks
        .iter()
        .all(|check| check.status != DoctorCheckStatus::Fail);
    let report = DoctorReport {
        ok,
        checks,
        config: config_view,
    };
    write_report(output, args.json, &report)
}

enum ProbeError {
    Transport(TransportError),
    Session(SessionError),
}

async fn probe_mirror(session: &Session, base: &str) -> Result<(), ProbeError> {
    const MAX_ROOT_BYTES: usize = 8 * 1024 * 1024;
    let url = format!("{}/", base.trim_end_matches('/'));
    match session.transport().get_text(&url, MAX_ROOT_BYTES).await {
        Ok(response) => {
            let status = response.meta.status_code();
            if is_cloudflare_meta(status, &response.meta)
                || looks_like_cloudflare_body(&response.body)
            {
                return Err(ProbeError::Session(SessionError::Cloudflare(status)));
            }
            if !response.meta.is_success() {
                return Err(ProbeError::Session(SessionError::Status(status)));
            }
            Ok(())
        }
        Err(error) => Err(ProbeError::Transport(error)),
    }
}

fn network_failure(error: &ProbeError, base: &str, proxy: Option<&str>) -> (String, String) {
    let proxy_note = proxy
        .map(|value| format!(" через прокси {}", config::mask_proxy(value)))
        .unwrap_or_default();
    let default_hint =
        "проверьте прокси (--proxy) и доступность зеркала; укажите другое зеркало (--base-url)"
            .to_string();
    match error {
        ProbeError::Transport(TransportError::BlockedRedirect(_)) => (
            format!("зеркало {base}{proxy_note} перенаправило на недопустимый адрес"),
            "проверьте зеркало (--base-url): редирект заблокирован политикой безопасности"
                .to_string(),
        ),
        ProbeError::Transport(TransportError::TooLarge) => (
            "ответ зеркала превышает допустимый размер".to_string(),
            "проверьте зеркало (--base-url)".to_string(),
        ),
        ProbeError::Transport(TransportError::Io { kind, .. }) => (
            format!("ошибка ввода-вывода при проверке {base}: {}", kind.as_str()),
            error_hint(kind.to_error_code())
                .map(str::to_string)
                .unwrap_or(default_hint),
        ),
        ProbeError::Transport(TransportError::Network { kind, status, .. }) => match kind {
            NetErrorKind::Dns => (
                format!("DNS: имя зеркала {base}{proxy_note} не разрешается"),
                error_hint(ErrorCode::DnsResolution)
                    .map(str::to_string)
                    .unwrap_or(default_hint),
            ),
            NetErrorKind::Tls => (
                format!("TLS: не удалось установить соединение с {base}{proxy_note}"),
                error_hint(ErrorCode::TlsError)
                    .map(str::to_string)
                    .unwrap_or(default_hint),
            ),
            NetErrorKind::ConnectTimeout | NetErrorKind::ReadTimeout => (
                format!("таймаут подключения к зеркалу {base}{proxy_note}"),
                error_hint(kind.to_error_code())
                    .map(str::to_string)
                    .unwrap_or(default_hint),
            ),
            NetErrorKind::Proxy => (
                format!("ошибка прокси при подключении к {base}{proxy_note}"),
                error_hint(ErrorCode::ProxyError)
                    .map(str::to_string)
                    .unwrap_or(default_hint),
            ),
            NetErrorKind::Redirect => (
                format!("зеркало {base}{proxy_note} перенаправило на недопустимый адрес"),
                "проверьте зеркало (--base-url) или прокси (--proxy)".to_string(),
            ),
            NetErrorKind::Reset | NetErrorKind::Truncated | NetErrorKind::Body => (
                format!("соединение с зеркалом {base}{proxy_note} оборвалось"),
                error_hint(kind.to_error_code())
                    .map(str::to_string)
                    .unwrap_or(default_hint),
            ),
            NetErrorKind::Decode | NetErrorKind::Other => {
                let status_note = status
                    .map(|code| format!(" (HTTP {code})"))
                    .unwrap_or_default();
                (
                    format!("не удалось подключиться к зеркалу {base}{proxy_note}{status_note}"),
                    error_hint(kind.to_error_code())
                        .map(str::to_string)
                        .unwrap_or(default_hint),
                )
            }
        },
        ProbeError::Session(session_error) => {
            let code = session_error.error_code();
            match code {
                ErrorCode::CaptchaRequired => (
                    format!("зеркало {base}{proxy_note} запросило капчу"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::CloudflareChallenge => (
                    format!("зеркало {base}{proxy_note} закрыто Cloudflare/защитой"),
                    "попробуйте рабочий прокси (--proxy) или другое зеркало (--base-url)"
                        .to_string(),
                ),
                ErrorCode::Forbidden => (
                    format!("зеркало {base}{proxy_note} ответило HTTP 403 (доступ запрещён)"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::RateLimited => (
                    format!(
                        "зеркало {base}{proxy_note} ответило HTTP 429 (слишком много запросов)"
                    ),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::DnsResolution => (
                    format!("DNS: имя зеркала {base}{proxy_note} не разрешается"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::TlsError => (
                    format!("TLS: не удалось установить соединение с {base}{proxy_note}"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::ConnectTimeout | ErrorCode::ReadTimeout => (
                    format!("таймаут подключения к зеркалу {base}{proxy_note}"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::ProxyError => (
                    format!("ошибка прокси при подключении к {base}{proxy_note}"),
                    error_hint(code).map(str::to_string).unwrap_or(default_hint),
                ),
                ErrorCode::BlockedRedirect => (
                    format!("зеркало {base}{proxy_note} перенаправило на недопустимый адрес"),
                    "проверьте зеркало (--base-url) или прокси (--proxy)".to_string(),
                ),
                ErrorCode::PageTooLarge => (
                    "ответ зеркала превышает допустимый размер".to_string(),
                    "проверьте зеркало (--base-url)".to_string(),
                ),
                _ => match session_error {
                    SessionError::Status(status) => {
                        let code_num = status.as_u16();
                        if code_num == 503 {
                            (
                                format!(
                                    "зеркало {base}{proxy_note} временно недоступно (HTTP 503)"
                                ),
                                "повторите позже или попробуйте другой прокси (--proxy) / зеркало (--base-url)"
                                    .to_string(),
                            )
                        } else if matches!(code_num, 403 | 429) {
                            (
                                format!(
                                    "зеркало {base}{proxy_note} ответило HTTP {code_num} (блокировка/защита)"
                                ),
                                "попробуйте рабочий прокси (--proxy) или другое зеркало (--base-url)"
                                    .to_string(),
                            )
                        } else {
                            (
                                format!("зеркало {base}{proxy_note} ответило HTTP {code_num}"),
                                "проверьте зеркало (--base-url) и повторите".to_string(),
                            )
                        }
                    }
                    SessionError::LoginFormNotParsed => (
                        "форма входа на зеркале не разобрана".to_string(),
                        "проверьте зеркало (--base-url)".to_string(),
                    ),
                    SessionError::LoginRejected => (
                        "вход отклонён зеркалом".to_string(),
                        "проверьте учётные данные (--cred) или выполните setup".to_string(),
                    ),
                    _ => (
                        format!("не удалось подключиться к зеркалу {base}{proxy_note}"),
                        error_hint(code).map(str::to_string).unwrap_or(default_hint),
                    ),
                },
            }
        }
    }
}

fn auth_failure(error: &SessionError) -> (String, String) {
    let code = error.error_code();
    match code {
        ErrorCode::WrongCredentials => (
            "ошибка авторизации: неверный логин или пароль".to_string(),
            "проверьте --cred <FILE> или перезапустите flibusta-rs setup".to_string(),
        ),
        ErrorCode::CaptchaRequired => (
            "зеркало запросило капчу при попытке входа".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "откройте зеркало в браузере или смените --proxy".to_string()),
        ),
        ErrorCode::CloudflareChallenge => (
            "зеркало закрыто Cloudflare/защитой при попытке входа".to_string(),
            "попробуйте рабочий прокси (--proxy) или другое зеркало (--base-url)".to_string(),
        ),
        ErrorCode::Forbidden => (
            "доступ запрещён при попытке входа (HTTP 403)".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте права аккаунта, --base-url или --proxy".to_string()),
        ),
        ErrorCode::RateLimited => (
            "слишком много попыток входа (HTTP 429)".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "подождите и повторите позже".to_string()),
        ),
        ErrorCode::DnsResolution => (
            "не удалось проверить вход: ошибка DNS (имя зеркала не разрешается)".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте домен зеркала, DNS или прокси (--proxy)".to_string()),
        ),
        ErrorCode::TlsError => (
            "не удалось проверить вход: ошибка TLS/сертификата".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте системное время и сертификаты".to_string()),
        ),
        ErrorCode::ConnectTimeout | ErrorCode::ReadTimeout => (
            "не удалось проверить вход: таймаут соединения".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "повторите позже или смените зеркало (--base-url)".to_string()),
        ),
        ErrorCode::ProxyError => (
            "не удалось проверить вход: ошибка прокси".to_string(),
            error_hint(code)
                .map(str::to_string)
                .unwrap_or_else(|| "проверьте URL и доступность прокси (--proxy)".to_string()),
        ),
        ErrorCode::BlockedRedirect => (
            "не удалось проверить вход: редирект заблокирован политикой безопасности".to_string(),
            error_hint(code).map(str::to_string).unwrap_or_else(|| {
                "проверьте зеркало (--base-url) или прокси (--proxy)".to_string()
            }),
        ),
        ErrorCode::PageTooLarge => (
            "ответ зеркала превышает допустимый размер".to_string(),
            "проверьте зеркало (--base-url)".to_string(),
        ),
        _ => match error {
            SessionError::Status(status) if *status == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                (
                    "зеркало временно недоступно при проверке входа (HTTP 503)".to_string(),
                    "повторите позже или попробуйте другой прокси (--proxy) / зеркало (--base-url)"
                        .to_string(),
                )
            }
            SessionError::Status(status) => (
                format!("сервер вернул HTTP {} при проверке входа", status.as_u16()),
                "проверьте зеркало (--base-url) или повторите позже".to_string(),
            ),
            SessionError::LoginFormNotParsed => (
                "не удалось разобрать форму входа на зеркале".to_string(),
                "проверьте зеркало (--base-url)".to_string(),
            ),
            _ => (
                "не удалось проверить вход: сетевая ошибка".to_string(),
                error_hint(code).map(str::to_string).unwrap_or_else(|| {
                    "проверьте доступность зеркала и прокси (--proxy)".to_string()
                }),
            ),
        },
    }
}

fn check_library(library: &Path) -> DoctorCheck {
    let display = library.display().to_string();
    match std::fs::metadata(library) {
        Ok(meta) if !meta.is_dir() => DoctorCheck {
            id: "library",
            status: DoctorCheckStatus::Fail,
            summary: format!("путь библиотеки не является каталогом: {display}"),
            hint: Some("выберите другую папку через --library или setup".to_string()),
        },
        Ok(_) => {
            let probe = tempfile::Builder::new()
                .prefix(".flibusta-doctor-")
                .tempfile_in(library);
            match probe {
                Ok(mut file) => match file.write_all(b"ok") {
                    Ok(()) => {
                        // tempfile удаляется на Drop; книг и постоянных файлов не создаём.
                        drop(file);
                        DoctorCheck {
                            id: "library",
                            status: DoctorCheckStatus::Ok,
                            summary: format!("папка библиотеки доступна для записи: {display}"),
                            hint: None,
                        }
                    }
                    Err(error) => DoctorCheck {
                        id: "library",
                        status: DoctorCheckStatus::Fail,
                        summary: format!(
                            "не удалось записать в папку библиотеки {display}: {error}"
                        ),
                        hint: Some(
                            "выберите другую папку через --library или измените права".to_string(),
                        ),
                    },
                },
                Err(error) => {
                    let summary = if error.kind() == io::ErrorKind::PermissionDenied {
                        format!("нет прав на запись в папку библиотеки: {display}")
                    } else {
                        format!("не удалось проверить запись в папку библиотеки {display}: {error}")
                    };
                    DoctorCheck {
                        id: "library",
                        status: DoctorCheckStatus::Fail,
                        summary,
                        hint: Some(
                            "выберите другую папку через --library или измените права на каталог"
                                .to_string(),
                        ),
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => DoctorCheck {
            id: "library",
            status: DoctorCheckStatus::Fail,
            summary: format!("папка библиотеки не найдена: {display}"),
            hint: Some(
                "создайте папку, укажите другую через --library или выполните setup".to_string(),
            ),
        },
        Err(error) => DoctorCheck {
            id: "library",
            status: DoctorCheckStatus::Fail,
            summary: format!("не удалось проверить папку библиотеки {display}: {error}"),
            hint: Some(
                "выберите другую папку через --library или измените права на каталог".to_string(),
            ),
        },
    }
}

fn write_report(
    output: &mut impl Write,
    json: bool,
    report: &DoctorReport,
) -> io::Result<ExitCode> {
    if json {
        serde_json::to_writer_pretty(&mut *output, report)?;
        writeln!(output)?;
        output.flush()?;
    } else {
        for check in &report.checks {
            let label = match check.status {
                DoctorCheckStatus::Ok => "ok",
                DoctorCheckStatus::Fail => "fail",
                DoctorCheckStatus::Skip => "skip",
            };
            writeln!(output, "[{label}] {}: {}", check.id, check.summary)?;
            if let Some(hint) = &check.hint {
                writeln!(output, "  подсказка: {hint}")?;
            }
        }
        writeln!(output, "конфигурация:")?;
        writeln!(output, "  зеркало: {}", report.config.base_url)?;
        writeln!(
            output,
            "  прокси: {}",
            report.config.proxy.as_deref().unwrap_or("не задан")
        )?;
        writeln!(output, "  библиотека: {}", report.config.library)?;
        writeln!(
            output,
            "  учётные данные: {}",
            report.config.credential_source
        )?;
        output.flush()?;
    }
    Ok(report.exit_code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryStore;
    use crate::transport::MockTransport;
    use clap::Parser;
    use serde_json::Value;

    const LOGIN_FORM: &str =
        r#"<form><input name="form_build_id" value="fixture"><input name="pass"></form>"#;
    const LOGOUT: &str = r#"<a href="/user/logout">Выйти</a>"#;

    fn doctor_args(parts: &[&str]) -> DoctorArgs {
        let mut command = vec!["flibusta-rs", "doctor"];
        command.extend_from_slice(parts);
        let cli = crate::Cli::parse_from(command);
        match cli.command {
            Some(crate::cli::Command::Doctor(args)) => args,
            _ => panic!("expected doctor"),
        }
    }

    fn env_none(_: &str) -> Option<String> {
        None
    }

    fn creds_file(dir: &Path) -> PathBuf {
        let path = dir.join("fixture.cred");
        std::fs::write(&path, "FLIBUSTA_USER=alice\nFLIBUSTA_PASS=secret\n").unwrap();
        path
    }

    async fn invoke(
        args: &DoctorArgs,
        env: &(dyn Fn(&str) -> Option<String> + Send + Sync),
        home: &Path,
        config_path: Option<&Path>,
        transport: Option<Arc<dyn Transport>>,
        keyring: &dyn CredentialStore,
    ) -> (ExitCode, String) {
        let params = DoctorParams {
            args,
            env,
            home: Some(home.to_path_buf()),
            config_path: config_path.map(Path::to_path_buf),
            transport,
            keyring,
        };
        let mut output = Vec::new();
        let code = run_doctor_with(params, &mut output).await.unwrap();
        (code, String::from_utf8(output).unwrap())
    }

    fn ok_mirror() -> MockTransport {
        MockTransport::new()
            .with_text("https://mock.example/", 200, b"<html>ok</html>".to_vec())
            .with_text(
                "https://mock.example/p/login",
                200,
                LOGIN_FORM.as_bytes().to_vec(),
            )
            .with_text(
                "https://mock.example/p/login?destination=p/login",
                200,
                LOGOUT.as_bytes().to_vec(),
            )
    }

    #[tokio::test]
    async fn doctor_ok_json_and_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let cred = creds_file(dir.path());
        let args = doctor_args(&[
            "--json",
            "--base-url",
            "https://mock.example",
            "--cred",
            cred.to_str().unwrap(),
            "--library",
            library.to_str().unwrap(),
        ]);
        let keyring = MemoryStore::new();
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &keyring,
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("secret"), "{out}");
        assert!(!out.contains("alice"), "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["config"]["base_url"], "https://mock.example");
        assert_eq!(
            value["config"]["credential_source"],
            format!("--cred {}", cred.display())
        );
        let checks = value["checks"].as_array().unwrap();
        let ids: Vec<&str> = checks
            .iter()
            .map(|check| check["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["config", "network", "auth", "library"]);
        for check in checks {
            assert_eq!(check["status"], "ok", "{check}");
            assert!(check.get("hint").is_some());
        }
        assert_eq!(value["config"]["proxy"], Value::Null);
        assert!(std::fs::read_dir(&library).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn doctor_without_credentials_skips_auth() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let args = doctor_args(&[
            "--json",
            "--base-url",
            "https://mock.example",
            "--library",
            library.to_str().unwrap(),
        ]);
        let keyring = MemoryStore::new();
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &keyring,
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        let auth = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "auth")
            .unwrap();
        assert_eq!(auth["status"], "skip");
        assert!(auth["hint"].as_str().unwrap().contains("setup"));
        assert_eq!(value["config"]["credential_source"], "none");
    }

    #[tokio::test]
    async fn doctor_wrong_password_fails_auth() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let cred = creds_file(dir.path());
        let args = doctor_args(&[
            "--json",
            "--base-url",
            "https://mock.example",
            "--cred",
            cred.to_str().unwrap(),
            "--library",
            library.to_str().unwrap(),
        ]);
        let transport = MockTransport::new()
            .with_text("https://mock.example/", 200, b"ok".to_vec())
            .with_text(
                "https://mock.example/p/login",
                200,
                LOGIN_FORM.as_bytes().to_vec(),
            )
            .with_text(
                "https://mock.example/p/login?destination=p/login",
                200,
                LOGIN_FORM.as_bytes().to_vec(),
            );
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(transport)),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 1, "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], false);
        let auth = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "auth")
            .unwrap();
        assert_eq!(auth["status"], "fail");
        assert!(auth["summary"].as_str().unwrap().contains("авторизации"));
        assert!(!out.contains("secret"));
    }

    #[tokio::test]
    async fn doctor_cloudflare_network_failure_and_json() {
        let env = |key: &str| match key {
            "FLIBUSTA_BASE_URL" => Some("https://blocked.example".to_string()),
            _ => None,
        };
        let args = doctor_args(&["--json"]);
        let transport = MockTransport::new().with_text(
            "https://blocked.example/",
            403,
            b"Just a moment... cloudflare challenge".to_vec(),
        );
        let home = tempfile::tempdir().unwrap();
        let (code, out) = invoke(
            &args,
            &env,
            home.path(),
            None,
            Some(Arc::new(transport)),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 1, "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], false);
        let network = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "network")
            .unwrap();
        assert_eq!(network["status"], "fail");
        assert!(network["summary"].as_str().unwrap().contains("Cloudflare"));
        assert!(network["hint"].as_str().unwrap().contains("--proxy"));
    }

    #[tokio::test]
    async fn doctor_masks_proxy_userinfo_from_json_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "base_url = \"https://mock.example\"\nproxy = \"socks5://user:SUPERSECRET@proxy.example:1080\"\n",
        )
        .unwrap();
        let args = doctor_args(&["--json"]);
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            Some(&config_path),
            Some(Arc::new(ok_mirror())),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("SUPERSECRET"), "{out}");
        assert!(!out.contains("user"), "{out}");
        assert!(out.contains("socks5://proxy.example:1080"), "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["config"]["proxy"], "socks5://proxy.example:1080");
        assert_eq!(value["config"]["library"], library.display().to_string());

        // Текстовый вывод тоже без секрета.
        let text_args = doctor_args(&[]);
        let (code, text) = invoke(
            &text_args,
            &env_none,
            dir.path(),
            Some(&config_path),
            Some(Arc::new(ok_mirror())),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("[ok] network"), "{text}");
        assert!(!text.contains("SUPERSECRET"), "{text}");
        assert!(!text.contains("user"), "{text}");
        assert!(text.contains("socks5://proxy.example:1080"), "{text}");
    }

    #[tokio::test]
    async fn doctor_library_missing_or_file_fails_with_hint() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-dir");
        let file_path = dir.path().join("not-a-dir");
        std::fs::write(&file_path, b"x").unwrap();
        let base_args = ["--json", "--base-url", "https://mock.example", "--cred"];
        let cred = creds_file(dir.path());
        let args = doctor_args(
            &[
                &base_args[..],
                &[
                    cred.to_str().unwrap(),
                    "--library",
                    missing.to_str().unwrap(),
                ],
            ]
            .concat(),
        );
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("не найдена"), "{out}");
        assert!(out.contains("--library"), "{out}");
        assert!(
            !missing.exists(),
            "doctor не должен создавать папку библиотеки"
        );

        let args = doctor_args(
            &[
                &base_args[..],
                &[
                    cred.to_str().unwrap(),
                    "--library",
                    file_path.to_str().unwrap(),
                ],
            ]
            .concat(),
        );
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("не является каталогом"), "{out}");
    }

    #[tokio::test]
    async fn doctor_invalid_config_reports_json_failure() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "base_url = \"ftp://bad\"\n").unwrap();
        let args = doctor_args(&["--json"]);
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            Some(&config_path),
            None,
            &MemoryStore::new(),
        )
        .await;
        assert_eq!(code, 1);
        let value: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["checks"][0]["id"], "config");
        assert_eq!(value["checks"][0]["status"], "fail");
    }

    #[tokio::test]
    async fn doctor_classifies_dns_tls_timeout_via_typed_transport_error() {
        struct ErrorTransport(NetErrorKind);
        #[async_trait::async_trait]
        impl Transport for ErrorTransport {
            async fn get_text(
                &self,
                _url: &str,
                _max_bytes: usize,
            ) -> Result<crate::transport::TextResponse, TransportError> {
                Err(TransportError::Network {
                    kind: self.0,
                    status: None,
                    message: "opaque".to_string(),
                })
            }
            async fn post_form_text(
                &self,
                _url: &str,
                _form: &[(String, String)],
                _max_bytes: usize,
            ) -> Result<crate::transport::TextResponse, TransportError> {
                unreachable!()
            }
            async fn get_stream(
                &self,
                _url: &str,
                _headers: &[(String, String)],
            ) -> Result<crate::transport::StreamResponse, TransportError> {
                unreachable!()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let args = doctor_args(&[
            "--json",
            "--base-url",
            "https://mock.example",
            "--library",
            library.to_str().unwrap(),
        ]);

        for (kind, needle) in [
            (NetErrorKind::Dns, "DNS"),
            (NetErrorKind::Tls, "TLS"),
            (NetErrorKind::ConnectTimeout, "таймаут"),
            (NetErrorKind::ReadTimeout, "таймаут"),
        ] {
            let (code, out) = invoke(
                &args,
                &env_none,
                dir.path(),
                None,
                Some(Arc::new(ErrorTransport(kind))),
                &MemoryStore::new(),
            )
            .await;
            assert_eq!(code, 1, "{kind:?}: {out}");
            let value: Value = serde_json::from_str(&out).unwrap();
            let network = value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|check| check["id"] == "network")
                .unwrap();
            assert_eq!(network["status"], "fail");
            assert!(
                network["summary"].as_str().unwrap().contains(needle),
                "{kind:?}: {network}"
            );
        }
    }

    #[tokio::test]
    async fn doctor_surfaces_keyring_unavailable_and_fallback_warning() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Books");
        std::fs::create_dir(&library).unwrap();
        let args = doctor_args(&[
            "--json",
            "--base-url",
            "https://mock.example",
            "--library",
            library.to_str().unwrap(),
        ]);

        // Без legacy-файла ошибка keyring видна как fail в auth.
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &MemoryStore::unavailable(),
        )
        .await;
        assert_eq!(code, 1, "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        let auth = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "auth")
            .unwrap();
        assert_eq!(auth["status"], "fail", "{auth}");
        assert!(auth["hint"]
            .as_str()
            .unwrap()
            .contains("--credential-store file"));

        // С legacy-файлом вход успешен, но в summary есть предупреждение о fallback.
        std::fs::write(
            dir.path().join(".flibusta.cred"),
            "FLIBUSTA_USER=alice\nFLIBUSTA_PASS=secret\n",
        )
        .unwrap();
        let (code, out) = invoke(
            &args,
            &env_none,
            dir.path(),
            None,
            Some(Arc::new(ok_mirror())),
            &MemoryStore::unavailable(),
        )
        .await;
        assert_eq!(code, 0, "{out}");
        let value: Value = serde_json::from_str(&out).unwrap();
        let auth = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == "auth")
            .unwrap();
        assert_eq!(auth["status"], "ok", "{auth}");
        assert!(
            auth["summary"].as_str().unwrap().contains("предупреждение"),
            "{auth}"
        );
    }
}
