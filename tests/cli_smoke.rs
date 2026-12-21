//! Интеграционные CLI-проверки бинарника без внешней сети:
//! `--version`, `setup --no-verify --credential-store file` на временном
//! конфиге, повторный `setup` и `doctor --json` против локального HTTP-сервера.

use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

const LOGIN_FORM: &str = r#"<form action="/p/login"><input name="form_build_id" value="fixture"><input name="pass"></form>"#;
const LOGOUT: &str = r#"<a href="/user/logout">Выйти</a>"#;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_flibusta-rs")
}

fn base_command(home: &Path, config: &Path) -> Command {
    let mut cmd = Command::new(binary());
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("FLIBUSTA_CONFIG", config)
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .env_remove("FLIBUSTA_BASE_URL")
        .env_remove("FLIBUSTA_PROXY")
        .env_remove("FLIBUSTA_LIBRARY")
        .current_dir(home);
    cmd
}

fn run_with_stdin(mut cmd: Command, stdin: &str) -> Output {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn flibusta-rs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait flibusta-rs")
}

#[test]
fn version_flag_prints_expected_version() {
    let output = Command::new(binary())
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("0.2.0"), "{stdout}");
}

#[test]
fn help_lists_setup_and_doctor() {
    let output = Command::new(binary())
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("setup"), "{stdout}");
    assert!(stdout.contains("doctor"), "{stdout}");
}

#[test]
fn setup_no_verify_saves_config_and_legacy_credentials_safely() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = dir.path().join("custom-config.toml");
    let library = dir.path().join("Books");

    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--username",
        "smoke-user",
        "--password-stdin",
        "--base-url",
        "https://flibusta.is",
        "--library",
        library.to_str().unwrap(),
        "--no-verify",
        "--credential-store",
        "file",
    ]);
    let output = run_with_stdin(cmd, "SmokeSecret123\n");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("настройки сохранены"), "{stdout}");
    assert!(!stdout.contains("SmokeSecret123"), "{stdout}");
    assert!(!stderr.contains("SmokeSecret123"), "{stderr}");

    let config_text = fs::read_to_string(&config).expect("config.toml создан");
    assert!(config_text.contains("https://flibusta.is"), "{config_text}");
    assert!(config_text.contains("Books"), "{config_text}");
    assert!(!config_text.contains("SmokeSecret123"));
    assert!(!config_text.contains("FLIBUSTA_PASS"));

    let legacy = home.join(".flibusta.cred");
    let legacy_text = fs::read_to_string(&legacy).expect(".flibusta.cred создан");
    assert!(
        legacy_text.contains("FLIBUSTA_USER=smoke-user"),
        "{legacy_text}"
    );
    assert!(
        legacy_text.contains("FLIBUSTA_PASS=SmokeSecret123"),
        "{legacy_text}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&legacy).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Повторный запуск меняет только прокси и сохраняет остальные значения.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--username",
        "smoke-user",
        "--password-stdin",
        "--proxy",
        "http://127.0.0.1:3128",
        "--no-verify",
        "--credential-store",
        "file",
    ]);
    let output = run_with_stdin(cmd, "SmokeSecret123\n");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let updated = fs::read_to_string(&config).unwrap();
    assert!(updated.contains("https://flibusta.is"), "{updated}");
    assert!(updated.contains("Books"), "{updated}");
    assert!(updated.contains("http://127.0.0.1:3128"), "{updated}");
    assert!(!updated.contains("SmokeSecret123"));
    let legacy_text = fs::read_to_string(&legacy).unwrap();
    assert!(legacy_text.contains("FLIBUSTA_USER=smoke-user"));
    assert!(legacy_text.contains("FLIBUSTA_PASS=SmokeSecret123"));
}

#[test]
fn setup_missing_required_data_fails_without_partial_write() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = dir.path().join("config.toml");
    fs::write(&config, "base_url = \"https://keep.example\"\n").unwrap();

    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--username",
        "only-login",
        "--password-stdin",
        "--library",
        dir.path().join("Books").to_str().unwrap(),
        "--no-verify",
        "--credential-store",
        "file",
    ]);
    let output = run_with_stdin(cmd, "");
    assert!(!output.status.success());
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "base_url = \"https://keep.example\"\n"
    );
    assert!(!home.join(".flibusta.cred").exists());
}

