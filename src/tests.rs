//! CLI regressions using generated FB2 documents and a local HTTP server.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use clap::Parser;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Barrier,
    task::JoinHandle,
};

use crate::{run_with as run, run_with_transport, Cli, MockTransport};

const LOGIN_FORM: &str = r#"<form action="/p/login"><input name="form_build_id" value="fixture"><input name="pass"></form>"#;
const LOGOUT_LINK: &str = r#"<a href="/user/logout">Выйти</a>"#;

#[derive(Clone, Copy, PartialEq)]
enum Login {
    Accepted,
    Unauthorized,
    FormReturned,
    ExpireFirstSession,
    RetryFirstDownload,
    SearchRetryOnce,
    SearchLoginPageFirst,
    CloudflareDownload,
    RangeResume,
    IgnoreRange,
    Range416,
    InvalidBook,
    ZipBook,
    CorruptZip,
    AuthorMany,
    AutoAmbiguousAuthor,
}

const SEARCH_RESULTS: &str = r#"<ul><li><a href="/b/42"><b>Книга</b></a></li></ul>"#;

struct Mirror {
    base: String,
    counts: Arc<RequestCounts>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct RequestCounts {
    logins: AtomicUsize,
    downloads: AtomicUsize,
    searches: AtomicUsize,
    range_requests: AtomicUsize,
}

impl Mirror {
    async fn start(mode: Login) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let counts = Arc::new(RequestCounts::default());
        let shared = Arc::clone(&counts);
        let expired_requests = Arc::new(Barrier::new(2));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = Arc::clone(&shared);
                let expired_requests = Arc::clone(&expired_requests);
                tokio::spawn(async move {
                    let _ = respond(stream, mode, &shared, &expired_requests).await;
                });
            }
        });
        Self { base, counts, task }
    }

    fn logins(&self) -> usize {
        self.counts.logins.load(Ordering::SeqCst)
    }

    fn downloads(&self) -> usize {
        self.counts.downloads.load(Ordering::SeqCst)
    }

    fn searches(&self) -> usize {
        self.counts.searches.load(Ordering::SeqCst)
    }

    fn range_requests(&self) -> usize {
        self.counts.range_requests.load(Ordering::SeqCst)
    }
}

fn sample_fb2(id: &str) -> String {
    format!(
        "<FictionBook><description><title-info><author><nickname>Test</nickname></author><book-title>Same title</book-title></title-info></description><body><section><p>Book {id}</p></section></body></FictionBook>"
    )
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buf);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            io::Write::write_all(&mut writer, data).unwrap();
        }
        writer.finish().unwrap();
    }
    buf.into_inner()
}

