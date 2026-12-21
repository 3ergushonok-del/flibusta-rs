//! Report models, JSON Lines output and summary.

use serde::{Deserialize, Serialize};
use std::io::{self, Write};

use crate::errors::ErrorDetail;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Exists,
    Failed,
}

/// Машинный класс ошибки для автоматики: позволяет строить политику повторов,
/// не парся русский текст поля `error`. Аддитивное поле, старые поля сохранены.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorKind {
    // `Other` — только для совместимого `BookReport::failed` без класса.
    Network,
    Status,
    Cloudflare,
    Validation,
    Login,
    Storage,
    Other,
}

#[derive(Debug, Clone, Serialize)]
pub struct BookReport {
    pub id: u64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub bytes: u64,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
    /// SHA-256 сохранённого FB2 (только для status=ok).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Подробные сведения об ошибке (включаются только при `--report-verbose`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<ErrorDetail>,
}

impl BookReport {
    pub fn ok(id: u64, path: String, bytes: u64, attempts: u32) -> Self {
        Self {
            id,
            status: Status::Ok,
            path: Some(path),
            bytes,
            attempts,
            error: None,
            error_kind: None,
            sha256: None,
            detail: None,
        }
    }

    /// Прикрепляет SHA-256 сохранённого файла к отчёту об успешной закачке.
    pub fn with_sha256(mut self, sha256: Option<String>) -> Self {
        self.sha256 = sha256;
        self
    }

    /// Прикрепляет подробное описание ошибки (для `--report-verbose`).
    pub fn with_detail(mut self, detail: ErrorDetail) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn exists(id: u64, path: String, bytes: u64, attempts: u32) -> Self {
        Self {
            id,
            status: Status::Exists,
            path: Some(path),
            bytes,
            attempts,
            error: None,
            error_kind: None,
            sha256: None,
            detail: None,
        }
    }

    // Совместимый конструктор без указания класса; используется тестами.
    #[allow(dead_code)]
    pub fn failed(id: u64, error: String, attempts: u32) -> Self {
        Self::failed_with_kind(id, error, ErrorKind::Other, attempts)
    }