struct LocalMirror {
    base: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalMirror {
    fn start() -> Self {
        Self::start_with_password(None)
    }

    fn start_with_password(expected_pass: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_connection(stream, expected_pass.as_deref());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LocalMirror {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn form_decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                ) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn post_form_param(body: &str, name: &str) -> Option<String> {
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if form_decode_component(k) == name {
                return Some(form_decode_component(v));
            }
        }
    }
    None
}

fn handle_connection(mut stream: TcpStream, expected_pass: Option<&str>) -> std::io::Result<()> {
    // На Windows принятый сокет может унаследовать nonblocking от listener;
    // без явного blocking-режима чтение запроса иногда падает с WouldBlock.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut buffer = [0u8; 8192];
    let mut request = Vec::new();
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let (method, path, content_length, header_end) = {
        let text = String::from_utf8_lossy(&request);
        let first_line = text.lines().next().unwrap_or_default();
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut content_length = 0usize;
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
            .unwrap_or(request.len());
        (method, path, content_length, header_end)
    };
    // Дочитываем тело POST, чтобы клиент не получил RST.
    while request.len().saturating_sub(header_end) < content_length {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
    }

    let body = if path == "/" {
        "<html>ok</html>"
    } else if path.starts_with("/p/login") && method == "POST" {
        let req_body = String::from_utf8_lossy(&request[header_end..]);
        match expected_pass {
            Some(expected) => {
                if post_form_param(&req_body, "pass").as_deref() == Some(expected) {
                    LOGOUT
                } else {
                    LOGIN_FORM
                }
            }
            None => LOGOUT,
        }
    } else if path.starts_with("/p/login") {
        LOGIN_FORM
    } else {
        "not found"
    };
    let status = if body == "not found" {
        "404 Not Found"
    } else {
        "200 OK"
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn write_creds(dir: &Path) -> PathBuf {
    let path = dir.join("fixture.cred");
    fs::write(
        &path,
        "FLIBUSTA_USER=smoke-user\nFLIBUSTA_PASS=SmokeSecret123\n",
    )
    .unwrap();
    path
}

#[test]
fn doctor_json_returns_valid_json_and_expected_code_without_external_network() {
    let mirror = LocalMirror::start();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let library = dir.path().join("Books");
    fs::create_dir_all(&library).unwrap();
    let config = dir.path().join("missing-config.toml");
    let cred = write_creds(dir.path());

    let mut cmd = base_command(&home, &config);
    cmd.args([
        "doctor",
        "--json",
        "--base-url",
        &mirror.base,
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
    ]);
    let output = cmd.output().expect("run doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!stdout.contains("SmokeSecret123"), "{stdout}");
    assert!(!stdout.contains("smoke-user"), "{stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("doctor --json валиден");
    assert_eq!(value["ok"], true);
    assert_eq!(value["config"]["base_url"], mirror.base);
    let checks = value["checks"].as_array().expect("checks[]");
    assert_eq!(checks.len(), 4, "{value}");
    let ids: Vec<&str> = checks
        .iter()
        .map(|check| check["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["config", "network", "auth", "library"]);
    for check in checks {
        assert_eq!(check["status"], "ok", "{check}");
    }
    assert!(
        fs::read_dir(&library).unwrap().next().is_none(),
        "doctor не должен оставлять файлы в библиотеке"
    );

    // Флаги верхнего уровня перед подкомандой тоже учитываются.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "--base-url",
        &mirror.base,
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
        "doctor",
        "--json",
    ]);
    let output = cmd.output().expect("run doctor with top-level flags");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Недоступное зеркало (закрытый loopback-порт) даёт валидный JSON и код 1.
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "doctor",
        "--json",
        "--base-url",
        &format!("http://127.0.0.1:{closed_port}"),
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
    ]);
    let output = cmd.output().expect("run doctor unreachable");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("валидный JSON при сбое");
    assert_eq!(value["ok"], false);
    let network = value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["id"] == "network")
        .unwrap();
    assert_eq!(network["status"], "fail");
    assert!(network["hint"].as_str().is_some());
}

#[test]
fn repeat_setup_without_credentials_loopback_proxy_and_env_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = dir.path().join("config.toml");
    let library = dir.path().join("Books");

    // 1. Первичная настройка в файл с паролем, содержащим ведущий и хвостовой пробелы.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--username",
        "smoke-user",
        "--password-stdin",
        "--base-url",
        "https://keep.example",
        "--library",
        library.to_str().unwrap(),
        "--no-verify",
        "--credential-store",
        "file",
    ]);
    let output = run_with_stdin(cmd, " Smoke Secret 123 \n");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // 2. Повторный setup без --username/--password-stdin/--credential-store меняет только proxy,
    //    причём временные FLIBUSTA_* env не должны запекаться в config.toml.
    let mut cmd = base_command(&home, &config);
    cmd.env("FLIBUSTA_BASE_URL", "https://temp-env.example")
        .env("FLIBUSTA_LIBRARY", dir.path().join("TempEnvBooks"))
        .args(["setup", "--proxy", "http://127.0.0.1:3128", "--no-verify"]);
    let output = cmd.output().expect("repeat setup without creds");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let config_text = fs::read_to_string(&config).unwrap();
    assert!(
        config_text.contains("https://keep.example"),
        "{config_text}"
    );
    assert!(!config_text.contains("temp-env.example"), "{config_text}");
    assert!(!config_text.contains("TempEnvBooks"), "{config_text}");
    assert!(
        config_text.contains("http://127.0.0.1:3128"),
        "{config_text}"
    );

    // 3. Loopback base_url не должен стирать сохранённый proxy.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--base-url",
        "http://127.0.0.1:8080",
        "--no-verify",
    ]);
    let output = cmd.output().expect("setup loopback with proxy");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let config_text = fs::read_to_string(&config).unwrap();
    assert!(
        config_text.contains("http://127.0.0.1:8080"),
        "{config_text}"
    );
    assert!(
        config_text.contains("http://127.0.0.1:3128"),
        "{config_text}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("loopback"));

    // 4. Пароль с пробелами доходит до сервера без обрезки (.trim()).
    let mirror = LocalMirror::start_with_password(Some(" Smoke Secret 123 ".to_string()));
    fs::create_dir_all(&library).unwrap();
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "doctor",
        "--json",
        "--base-url",
        &mirror.base,
        "--cred",
        home.join(".flibusta.cred").to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
    ]);
    let output = cmd.output().expect("doctor with spaced password");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn doctor_text_mode_top_level_report_json_and_incompatible_flags() {
    let mirror = LocalMirror::start_with_password(Some("right-pass".to_string()));
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let library = dir.path().join("Books");
    fs::create_dir_all(&library).unwrap();
    let config = dir.path().join("missing-config.toml");
    let cred = dir.path().join("fixture.cred");
    fs::write(
        &cred,
        "FLIBUSTA_USER=smoke-user\nFLIBUSTA_PASS=right-pass\n",
    )
    .unwrap();

    // Текстовый вывод doctor.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "doctor",
        "--base-url",
        &mirror.base,
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
    ]);
    let output = cmd.output().expect("run doctor text");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("[ok] config:"), "{stdout}");
    assert!(stdout.contains("[ok] network:"), "{stdout}");
    assert!(stdout.contains("[ok] auth:"), "{stdout}");
    assert!(stdout.contains("[ok] library:"), "{stdout}");
    assert!(!stdout.contains("right-pass"), "{stdout}");

    // Верхнеуровневый --report json включает JSON для doctor.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "--report",
        "json",
        "--base-url",
        &mirror.base,
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        library.to_str().unwrap(),
        "doctor",
    ]);
    let output = cmd.output().expect("run --report json doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(value["ok"], true);

    // Несовместимые верхнеуровневые флаги возвращают код 2.
    for args in [
        vec!["--dry-run", "setup"],
        vec!["--cred", cred.to_str().unwrap(), "setup"],
        vec!["--dry-run", "doctor"],
    ] {
        let mut cmd = base_command(&home, &config);
        cmd.args(args.clone());
        let output = cmd.output().expect("run incompatible flag");
        assert_eq!(
            output.status.code(),
            Some(2),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Неверный пароль при setup --no-verify=false завершается кодом 2.
    let mut cmd = base_command(&home, &config);
    cmd.args([
        "setup",
        "--username",
        "smoke-user",
        "--password-stdin",
        "--base-url",
        &mirror.base,
        "--library",
        library.to_str().unwrap(),
        "--credential-store",
        "file",
    ]);
    let output = run_with_stdin(cmd, "wrong-pass\n");
    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!config.exists());
}

#[test]
fn tui_non_tty_errors_conflict_and_pipe_auto_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let library = dir.path().join("Books");
    let config = dir.path().join("missing-config.toml");

    // 1. Явный --tui и подкоманда tui в пайпе (без TTY) завершаются кодом 2 с понятной ошибкой.
    for args in [vec!["--tui", "42"], vec!["tui"]] {
        let mut cmd = base_command(&home, &config);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args.clone());
        let output = cmd.output().expect("run --tui non-tty");
        assert_eq!(
            output.status.code(),
            Some(2),
            "args={args:?} stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.trim().is_empty(),
            "args={args:?}: expected error message on stderr"
        );
    }

    // 2. --tui и --no-tui конфликтуют (exit code 2).
    let mut cmd = base_command(&home, &config);
    cmd.args(["--tui", "--no-tui", "42"]);
    let output = cmd.output().expect("run --tui --no-tui");
    assert_eq!(output.status.code(), Some(2));

    // 3. Обычный запуск в пайпе автоматически использует CLI без alt-screen escape.
    let mut cmd = base_command(&home, &config);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "--library",
            library.to_str().unwrap(),
            "--cred",
            dir.path().join("missing.cred").to_str().unwrap(),
            "--dry-run",
            "42",
        ]);
    let output = cmd.output().expect("run pipe auto-fallback");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("\x1b[?1049h"),
        "alt-screen leaked to stdout"
    );
    assert!(
        !stderr.contains("\x1b[?1049h"),
        "alt-screen leaked to stderr"
    );
    let plan: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid JSONL plan");
    assert_eq!(plan["mode"], "plan");
    assert_eq!(plan["total"], 1);
}