impl Drop for Mirror {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(
    stream: TcpStream,
    mode: Login,
    counts: &RequestCounts,
    barrier: &Barrier,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut start = String::new();
    if reader.read_line(&mut start).await? == 0 {
        return Ok(());
    }
    let mut parts = start.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(());
    };
    let Some(path) = parts.next() else {
        return Ok(());
    };
    let mut length: usize = 0;
    let mut first_session = false;
    let mut range_header = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("range") {
                range_header = value.trim().to_string();
            }
            if name.eq_ignore_ascii_case("cookie") {
                first_session = value.contains("SESSfixture=1");
            }
        }
    }

    let mut headers = String::new();
    let (status, body): (&str, Vec<u8>) = if method == "POST" && path.starts_with("/p/login") {
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        let login = counts.logins.fetch_add(1, Ordering::SeqCst) + 1;
        match mode {
            Login::Unauthorized => ("401 Unauthorized", LOGIN_FORM.as_bytes().to_vec()),
            Login::FormReturned => ("200 OK", LOGIN_FORM.as_bytes().to_vec()),
            Login::Accepted
            | Login::ExpireFirstSession
            | Login::RetryFirstDownload
            | Login::SearchRetryOnce
            | Login::SearchLoginPageFirst
            | Login::CloudflareDownload
            | Login::RangeResume
            | Login::IgnoreRange
            | Login::Range416
            | Login::InvalidBook
            | Login::ZipBook
            | Login::CorruptZip
            | Login::AuthorMany
            | Login::AutoAmbiguousAuthor => {
                headers = format!("Set-Cookie: SESSfixture={login}; Path=/\r\n");
                ("200 OK", LOGOUT_LINK.as_bytes().to_vec())
            }
        }
    } else if path.starts_with("/p/login") {
        ("200 OK", LOGIN_FORM.as_bytes().to_vec())
    } else if path.starts_with("/booksearch") {
        let search_number = counts.searches.fetch_add(1, Ordering::SeqCst) + 1;
        if mode == Login::AutoAmbiguousAuthor && path.contains("cha=on") {
            (
                "200 OK",
                "<h3>Найденные писатели</h3><ul><li><a href=\"/a/1\">Иван Петров</a></li><li><a href=\"/a/2\">Пётр Иванов</a></li></ul>".as_bytes().to_vec(),
            )
        } else if mode == Login::AutoAmbiguousAuthor && path.contains("chs=on") {
            ("200 OK", b"<html></html>".to_vec())
        } else if mode == Login::AutoAmbiguousAuthor && path.contains("chb=on") {
            ("200 OK", SEARCH_RESULTS.as_bytes().to_vec())
        } else if mode == Login::AuthorMany && path.contains("cha=on") {
            (
                "200 OK",
                "<h3>Найденные писатели</h3><ul><li><a href=\"/a/7\">Автор</a></li></ul>"
                    .as_bytes()
                    .to_vec(),
            )
        } else if mode == Login::SearchRetryOnce && search_number == 1 {
            (
                "503 Service Unavailable",
                "поиск временно недоступен".as_bytes().to_vec(),
            )
        } else if mode == Login::SearchLoginPageFirst && search_number == 1 {
            ("200 OK", LOGIN_FORM.as_bytes().to_vec())
        } else if matches!(mode, Login::SearchRetryOnce | Login::SearchLoginPageFirst) {
            ("200 OK", SEARCH_RESULTS.as_bytes().to_vec())
        } else {
            (
                "503 Service Unavailable",
                "поиск временно недоступен".as_bytes().to_vec(),
            )
        }
    } else if path.starts_with("/a/") {
        (
            "200 OK",
            r#"<div id="author-books"><a href="/b/101">Книга один</a><a href="/b/102">Книга два</a><a href="/b/103">Книга три</a></div>"#.as_bytes().to_vec(),
        )
    } else if let Some(id) = path
        .strip_prefix("/b/")
        .and_then(|path| path.strip_suffix("/download"))
    {
        let downloads = counts.downloads.fetch_add(1, Ordering::SeqCst);
        if !range_header.is_empty() {
            counts.range_requests.fetch_add(1, Ordering::SeqCst);
        }
        let full_book = sample_fb2(id);
        if matches!(mode, Login::RangeResume) && !range_header.is_empty() {
            let start: usize = range_header
                .strip_prefix("bytes=")
                .and_then(|v| v.trim_end_matches('-').parse().ok())
                .unwrap_or(0);
            if let Some(tail) = full_book.as_bytes().get(start..) {
                if !tail.is_empty() {
                    headers = format!(
                        "Content-Range: bytes {start}-{}/{}\r\n",
                        full_book.len() - 1,
                        full_book.len()
                    );
                    ("206 Partial Content", tail.to_vec())
                } else {
                    ("416 Range Not Satisfiable", Vec::new())
                }
            } else {
                ("416 Range Not Satisfiable", Vec::new())
            }
        } else if matches!(mode, Login::RangeResume) && downloads == 0 {
            // Обрыв: обещаем полный Content-Length, шлём половину и закрываем.
            let half = full_book.len() / 2;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                full_book.len(),
                &full_book[..half]
            );
            return reader.into_inner().write_all(response.as_bytes()).await;
        } else if matches!(mode, Login::Range416) && !range_header.is_empty() {
            ("416 Range Not Satisfiable", Vec::new())
        } else if matches!(mode, Login::InvalidBook) {
            ("200 OK", b"not a book".to_vec())
        } else if matches!(mode, Login::ZipBook) {
            let zip_fb2 = format!(
                "<FictionBook><description><title-info><author><nickname>ZipAuthor</nickname></author><book-title>ZipTitle</book-title></title-info></description><body><section><p>Book {id} from zip</p></section></body></FictionBook>"
            );
            let entry_name = format!("{id}.fb2");
            headers = "Content-Type: application/zip\r\n".into();
            (
                "200 OK",
                zip_bytes(&[(entry_name.as_str(), zip_fb2.as_bytes())]),
            )
        } else if matches!(mode, Login::CorruptZip) {
            headers = "Content-Type: application/zip\r\n".into();
            ("200 OK", b"PK\x03\x04corrupted-zip-payload".to_vec())
        } else if matches!(mode, Login::CloudflareDownload) {
            headers = "CF-Ray: test-ray\r\n".into();
            (
                "403 Forbidden",
                b"Just a moment... cloudflare challenge".to_vec(),
            )
        } else if matches!(mode, Login::RetryFirstDownload) && downloads == 0 {
            headers = "Retry-After: 0\r\n".into();
            ("429 Too Many Requests", b"retry later".to_vec())
        } else if matches!(mode, Login::ExpireFirstSession) && first_session {
            barrier.wait().await;
            ("401 Unauthorized", b"session expired".to_vec())
        } else {
            ("200 OK", full_book.into_bytes())
        }
    } else {
        ("404 Not Found", b"missing".to_vec())
    };

    let header = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut stream = reader.into_inner();
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await
}

async fn invoke(base: &str, library: &Path, creds: &Path, args: &[&str]) -> (i32, Value) {
    let options = [
        "flibusta-rs",
        "--library",
        library.to_str().unwrap(),
        "--cred",
        creds.to_str().unwrap(),
        "--report",
        "json",
    ];
    let cli = Cli::parse_from(options.into_iter().chain(args.iter().copied()));
    let mut output = Vec::new();
    let code = tokio::time::timeout(Duration::from_secs(8), run(cli, base, &mut output))
        .await
        .expect("test batch timed out")
        .unwrap();
    (code, serde_json::from_slice(&output).unwrap())
}

fn credentials(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("fixture.cred");
    std::fs::write(&path, "FLIBUSTA_USER=fixture\nFLIBUSTA_PASS=fixture\n").unwrap();
    path
}

#[tokio::test]
async fn numeric_plan_is_offline_and_stdout_is_json() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("not-created");
    let missing_creds = dir.path().join("missing");
    let (code, plan) = invoke(
        "invalid mirror URL",
        &library,
        &missing_creds,
        &["42", "43", "--dry-run", "--max-books", "1"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(plan["books"][0]["id"], 42);
    assert_eq!(plan["total"], 2);
    assert!(!library.exists());
}

#[tokio::test]
async fn failed_login_does_not_count_or_start_downloads() {
    for mode in [Login::Unauthorized, Login::FormReturned] {
        let mirror = Mirror::start(mode).await;
        let dir = tempfile::tempdir().unwrap();
        let (code, report) =
            invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
        assert_eq!(code, 2, "{report}");
        assert_eq!(report["mode"], "fatal", "{report}");
        assert_eq!(report["error_kind"], "login", "{report}");
        assert_eq!(mirror.logins(), 1);
        assert_eq!(mirror.downloads(), 0);
    }
}

#[tokio::test]
async fn partial_search_failure_is_machine_readable_and_nonzero() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["42", "missing", "--title"],
    )
    .await;
    assert_eq!(code, 1);
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(report["summary"]["unresolved_queries"], 1);
    assert_eq!(report["query_errors"][0]["query"], "missing");
    assert_eq!(report["query_errors"][0]["error_kind"], "status");
}