    pub fn failed_with_kind(id: u64, error: String, kind: ErrorKind, attempts: u32) -> Self {
        Self {
            id,
            status: Status::Failed,
            path: None,
            bytes: 0,
            attempts,
            error: Some(error),
            error_kind: Some(kind),
            sha256: None,
            detail: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct Summary {
    pub total: usize,
    pub ok: usize,
    pub exists: usize,
    pub failed: usize,
    pub unresolved_queries: usize,
    pub login_count: u32,
}

impl Summary {
    pub fn from_reports(
        reports: &[BookReport],
        login_count: u32,
        unresolved_queries: usize,
    ) -> Self {
        let mut s = Summary {
            total: reports.len(),
            login_count,
            unresolved_queries,
            ..Default::default()
        };
        for r in reports {
            match r.status {
                Status::Ok => s.ok += 1,
                Status::Exists => s.exists += 1,
                Status::Failed => s.failed += 1,
            }
        }
        s
    }

    /// Код возврата: 0 — всё успешно, 1 — часть не скачана.
    pub fn exit_code(&self) -> i32 {
        if self.failed == 0 && self.unresolved_queries == 0 {
            0
        } else {
            1
        }
    }
}

#[derive(Debug, Serialize)]
pub struct QueryFailure {
    pub query: String,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<ErrorDetail>,
}

impl QueryFailure {
    pub fn new(query: String, error: String, kind: ErrorKind) -> Self {
        Self {
            query,
            error,
            error_kind: Some(kind),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: ErrorDetail) -> Self {
        self.detail = Some(detail);
        self
    }
}

#[derive(Serialize)]
pub struct DownloadReport<'a> {
    pub books: &'a [BookReport],
    pub query_errors: &'a [QueryFailure],
    pub summary: Summary,
}

/// Статус книги при аудите `--check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Present,
    Missing,
    Invalid,
    IoError,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// Строка аудита `--check` по одной книге.
#[derive(Debug, Serialize)]
pub struct CheckBook {
    pub id: u64,
    pub status: CheckStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
}

/// Итоговая строка аудита `--check` для режима `--report jsonl`.
#[derive(Debug, Serialize)]
pub struct CheckSummary {
    pub mode: &'static str,
    pub total: usize,
    pub present: usize,
    pub missing: usize,
    pub invalid: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub io_errors: usize,
}

/// Итог аудита `--check`: mode=check, счётчики и строки по книгам.
#[derive(Debug, Serialize)]
pub struct CheckReport {
    pub mode: &'static str,
    pub total: usize,
    pub present: usize,
    pub missing: usize,
    pub invalid: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub io_errors: usize,
    pub books: Vec<CheckBook>,
}

impl CheckReport {
    /// Код возврата аудита: 1 при missing/invalid/io_errors.
    pub fn exit_code(&self) -> i32 {
        if self.missing > 0 || self.invalid > 0 || self.io_errors > 0 {
            1
        } else {
            0
        }
    }
}

/// Единый JSON раннего фатала при `--report json`: {mode:fatal,...}, код 2.
#[derive(Debug, Serialize)]
pub struct FatalReport {
    pub mode: &'static str,
    pub error_kind: ErrorKind,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<ErrorDetail>,
}

impl FatalReport {
    pub fn new(error_kind: ErrorKind, error: String) -> Self {
        Self {
            mode: "fatal",
            error_kind,
            error,
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: ErrorDetail) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Запись книги в плане `--dry-run` (развязана с `resolve::Candidate`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlanBook {
    pub id: u64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
}

#[derive(Serialize)]
pub struct Plan<'a> {
    pub mode: &'static str,
    pub total: usize,
    pub books: &'a [PlanBook],
    pub query_errors: &'a [QueryFailure],
}

#[cfg(test)]
/// Строка JSON Lines для одной книги.
pub fn line_json(report: &BookReport) -> String {
    serde_json::to_string(report).unwrap_or_else(|_| "{}".to_string())
}

/// Пишет поток отчёта в указанный writer (по строке на книгу).
pub fn emit_line(w: &mut impl Write, record: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *w, record)?;
    writeln!(w)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_report_has_expected_fields() {
        let r = BookReport::ok(42, "/books/a.fb2".into(), 1024, 1);
        let v: serde_json::Value = serde_json::from_str(&line_json(&r)).unwrap();
        assert_eq!(v["id"], 42);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["bytes"], 1024);
        assert_eq!(v["attempts"], 1);
        assert!(v.get("error").is_none());
    }

    #[test]
    fn failed_report_carries_error() {
        let r = BookReport::failed(7, "timeout".into(), 3);
        let v: serde_json::Value = serde_json::from_str(&line_json(&r)).unwrap();
        assert_eq!(v["status"], "failed");
        assert_eq!(v["error"], "timeout");
        assert!(v.get("path").is_none());
    }

    #[test]
    fn failed_report_carries_error_kind() {
        let r = BookReport::failed_with_kind(7, "cloudflare".into(), ErrorKind::Cloudflare, 3);
        let v: serde_json::Value = serde_json::from_str(&line_json(&r)).unwrap();
        assert_eq!(v["status"], "failed");
        assert_eq!(v["error_kind"], "cloudflare");
        // Ok-отчёты поле не получают.
        let ok = BookReport::ok(1, "/a".into(), 1, 1);
        let v: serde_json::Value = serde_json::from_str(&line_json(&ok)).unwrap();
        assert!(v.get("error_kind").is_none());
        // Ошибки запросов тоже несут класс.
        let q = QueryFailure::new("q".into(), "e".into(), ErrorKind::Network);
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
        assert_eq!(v["error_kind"], "network");
    }

    #[test]
    fn summary_counts_each_status() {
        let reports = vec![
            BookReport::ok(1, "/a".into(), 1, 1),
            BookReport::exists(2, "/b".into(), 1, 1),
            BookReport::failed(3, "x".into(), 1),
        ];
        let s = Summary::from_reports(&reports, 1, 0);
        assert_eq!(s.total, 3);
        assert_eq!(s.ok, 1);
        assert_eq!(s.exists, 1);
        assert_eq!(s.failed, 1);
    }

    #[test]
    fn exit_code_zero_only_when_no_failures() {
        let all_ok = vec![BookReport::ok(1, "/a".into(), 1, 1)];
        assert_eq!(Summary::from_reports(&all_ok, 1, 0).exit_code(), 0);

        let with_fail = vec![
            BookReport::ok(1, "/a".into(), 1, 1),
            BookReport::failed(2, "e".into(), 1),
        ];
        assert_eq!(Summary::from_reports(&with_fail, 1, 0).exit_code(), 1);
    }

    #[test]
    fn report_contains_no_credentials() {
        let r = BookReport::ok(1, "/a".into(), 1, 1);
        let s = line_json(&r);
        assert!(!s.contains("pass"));
        assert!(!s.contains("user"));
        assert!(!s.contains("cookie"));
    }
    #[test]
    fn sha256_only_on_saved_books_and_fatal_shape() {
        let ok = BookReport::ok(1, "/a".into(), 3, 1).with_sha256(Some("ab".repeat(32)));
        let v: serde_json::Value = serde_json::from_str(&line_json(&ok)).unwrap();
        assert_eq!(v["sha256"].as_str().unwrap().len(), 64);
        let plain = BookReport::ok(1, "/a".into(), 3, 1);
        assert!(
            serde_json::from_str::<serde_json::Value>(&line_json(&plain))
                .unwrap()
                .get("sha256")
                .is_none()
        );
        let fatal = FatalReport {
            mode: "fatal",
            error_kind: ErrorKind::Validation,
            error: "boom".into(),
            detail: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&fatal).unwrap()).unwrap();
        assert_eq!(v["mode"], "fatal");
        assert_eq!(v["error_kind"], "validation");
        assert_eq!(v["error"], "boom");
        assert!(v.get("detail").is_none());

        let detail = ErrorDetail::from_code(crate::errors::ErrorCode::RateLimited, "429");
        let verbose_book = BookReport::failed_with_kind(9, "429".into(), ErrorKind::Status, 2)
            .with_detail(detail.clone());
        let bv: serde_json::Value = serde_json::from_str(&line_json(&verbose_book)).unwrap();
        assert_eq!(bv["detail"]["code"], "rate_limited");
        assert_eq!(bv["detail"]["category"], "retryable");
        assert!(bv.get("hint").is_none());

        let verbose_fatal = FatalReport::new(ErrorKind::Login, "bad pass".into()).with_detail(
            ErrorDetail::from_code(crate::errors::ErrorCode::WrongCredentials, "bad pass"),
        );
        let fv: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&verbose_fatal).unwrap()).unwrap();
        assert_eq!(fv["detail"]["code"], "wrong_credentials");
        assert_eq!(fv["detail"]["category"], "user_action_required");

        let verbose_query =
            QueryFailure::new("q".into(), "429".into(), ErrorKind::Status).with_detail(detail);
        let qv: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&verbose_query).unwrap()).unwrap();
        assert_eq!(qv["detail"]["code"], "rate_limited");
    }

    #[test]
    fn check_status_serializes_as_snake_case_and_plan_uses_plan_book() {
        let check = CheckBook {
            id: 42,
            status: CheckStatus::Present,
            path: Some("/books/a.fb2".into()),
            error: None,
            error_kind: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&check).unwrap()).unwrap();
        assert_eq!(v["status"], "present");
        assert!(v.get("error_kind").is_none());

        let missing = CheckBook {
            id: 43,
            status: CheckStatus::Missing,
            path: None,
            error: None,
            error_kind: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&missing).unwrap()).unwrap();
        assert_eq!(v["status"], "missing");

        let invalid = CheckBook {
            id: 44,
            status: CheckStatus::Invalid,
            path: Some("/books/b.fb2".into()),
            error: Some("bad".into()),
            error_kind: Some(ErrorKind::Validation),
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&invalid).unwrap()).unwrap();
        assert_eq!(v["status"], "invalid");
        assert_eq!(v["error_kind"], "validation");

        let io_err = CheckBook {
            id: 45,
            status: CheckStatus::IoError,
            path: Some("/books/c.fb2".into()),
            error: Some("locked".into()),
            error_kind: Some(ErrorKind::Storage),
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&io_err).unwrap()).unwrap();
        assert_eq!(v["status"], "io_error");
        assert_eq!(v["error_kind"], "storage");

        let summary_zero = CheckSummary {
            mode: "check",
            total: 1,
            present: 1,
            missing: 0,
            invalid: 0,
            io_errors: 0,
        };
        let sv: serde_json::Value = serde_json::to_value(&summary_zero).unwrap();
        assert!(sv.get("io_errors").is_none());

        let summary_io = CheckSummary {
            mode: "check",
            total: 1,
            present: 0,
            missing: 0,
            invalid: 0,
            io_errors: 1,
        };
        let sv2: serde_json::Value = serde_json::to_value(&summary_io).unwrap();
        assert_eq!(sv2["io_errors"], 1);

        let plan_books = vec![PlanBook {
            id: 7,
            title: "Книга".into(),
            author: None,
            order: Some(1),
        }];
        let plan = Plan {
            mode: "plan",
            total: 1,
            books: &plan_books,
            query_errors: &[],
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(v["mode"], "plan");
        assert_eq!(v["books"][0]["id"], 7);
        assert_eq!(v["books"][0]["order"], 1);
        assert!(v["books"][0].get("author").is_none());
    }
}