#[tokio::test]
async fn repeat_batch_reuses_distinct_books_without_login_or_network() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["42", "43"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["ok"], 2);
    for id in [42, 43] {
        let path = dir
            .path()
            .join(format!("Test — Same title [flibusta-{id}].fb2"));
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains(&format!("Book {id}")));
    }
    assert_eq!(mirror.logins(), 1);
    assert_eq!(mirror.downloads(), 2);

    let (code, report) = invoke(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["42", "43"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["exists"], 2);
    assert_eq!(report["summary"]["login_count"], 0);
    let books = report["books"].as_array().unwrap();
    assert_eq!(books.len(), 2);
    for book in books {
        assert_eq!(book["status"], "exists");
        assert_eq!(book["attempts"], 0);
    }
}

#[tokio::test]
async fn concurrent_expirations_refresh_the_session_once() {
    let mirror = Mirror::start(Login::ExpireFirstSession).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["42", "43", "--jobs", "2"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["login_count"], 2);
    assert_eq!(report["summary"]["ok"], 2);
    assert_eq!(mirror.logins(), 2);
    assert_eq!(mirror.downloads(), 4);
    for id in [42, 43] {
        let path = dir
            .path()
            .join(format!("Test — Same title [flibusta-{id}].fb2"));
        assert!(path.exists(), "файл {path:?} должен быть на диске");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains(&format!("Book {id}")));
        crate::validate::check_book_file(&path).unwrap();
    }
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn transient_download_error_retries_without_logging_in_again() {
    let mirror = Mirror::start(Login::RetryFirstDownload).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0);
    assert_eq!(report["books"][0]["attempts"], 2);
    assert_eq!(mirror.logins(), 1);
    assert_eq!(mirror.downloads(), 2);
}

#[tokio::test]
async fn transient_search_error_retries_then_succeeds() {
    let mirror = Mirror::start(Login::SearchRetryOnce).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["Книга", "--title"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(mirror.searches(), 2, "503 на поиске: один повтор с успехом");
}

#[tokio::test]
async fn login_page_in_search_results_refreshes_session_and_retries() {
    let mirror = Mirror::start(Login::SearchLoginPageFirst).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["Книга", "--title"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(mirror.searches(), 2);
    assert_eq!(
        mirror.logins(),
        2,
        "логин перед поиском + refresh по login-странице"
    );
}

#[tokio::test]
async fn cloudflare_download_retries_are_limited_and_classified() {
    let mirror = Mirror::start(Login::CloudflareDownload).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 1);
    assert_eq!(report["books"][0]["status"], "failed");
    assert_eq!(report["books"][0]["error_kind"], "cloudflare");
    assert_eq!(
        report["books"][0]["attempts"], 3,
        "первая попытка + 2 CF-ретрая"
    );
    assert_eq!(mirror.downloads(), 3);
}

#[tokio::test]
async fn max_books_exceeded_for_one_query_does_not_cancel_the_batch() {
    let mirror = Mirror::start(Login::AuthorMany).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["42", "Автор", "--author", "--max-books", "2"],
    )
    .await;
    assert_eq!(code, 1);
    assert_eq!(
        report["summary"]["ok"], 1,
        "книга 42 из другого запроса скачана"
    );
    assert_eq!(report["summary"]["unresolved_queries"], 1);
    assert_eq!(report["query_errors"][0]["query"], "Автор");
    assert_eq!(report["query_errors"][0]["error_kind"], "validation");
    assert_eq!(mirror.downloads(), 1);
}

#[tokio::test]
async fn auto_falls_through_from_ambiguous_author_to_title() {
    let mirror = Mirror::start(Login::AutoAmbiguousAuthor).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["Книга"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(mirror.downloads(), 1);
}

#[tokio::test]
async fn jsonl_includes_search_failures_before_the_summary() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let cred = credentials(dir.path());
    let cli = Cli::parse_from([
        "flibusta-rs",
        "--cred",
        cred.to_str().unwrap(),
        "--library",
        dir.path().to_str().unwrap(),
        "--title",
        "42",
        "missing",
    ]);
    let mut output = Vec::new();
    let code = tokio::time::timeout(Duration::from_secs(8), run(cli, &mirror.base, &mut output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code, 1);
    let lines = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["id"], 42);
    assert_eq!(lines[1]["query"], "missing");
    assert_eq!(lines[2]["unresolved_queries"], 1);
}

fn part_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "part"))
        .collect()
}

#[tokio::test]
async fn aborted_download_resumes_with_range_in_same_run() {
    let mirror = Mirror::start(Login::RangeResume).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["books"][0]["attempts"], 2);
    assert_eq!(mirror.downloads(), 2, "обрыв + повтор с Range");
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    let text = std::fs::read_to_string(saved).unwrap();
    assert!(text.contains("Book 42") && text.ends_with("</FictionBook>"));
    assert!(
        part_files(dir.path()).is_empty(),
        "после успеха .part удалён"
    );
}

#[tokio::test]
async fn range_ignored_by_server_truncates_and_redownloads() {
    let mirror = Mirror::start(Login::IgnoreRange).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("book-42.part"), b"XYZ").unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(mirror.downloads(), 1);
    let text =
        std::fs::read_to_string(dir.path().join("Test — Same title [flibusta-42].fb2")).unwrap();
    assert!(text.starts_with("<FictionBook>") && text.ends_with("</FictionBook>"));
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn range_not_satisfiable_restarts_from_zero() {
    let mirror = Mirror::start(Login::Range416).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("book-42.part"), b"stale!").unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(mirror.downloads(), 2, "416 по Range, затем полный запрос");
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn invalid_book_removes_part_after_validation_fatal() {
    let mirror = Mirror::start(Login::InvalidBook).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 1);
    assert_eq!(report["books"][0]["status"], "failed");
    assert_eq!(report["books"][0]["error_kind"], "validation");
    assert!(
        part_files(dir.path()).is_empty(),
        "после фатала валидации .part не остаётся"
    );
}

async fn invoke_text(base: &str, library: &Path, creds: &Path, args: &[&str]) -> (i32, String) {
    let options = [
        "flibusta-rs",
        "--library",
        library.to_str().unwrap(),
        "--cred",
        creds.to_str().unwrap(),
        "--report",
        "json",
    ];
    let cli = Cli::parse_from(options.into_iter().chain(args.iter().copied()));
    let mut output = Vec::new();
    let code = tokio::time::timeout(Duration::from_secs(8), run(cli, base, &mut output))
        .await
        .expect("test batch timed out")
        .unwrap();
    (code, String::from_utf8(output).unwrap())
}

const VALID_FB2: &str = "<FictionBook><description><title-info><author><nickname>Test</nickname></author><book-title>T</book-title></title-info></description><body><p>x</p></body></FictionBook>";

#[tokio::test]
async fn from_report_downloads_only_failed_by_default() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("prev.jsonl");
    std::fs::write(&report, "{\"id\":42,\"status\":\"ok\"}\n{\"id\":43,\"status\":\"failed\",\"error\":\"x\"}\n{\"total\":2,\"ok\":1,\"failed\":1}\n").unwrap();
    let (code, text) = invoke_text(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["books"].as_array().unwrap().len(), 1);
    assert_eq!(value["books"][0]["id"], 43);
    assert_eq!(mirror.downloads(), 1);
}

#[tokio::test]
async fn from_report_all_downloads_every_book_and_json_object_works() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("prev.json");
    std::fs::write(&report, r#"{"books":[{"id":42,"status":"ok"},{"id":43,"status":"failed"}],"query_errors":[],"summary":{"total":2}}"#).unwrap();
    let (code, text) = invoke_text(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &[
            "--from-report",
            report.to_str().unwrap(),
            "--from-report-all",
        ],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["summary"]["ok"], 2);
    assert_eq!(value["books"].as_array().unwrap().len(), 2);
    assert_eq!(mirror.downloads(), 2);
    for id in [42, 43] {
        let path = dir
            .path()
            .join(format!("Test — Same title [flibusta-{id}].fb2"));
        assert!(path.exists(), "файл {path:?} должен быть на диске");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains(&format!("Book {id}")));
        crate::validate::check_book_file(&path).unwrap();
    }
}

#[tokio::test]
async fn from_report_query_errors_are_resolved_again() {
    let mirror = Mirror::start(Login::SearchRetryOnce).await;
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("prev.jsonl");
    std::fs::write(
        &report,
        "{\"query\":\"Книга\",\"error\":\"ничего не найдено\"}\n",
    )
    .unwrap();
    let (code, text) = invoke_text(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["--title", "--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    assert_eq!(mirror.downloads(), 1);
}

#[tokio::test]
async fn check_mode_reports_present_missing_invalid_without_network() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
    std::fs::write(dir.path().join("B — T [flibusta-43].fb2"), b"not a book").unwrap();
    let report = dir.path().join("prev.jsonl");
    std::fs::write(&report, "{\"id\":42,\"status\":\"ok\"}\n{\"id\":43,\"status\":\"failed\"}\n{\"id\":44,\"status\":\"failed\"}\n").unwrap();
    // Невалидный базовый URL: --check не должен ходить в сеть вообще.
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 1);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "check");
    assert_eq!(value["total"], 3);
    assert_eq!(value["present"], 1);
    assert_eq!(value["missing"], 1);
    assert_eq!(value["invalid"], 1);
    assert_eq!(value["books"][0]["id"], 42);
    assert_eq!(value["books"][0]["status"], "present");
    assert_eq!(value["books"][1]["id"], 43);
    assert_eq!(value["books"][1]["status"], "invalid");
    assert!(value["books"][1]["path"].as_str().is_some());
    assert!(value["books"][1]["error"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(value["books"][2]["id"], 44);
    assert_eq!(value["books"][2]["status"], "missing");
}

#[tokio::test]
async fn check_without_report_scans_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
    std::fs::write(dir.path().join("zero.fb2"), b"x").unwrap();
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check"],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["total"], 1);
    assert_eq!(value["present"], 1);
    // Нулевой/битый по id файл — invalid.
    std::fs::write(dir.path().join("B — T [flibusta-43].fb2"), b"").unwrap();
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check"],
    )
    .await;
    assert_eq!(code, 1);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["total"], 2);
    assert_eq!(value["present"], 1);
    assert_eq!(value["missing"], 0);
    assert_eq!(value["invalid"], 1);
}

#[tokio::test]
async fn check_nonexistent_library_is_a_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-library");
    let (code, text) = invoke_text(
        "invalid mirror URL",
        &missing,
        &dir.path().join("missing.cred"),
        &["--check"],
    )
    .await;
    assert_eq!(code, 2, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "fatal");
    assert_eq!(value["error_kind"], "storage");
}

#[tokio::test]
async fn check_filter_outside_manifest_is_reported_missing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
    let report = dir.path().join("prev.jsonl");
    std::fs::write(
        &report,
        "{\"id\":42,\"status\":\"ok\"}\n{\"id\":43,\"status\":\"failed\"}\n",
    )
    .unwrap();
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing.cred"),
        &["--check", "--from-report", report.to_str().unwrap(), "999"],
    )
    .await;
    assert_eq!(code, 1, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["total"], 1);
    assert_eq!(value["missing"], 1);
    assert_eq!(value["books"][0]["id"], 999);
    assert_eq!(value["books"][0]["status"], "missing");
}

#[tokio::test]
async fn no_query_and_no_flags_is_config_error() {
    let dir = tempfile::tempdir().unwrap();
    let (code, _) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &[],
    )
    .await;
    assert_eq!(code, 2);
    let (code, _) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--from-report", "/nonexistent/prev.jsonl"],
    )
    .await;
    assert_eq!(code, 2, "нечитаемый файл отчёта — тоже код 2");
}

#[tokio::test]
async fn sha256_of_saved_book_is_in_report() {
    use sha2::{Digest, Sha256};
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    let bytes = std::fs::read(&saved).unwrap();
    let expected: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(report["books"][0]["sha256"], expected);
    // Повторный запуск: книга уже есть, sha256 не печатается.
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0);
    assert_eq!(report["books"][0]["status"], "exists");
    assert!(report["books"][0].get("sha256").is_none());
}

#[tokio::test]
async fn early_fatals_emit_single_fatal_json_in_json_mode() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let (code, text) = invoke_text("invalid mirror URL", dir.path(), &missing, &[]).await;
    assert_eq!(code, 2);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "fatal");
    assert_eq!(value["error_kind"], "validation");

    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &missing,
        &["42", "--base-url", "ftp://mirror"],
    )
    .await;
    assert_eq!(code, 2);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "fatal");

    // Прокси с секретом в URL не должен утечь ни в stdout, ни в ошибку.
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &missing,
        &["42", "--proxy", "http://user:SUPERSECRET@bad url"],
    )
    .await;
    assert_eq!(code, 2);
    assert!(!text.contains("SUPERSECRET"), "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "fatal");
}

#[tokio::test]
async fn zip_archive_downloads_extracts_and_validates_end_to_end() {
    use sha2::{Digest, Sha256};

    let mirror = Mirror::start(Login::ZipBook).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(report["books"][0]["status"], "ok");

    let saved = dir.path().join("ZipAuthor — ZipTitle [flibusta-42].fb2");
    assert!(saved.exists(), "распакованный FB2 должен лежать на диске");
    let bytes = std::fs::read(&saved).unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(text.starts_with("<FictionBook>") && text.contains("Book 42 from zip"));
    crate::validate::check_book_file(&saved).unwrap();

    let expected_sha: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(report["books"][0]["sha256"], expected_sha);
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn corrupt_zip_archive_fails_and_removes_part_file() {
    let mirror = Mirror::start(Login::CorruptZip).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["books"][0]["status"], "failed");
    assert_eq!(report["books"][0]["error_kind"], "validation");
    assert!(
        part_files(dir.path()).is_empty(),
        "при битом ZIP .part должен быть удалён"
    );
    let has_fb2 = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.path().extension().is_some_and(|x| x == "fb2"));
    assert!(!has_fb2, "при битом ZIP целевой .fb2 не должен создаваться");
}

#[tokio::test]
async fn cross_run_range_resume_completes_existing_part_file() {
    let mirror = Mirror::start(Login::RangeResume).await;
    let dir = tempfile::tempdir().unwrap();
    let full_book = sample_fb2("42");
    let half = full_book.len() / 2;
    std::fs::write(
        dir.path().join("book-42.part"),
        &full_book.as_bytes()[..half],
    )
    .unwrap();

    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(report["books"][0]["status"], "ok");
    assert_eq!(report["books"][0]["attempts"], 1);
    assert_eq!(mirror.downloads(), 1, "должен хватить один 206-запрос");
    assert_eq!(mirror.range_requests(), 1, "клиент обязан отправить Range");

    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), full_book);
    crate::validate::check_book_file(&saved).unwrap();
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn force_overwrites_existing_book_file() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let creds = credentials(dir.path());
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    let old_fb2 = "<FictionBook><description><title-info><author><nickname>Test</nickname></author><book-title>Same title</book-title></title-info></description><body><section><p>OLD CONTENT</p></section></body></FictionBook>";
    std::fs::write(&saved, old_fb2).unwrap();

    // Без --force существующая книга переиспользуется без скачивания.
    let (code, report) = invoke(&mirror.base, dir.path(), &creds, &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["exists"], 1);
    assert_eq!(report["books"][0]["status"], "exists");
    assert_eq!(mirror.downloads(), 0);
    assert!(std::fs::read_to_string(&saved)
        .unwrap()
        .contains("OLD CONTENT"));

    // С --force книга перекачивается и перезаписывается.
    let (code, report) = invoke(&mirror.base, dir.path(), &creds, &["42", "--force"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(report["books"][0]["status"], "ok");
    assert!(report["books"][0].get("sha256").is_some());
    assert_eq!(mirror.downloads(), 1);
    let updated = std::fs::read_to_string(&saved).unwrap();
    assert!(updated.contains("Book 42"));
    assert!(!updated.contains("OLD CONTENT"));
    crate::validate::check_book_file(&saved).unwrap();
}

#[tokio::test]
async fn dest_saves_books_and_checks_inside_custom_subdir() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let creds = credentials(dir.path());

    let (code, report) = invoke(
        &mirror.base,
        dir.path(),
        &creds,
        &["42", "--dest", "Фантастика"],
    )
    .await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(mirror.downloads(), 1);

    let subdir = dir.path().join("Фантастика");
    let saved = subdir.join("Test — Same title [flibusta-42].fb2");
    assert!(
        saved.exists(),
        "книга должна сохраняться в подкаталог --dest"
    );
    assert!(
        !dir.path()
            .join("Test — Same title [flibusta-42].fb2")
            .exists(),
        "книга не должна попадать в корень библиотеки при --dest"
    );
    assert_eq!(
        PathBuf::from(report["books"][0]["path"].as_str().unwrap()),
        saved
    );
    crate::validate::check_book_file(&saved).unwrap();

    // --check --dest должен проверять тот же подкаталог.
    let (code, check_report) = invoke(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "--dest", "Фантастика"],
    )
    .await;
    assert_eq!(code, 0, "{check_report}");
    assert_eq!(check_report["total"], 1);
    assert_eq!(check_report["present"], 1);

    // Недопустимое имя подпапки (например, Windows-зарезервированное CON) — фатал.
    let (code, fatal_report) =
        invoke(&mirror.base, dir.path(), &creds, &["42", "--dest", "CON"]).await;
    assert_eq!(code, 2, "{fatal_report}");
    assert_eq!(fatal_report["mode"], "fatal");
    assert_eq!(fatal_report["error_kind"], "validation");

    // Тот же недопустимый --dest обязан падать и в --dry-run, до плана.
    let (code, dry_report) = invoke(
        &mirror.base,
        dir.path(),
        &creds,
        &["42", "--dest", "CON", "--dry-run"],
    )
    .await;
    assert_eq!(code, 2, "{dry_report}");
    assert_eq!(dry_report["mode"], "fatal");
}

#[tokio::test]
async fn run_with_transport_searches_and_downloads_via_mock_transport() {
    let dir = tempfile::tempdir().unwrap();
    let creds = credentials(dir.path());
    let base = "https://mock.flibusta.test";
    let transport = MockTransport::new()
        .with_text(
            &format!("{base}/p/login"),
            200,
            LOGIN_FORM.as_bytes().to_vec(),
        )
        .with_text(
            &format!("{base}/p/login?destination=p/login"),
            200,
            LOGOUT_LINK.as_bytes().to_vec(),
        )
        .with_text(
            &format!("{base}/booksearch?ask=Book&chb=on"),
            200,
            SEARCH_RESULTS.as_bytes().to_vec(),
        )
        .with_file(
            &format!("{base}/b/42/download"),
            sample_fb2("42").into_bytes(),
        );

    let cli = Cli::parse_from([
        "flibusta-rs",
        "--library",
        dir.path().to_str().unwrap(),
        "--cred",
        creds.to_str().unwrap(),
        "--report",
        "json",
        "--title",
        "Book",
    ]);
    let mut output = Vec::new();
    let code = tokio::time::timeout(
        Duration::from_secs(8),
        run_with_transport(cli, base, Some(Arc::new(transport)), &mut output),
    )
    .await
    .expect("mock transport batch timed out")
    .unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&output));
    let report: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["summary"]["login_count"], 1);
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(report["books"][0]["id"], 42);
    assert_eq!(report["books"][0]["status"], "ok");

    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    assert!(saved.exists());
    assert!(std::fs::read_to_string(&saved).unwrap().contains("Book 42"));
    crate::validate::check_book_file(&saved).unwrap();
}

#[tokio::test]
async fn check_with_positional_queries_filters_and_rejects_non_id() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
    std::fs::write(dir.path().join("B — T [flibusta-43].fb2"), b"broken").unwrap();

    // Фильтрация по позиционным QUERY: битая 43 вне фильтра не попадает в отчёт.
    let (code, report) = invoke(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "42", "/b/44"],
    )
    .await;
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["mode"], "check");
    assert_eq!(report["total"], 2);
    assert_eq!(report["present"], 1);
    assert_eq!(report["missing"], 1);
    assert_eq!(report["invalid"], 0);
    assert_eq!(report["books"][0]["id"], 42);
    assert_eq!(report["books"][0]["status"], "present");
    assert_eq!(report["books"][1]["id"], 44);
    assert_eq!(report["books"][1]["status"], "missing");

    // Нечисловой позиционный QUERY в --check — ранний фатал.
    let (code, fatal) = invoke(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "не книга"],
    )
    .await;
    assert_eq!(code, 2, "{fatal}");
    assert_eq!(fatal["mode"], "fatal");
    assert_eq!(fatal["error_kind"], "validation");
}

fn run_with_isolated_env(test_path: &str, envs: &[(&str, &str)]) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--exact").arg(test_path).arg("--nocapture");
    cmd.env("FLIBUSTA_TEST_ISOLATED_ENV", "1");
    cmd.env_remove("FLIBUSTA_PROXY");
    cmd.env_remove("FLIBUSTA_BASE_URL");
    cmd.env_remove("FLIBUSTA_LIBRARY");
    cmd.env_remove("FLIBUSTA_CONFIG");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("spawn isolated env test");
    assert!(
        output.status.success(),
        "isolated test {test_path} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[tokio::test]
async fn check_with_positional_query_ignores_invalid_env_proxy() {
    if std::env::var_os("FLIBUSTA_TEST_ISOLATED_ENV").is_none() {
        run_with_isolated_env(
            "tests::check_with_positional_query_ignores_invalid_env_proxy",
            &[("FLIBUSTA_PROXY", "ftp://user:SECRET@invalid-proxy")],
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("A — T [flibusta-42].fb2"), VALID_FB2).unwrap();
    std::fs::write(dir.path().join("B — T [flibusta-43].fb2"), b"broken").unwrap();

    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "42"],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    assert!(!text.contains("SECRET"), "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "check");
    assert_eq!(value["total"], 1);
    assert_eq!(value["present"], 1);
    assert_eq!(value["books"][0]["id"], 42);
    assert_eq!(value["books"][0]["status"], "present");

    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing"),
        &["--check", "42", "/b/43"],
    )
    .await;
    assert_eq!(code, 1, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["total"], 2);
    assert_eq!(value["present"], 1);
    assert_eq!(value["invalid"], 1);
}

#[tokio::test]
async fn empty_env_base_url_does_not_override_explicit_base_in_run_with() {
    if std::env::var_os("FLIBUSTA_TEST_ISOLATED_ENV").is_none() {
        run_with_isolated_env(
            "tests::empty_env_base_url_does_not_override_explicit_base_in_run_with",
            &[("FLIBUSTA_BASE_URL", "")],
        );
        return;
    }

    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
    assert_eq!(mirror.logins(), 1);
    assert_eq!(mirror.downloads(), 1);
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    assert!(std::fs::read_to_string(&saved).unwrap().contains("Book 42"));
}

#[tokio::test]
async fn config_base_url_and_library_are_used_by_normal_run() {
    if std::env::var_os("FLIBUSTA_TEST_ISOLATED_ENV").is_none() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        run_with_isolated_env(
            "tests::config_base_url_and_library_are_used_by_normal_run",
            &[("FLIBUSTA_CONFIG", config.to_str().unwrap())],
        );
        return;
    }

    let mirror = Mirror::start(Login::Accepted).await;
    let config_path = std::env::var("FLIBUSTA_CONFIG").unwrap();
    let config_path = std::path::PathBuf::from(config_path);
    let dir = config_path.parent().unwrap();
    let library = dir.join("Books");
    let cred = credentials(dir);
    let config = crate::settings::FileConfig {
        base_url: Some(mirror.base.clone()),
        proxy: None,
        library: Some(library.to_string_lossy().into_owned()),
    };
    std::fs::write(&config_path, toml::to_string_pretty(&config).unwrap()).unwrap();
    let cli = Cli::parse_from([
        "flibusta-rs",
        "--cred",
        cred.to_str().unwrap(),
        "--report",
        "json",
        "42",
    ]);
    let code = tokio::time::timeout(Duration::from_secs(8), crate::run(cli))
        .await
        .expect("normal run timed out")
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(mirror.logins(), 1);
    assert_eq!(mirror.downloads(), 1);
    let saved = library.join("Test — Same title [flibusta-42].fb2");
    assert!(
        saved.is_file(),
        "книга не сохранена в library из config.toml"
    );
}

fn bomless_utf16_fb2(title: &str, little_endian: bool) -> Vec<u8> {
    let xml = format!(
        "<FictionBook><description><title-info><book-title>{title}</book-title></title-info></description><body><p>ok</p></body></FictionBook>"
    );
    xml.encode_utf16()
        .flat_map(|unit| {
            if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            }
        })
        .collect()
}

#[tokio::test]
async fn bomless_utf16_books_download_and_pass_validation() {
    let dir = tempfile::tempdir().unwrap();
    let cred = credentials(dir.path());
    let little = bomless_utf16_fb2("UTF16LE", true);
    let big = bomless_utf16_fb2("UTF16BE", false);
    let transport = MockTransport::new()
        .with_text(
            "http://mock.local/p/login",
            200,
            b"<a href=\"/user/logout\">out</a>".to_vec(),
        )
        .with_file("http://mock.local/b/42/download", little.clone())
        .with_file("http://mock.local/b/43/download", big.clone());
    let cli = Cli::parse_from([
        "flibusta-rs",
        "--library",
        dir.path().to_str().unwrap(),
        "--cred",
        cred.to_str().unwrap(),
        "--report",
        "json",
        "42",
        "43",
    ]);
    let mut out = Vec::new();
    let code = run_with_transport(
        cli,
        "http://mock.local",
        Some(Arc::new(transport)),
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["summary"]["ok"], 2);
    for (index, expected) in [(0usize, little), (1usize, big)] {
        let path = PathBuf::from(value["books"][index]["path"].as_str().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        crate::validate::check_book_file(&path).unwrap();
    }
}

#[tokio::test]
async fn download_rejects_empty_body_consistently_with_check() {
    let dir = tempfile::tempdir().unwrap();
    let cred = credentials(dir.path());
    let empty_body = b"<FictionBook><description><title-info><book-title>Empty</book-title></title-info></description><body/></FictionBook>".to_vec();
    let transport = MockTransport::new()
        .with_text(
            "http://mock.local/p/login",
            200,
            b"<a href=\"/user/logout\">out</a>".to_vec(),
        )
        .with_file("http://mock.local/b/42/download", empty_body);
    let cli = Cli::parse_from([
        "flibusta-rs",
        "--library",
        dir.path().to_str().unwrap(),
        "--cred",
        cred.to_str().unwrap(),
        "--report",
        "json",
        "42",
    ]);
    let mut out = Vec::new();
    let code = run_with_transport(
        cli,
        "http://mock.local",
        Some(Arc::new(transport)),
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["books"][0]["status"], "failed");
    assert_eq!(value["books"][0]["error_kind"], "validation");
    assert!(part_files(dir.path()).is_empty());
    assert!(!std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "fb2")));
}

#[tokio::test]
async fn invalid_200_preserves_existing_part_progress() {
    let mirror = Mirror::start(Login::InvalidBook).await;
    let dir = tempfile::tempdir().unwrap();
    let full = sample_fb2("42");
    let prefix = &full.as_bytes()[..full.len() / 2];
    let part = dir.path().join("book-42.part");
    std::fs::write(&part, prefix).unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["books"][0]["status"], "failed");
    assert_eq!(report["books"][0]["error_kind"], "validation");
    assert_eq!(
        std::fs::read(&part).unwrap(),
        prefix,
        "валидный .part не должен удаляться из-за временного невалидного 200"
    );
    assert!(!dir.path().join("book-42.part.staging").exists());
}

#[tokio::test]
async fn range_416_reuses_complete_part_without_second_download() {
    let mirror = Mirror::start(Login::Range416).await;
    let dir = tempfile::tempdir().unwrap();
    let full = sample_fb2("42");
    std::fs::write(dir.path().join("book-42.part"), &full).unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["books"][0]["status"], "ok");
    assert_eq!(
        mirror.downloads(),
        1,
        "416 на полном .part, повторная загрузка не нужна"
    );
    assert!(part_files(dir.path()).is_empty());
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), full);
    crate::validate::check_book_file(&saved).unwrap();
}

#[tokio::test]
async fn corrupt_existing_book_is_redownloaded_not_reported_exists() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("Bad — Book [flibusta-42].fb2");
    std::fs::write(&bad, b"not a book at all").unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["books"][0]["status"], "ok");
    assert_eq!(mirror.downloads(), 1);
    assert_eq!(
        PathBuf::from(report["books"][0]["path"].as_str().unwrap()),
        bad
    );
    assert!(std::fs::read_to_string(&bad).unwrap().contains("Book 42"));
    crate::validate::check_book_file(&bad).unwrap();
}

#[tokio::test]
async fn from_report_noop_with_only_ok_returns_success() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("prev.json");
    std::fs::write(
        &report,
        r#"{"books":[{"id":42,"status":"ok"}],"query_errors":[],"summary":{"total":1,"ok":1}}"#,
    )
    .unwrap();
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing.cred"),
        &["--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["summary"]["total"], 0);
    assert_eq!(value["summary"]["failed"], 0);

    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &dir.path().join("missing.cred"),
        &["--dry-run", "--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["mode"], "plan");
    assert_eq!(value["total"], 0);
}

#[tokio::test]
async fn from_report_jsonl_check_downloads_missing_and_invalid() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("check.jsonl");
    std::fs::write(
        &report,
        "{\"id\":43,\"status\":\"missing\"}\n{\"id\":44,\"status\":\"invalid\",\"path\":\"/x\",\"error\":\"bad\"}\n{\"mode\":\"check\",\"total\":2,\"present\":0,\"missing\":1,\"invalid\":1}\n",
    )
    .unwrap();
    let (code, text) = invoke_text(
        &mirror.base,
        dir.path(),
        &credentials(dir.path()),
        &["--from-report", report.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["summary"]["ok"], 2);
    assert_eq!(mirror.downloads(), 2);
}

#[tokio::test]
async fn concurrent_runs_same_id_serialize_without_corrupting_part() {
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let cred = credentials(dir.path());
    let (first, second) = tokio::join!(
        invoke(&mirror.base, dir.path(), &cred, &["42"]),
        invoke(&mirror.base, dir.path(), &cred, &["42"]),
    );
    assert_eq!(first.0, 0, "{}", first.1);
    assert_eq!(second.0, 0, "{}", second.1);
    assert_eq!(
        mirror.downloads(),
        1,
        "второй запуск должен увидеть сохранённую книгу под блокировкой"
    );
    let saved = dir.path().join("Test — Same title [flibusta-42].fb2");
    crate::validate::check_book_file(&saved).unwrap();
    assert!(part_files(dir.path()).is_empty());
}

#[tokio::test]
async fn session_without_proxy_ignores_env_http_proxy() {
    if std::env::var_os("FLIBUSTA_TEST_ISOLATED_ENV").is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("tests::session_without_proxy_ignores_env_http_proxy")
            .arg("--nocapture")
            .env("FLIBUSTA_TEST_ISOLATED_ENV", "1")
            .env_remove("FLIBUSTA_PROXY")
            .env_remove("FLIBUSTA_BASE_URL")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("http_proxy", "http://127.0.0.1:1")
            .output()
            .expect("spawn isolated env test");
        assert!(
            output.status.success(),
            "isolated test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    let mirror = Mirror::start(Login::Accepted).await;
    let dir = tempfile::tempdir().unwrap();
    let (code, report) = invoke(&mirror.base, dir.path(), &credentials(dir.path()), &["42"]).await;
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["summary"]["ok"], 1);
}

#[tokio::test]
async fn report_verbose_includes_detail_while_default_omits_it() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");

    // Обычный --report json не содержит поле detail на fatal.
    let (code, text) = invoke_text("invalid mirror URL", dir.path(), &missing, &[]).await;
    assert_eq!(code, 2);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(value.get("detail").is_none(), "{value}");

    // С --report-verbose поле detail появляется на fatal.
    let (code, text) = invoke_text(
        "invalid mirror URL",
        dir.path(),
        &missing,
        &["--report-verbose"],
    )
    .await;
    assert_eq!(code, 2);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(value.get("detail").is_some(), "{value}");
    assert_eq!(value["detail"]["kind"], value["error_kind"]);
    assert!(value["detail"]["code"].as_str().is_some());
    assert!(value["detail"]["category"].as_str().is_some());

    // Для failed-книги без --report-verbose detail отсутствует, с флагом — присутствует.
    let mirror = Mirror::start(Login::InvalidBook).await;
    let cred = credentials(dir.path());
    let (code, report) = invoke(&mirror.base, dir.path(), &cred, &["42"]).await;
    assert_eq!(code, 1);
    assert!(report["books"][0].get("detail").is_none(), "{report}");
    assert!(report["books"][0].get("hint").is_none(), "{report}");

    let (code, report) = invoke(&mirror.base, dir.path(), &cred, &["42", "--report-verbose"]).await;
    assert_eq!(code, 1);
    let detail = &report["books"][0]["detail"];
    assert!(detail.is_object(), "{report}");
    assert_eq!(detail["kind"], report["books"][0]["error_kind"]);
    assert!(detail["code"].as_str().is_some());
    assert!(detail["category"].as_str().is_some());
}
