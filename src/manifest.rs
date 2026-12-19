//! Разбор отчёта прошлого запуска для `--from-report` и `--check`.
//!
//! Поддерживаются оба формата, которые пишет сам загрузчик: JSONL
//! (строка на книгу, строки ошибок запросов, финальная сводка) и единый
//! JSON-объект (`books` + `query_errors`), а также JSON-массив книг.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

use serde_json::Value;

use crate::resolve::Candidate;

/// Одна книга из прошлого отчёта (поля, достаточные для манифеста).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestBook {
    pub id: u64,
    pub status: String,
    pub title: String,
    pub author: Option<String>,
    pub bytes: Option<u64>,
    pub sha256: Option<String>,
    pub path: Option<String>,
}

/// Разобранный отчёт: книги и сырые запросы, которые не разрешились.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedReport {
    pub books: Vec<ManifestBook>,
    pub query_errors: Vec<String>,
}

fn opt_nonempty_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn book_from_value(value: &Value) -> Option<ManifestBook> {
    let id = value.get("id")?.as_u64().filter(|&id| id > 0)?;
    Some(ManifestBook {
        id,
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        author: opt_nonempty_str(value, "author"),
        bytes: value.get("bytes").and_then(Value::as_u64),
        sha256: opt_nonempty_str(value, "sha256"),
        path: value
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    })
}

fn collect_book_list(values: &[Value], parsed: &mut ParsedReport) -> Result<(), String> {
    for value in values {
        let book = book_from_value(value)
            .ok_or_else(|| "некорректная запись книги в отчёте".to_string())?;
        parsed.books.push(book);
    }
    Ok(())
}

fn collect_query_errors(value: &Value, parsed: &mut ParsedReport) -> Result<(), String> {
    let list = value
        .as_array()
        .ok_or_else(|| "поле query_errors должно быть массивом".to_string())?;
    for item in list {
        let query = item
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| "некорректная запись query_errors в отчёте".to_string())?;
        parsed.query_errors.push(query.to_string());
    }
    Ok(())
}

fn is_summary_object(map: &serde_json::Map<String, Value>) -> bool {
    map.get("mode").and_then(Value::as_str) == Some("check")
        || (map.get("total").is_some_and(Value::is_u64)
            && (map.contains_key("ok")
                || map.contains_key("exists")
                || map.contains_key("failed")
                || map.contains_key("unresolved_queries")
                || map.contains_key("login_count")))
}

fn parse_single_json_value(value: &Value, parsed: &mut ParsedReport) -> Result<(), String> {
    match value {
        Value::Array(list) => collect_book_list(list, parsed),
        Value::Object(map) => {
            if map.contains_key("books")
                || map.contains_key("query_errors")
                || map.contains_key("summary")
            {
                if let Some(books) = map.get("books") {
                    let list = books
                        .as_array()
                        .ok_or_else(|| "поле books должно быть массивом".to_string())?;
                    collect_book_list(list, parsed)?;
                }
                if let Some(qerrors) = map.get("query_errors") {
                    collect_query_errors(qerrors, parsed)?;
                }
                if let Some(summary) = map.get("summary") {
                    if !summary.is_object() {
                        return Err("поле summary должно быть объектом".to_string());
                    }
                }
                Ok(())
            } else if map.contains_key("id") {
                let book = book_from_value(value)
                    .ok_or_else(|| "некорректная запись книги в отчёте".to_string())?;
                parsed.books.push(book);
                Ok(())
            } else if let Some(query) = map.get("query").and_then(Value::as_str) {
                parsed.query_errors.push(query.to_string());
                Ok(())
            } else if is_summary_object(map) {
                Ok(())
            } else {
                Err("неизвестная структура JSON в отчёте".to_string())
            }
        }
        _ => Err("отчёт должен быть JSON-объектом, массивом книг или JSONL".to_string()),
    }
}

fn parse_jsonl_value(
    value: &Value,
    parsed: &mut ParsedReport,
    line_number: usize,
) -> Result<(), String> {
    let Value::Object(map) = value else {
        return Err(format!("ожидался JSON-объект в строке {line_number}"));
    };
    if map.contains_key("id") {
        let book = book_from_value(value)
            .ok_or_else(|| format!("некорректная запись книги в строке {line_number}"))?;
        parsed.books.push(book);
    } else if let Some(query) = map.get("query").and_then(Value::as_str) {
        parsed.query_errors.push(query.to_string());
    } else if !is_summary_object(map) {
        return Err(format!(
            "неизвестная структура отчёта в строке {line_number}"
        ));
    }
    Ok(())
}

/// Разбирает текст отчёта любого из поддерживаемых форматов.
pub fn parse_report_text(text: &str) -> Result<ParsedReport, String> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("пустой файл отчёта".to_string());
    }
    let mut parsed = ParsedReport::default();
    // Единый JSON: массив книг или объект с books/query_errors/summary / одна книга.
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        parse_single_json_value(&value, &mut parsed)?;
        return Ok(parsed);
    }
    // JSONL: строка-книга, строка-ошибка запроса; сводка пропускается.
    for (number, line) in trimmed.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|_| format!("некорректный JSON в строке {}", number + 1))?;
        parse_jsonl_value(&value, &mut parsed, number + 1)?;
    }
    Ok(parsed)
}

/// Читает и разбирает файл отчёта (потоково для JSONL).
pub fn load_report(path: &Path) -> Result<ParsedReport, String> {
    let file =
        File::open(path).map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut line_number = 0usize;

    // Ищем первую непустую строку.
    let (first_line, first_no) = loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
        if read == 0 {
            return Err("пустой файл отчёта".to_string());
        }
        line_number += 1;
        let trimmed = if line_number == 1 {
            line.trim_start_matches('\u{feff}').trim()
        } else {
            line.trim()
        };
        if !trimmed.is_empty() {
            break (trimmed.to_string(), line_number);
        }
    };

    let Ok(first_value) = serde_json::from_str::<Value>(&first_line) else {
        // Вероятно, многострочный форматированный JSON или невалидная первая строка.
        let mut rest = "\n".repeat(first_no.saturating_sub(1));
        rest.push_str(&first_line);
        rest.push('\n');
        reader
            .read_to_string(&mut rest)
            .map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
        return parse_report_text(&rest);
    };

    let mut parsed = ParsedReport::default();
    let mut second = None;
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        line_number += 1;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            second = Some((trimmed.to_string(), line_number));
            break;
        }
    }

    let Some((second_line, second_no)) = second else {
        parse_single_json_value(&first_value, &mut parsed)?;
        return Ok(parsed);
    };

    parse_jsonl_value(&first_value, &mut parsed, first_no)?;
    let second_value: Value = serde_json::from_str(&second_line)
        .map_err(|_| format!("некорректный JSON в строке {second_no}"))?;
    parse_jsonl_value(&second_value, &mut parsed, second_no)?;

    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        line_number += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|_| format!("некорректный JSON в строке {line_number}"))?;
        parse_jsonl_value(&value, &mut parsed, line_number)?;
    }

    Ok(parsed)
}

/// Кандидаты для докачки: сначала обновляется актуальный статус по id (поздняя
/// запись перекрывает раннюю), затем при `!all` остаются `failed`, а также
/// `missing`/`invalid` из отчёта `--check`.
/// Порядок первого появления id сохраняется.
pub fn select_for_download(parsed: &ParsedReport, all: bool) -> Vec<Candidate> {
    let mut by_id = HashMap::new();
    let mut order = Vec::new();
    for book in &parsed.books {
        if by_id.insert(book.id, book).is_none() {
            order.push(book.id);
        }
    }
    order
        .into_iter()
        .filter_map(|id| {
            let book = by_id[&id];
            let needed = matches!(book.status.as_str(), "failed" | "missing" | "invalid");
            (all || needed).then(|| Candidate {
                id: book.id,
                title: book.title.clone(),
                author: book.author.clone(),
                order: None,
            })
        })
        .collect()
}

/// Все id из отчёта без повторов (для `--check`).
pub fn all_book_ids(parsed: &ParsedReport) -> Vec<u64> {
    let mut seen = HashSet::new();
    parsed
        .books
        .iter()
        .filter(|book| seen.insert(book.id))
        .map(|book| book.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSONL: &str = r#"{"id":42,"status":"ok","path":"/x42","bytes":1,"attempts":1}
{"id":43,"status":"failed","bytes":0,"attempts":2,"error":"boom","error_kind":"network"}
{"query":"миссинг","error":"ничего не найдено","error_kind":"status"}
{"total":2,"ok":1,"exists":0,"failed":1,"unresolved_queries":1,"login_count":1}
"#;

    #[test]
    fn parses_jsonl_and_selects_failed_or_all() {
        let parsed = parse_report_text(JSONL).unwrap();
        assert_eq!(parsed.books.len(), 2);
        assert_eq!(parsed.query_errors, ["миссинг"]);
        let failed = select_for_download(&parsed, false);
        assert_eq!(failed.iter().map(|b| b.id).collect::<Vec<_>>(), [43]);
        let all = select_for_download(&parsed, true);
        assert_eq!(all.iter().map(|b| b.id).collect::<Vec<_>>(), [42, 43]);
        assert_eq!(all_book_ids(&parsed), [42, 43]);
    }

    #[test]
    fn parses_single_json_report_object_and_array() {
        let object = r#"{"books":[{"id":7,"status":"failed","error_kind":"login"}],"query_errors":[{"query":"q1","error":"e"}],"summary":{"total":1}}"#;
        let parsed = parse_report_text(object).unwrap();
        assert_eq!(parsed.books[0].id, 7);
        assert_eq!(parsed.query_errors, ["q1"]);

        let array =
            r#"[{"id":8,"status":"failed"},{"id":8,"status":"ok"},{"id":9,"status":"exists"}]"#;
        let parsed = parse_report_text(array).unwrap();
        // Дедупликация при выборе: более поздний статус по id перекрывает ранний (failed -> ok).
        assert!(select_for_download(&parsed, false).is_empty());
        assert_eq!(all_book_ids(&parsed), [8, 9]);
    }

    #[test]
    fn rejects_garbage_but_ignores_summary_lines() {
        assert!(parse_report_text("").is_err());
        assert!(parse_report_text("это не json").is_err());
        for scalar in ["123", "true", "null", "\"str\""] {
            assert!(parse_report_text(scalar).is_err(), "{scalar}");
        }
        assert!(parse_report_text(r#"{"foo":1}"#).is_err());
        assert!(parse_report_text(r#"[{"foo":1}]"#).is_err());
        assert!(parse_report_text(r#"{"books":{}}"#).is_err());
        assert!(parse_report_text(r#"{"id":0,"status":"failed"}"#).is_err());
        assert!(parse_report_text(r#"[{"id":0,"status":"ok"}]"#).is_err());
        let only_summary = parse_report_text(r#"{"total":0,"ok":0,"failed":0}"#).unwrap();
        assert!(only_summary.books.is_empty());
    }

    #[test]
    fn parses_json_object_without_books_and_tracks_optional_fields() {
        let no_books = "{\n  \"query_errors\": [{\"query\": \"q1\", \"error\": \"e\"}],\n  \"summary\": {\"total\": 0}\n}";
        let parsed = parse_report_text(no_books).unwrap();
        assert!(parsed.books.is_empty());
        assert_eq!(parsed.query_errors, ["q1"]);

        let jsonl = r#"{"id":8,"status":"ok","title":"Book","author":"Author","bytes":100,"sha256":"abc","path":"/p"}
{"id":9,"status":"exists"}
{"id":8,"status":"failed","title":"Book","author":"Author"}"#;
        let parsed = parse_report_text(jsonl).unwrap();
        assert_eq!(parsed.books[0].author.as_deref(), Some("Author"));
        assert_eq!(parsed.books[0].bytes, Some(100));
        assert_eq!(parsed.books[0].sha256.as_deref(), Some("abc"));
        assert_eq!(parsed.books[0].path.as_deref(), Some("/p"));
        // Поздний failed перекрывает ранний ok, author передаётся в Candidate.
        let selected = select_for_download(&parsed, false);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, 8);
        assert_eq!(selected[0].author.as_deref(), Some("Author"));
    }

    #[test]
    fn load_report_streams_jsonl_and_loads_json() {
        let dir = tempfile::tempdir().unwrap();
        let jsonl_path = dir.path().join("report.jsonl");
        std::fs::write(
            &jsonl_path,
            "\u{feff}{\"id\":1,\"status\":\"failed\"}\n\n{\"id\":1,\"status\":\"ok\"}\n{\"id\":2,\"status\":\"failed\",\"author\":\"Auth\"}\n{\"query\":\"miss\",\"error\":\"e\"}\n{\"total\":2,\"ok\":1,\"failed\":1}\n",
        )
        .unwrap();
        let parsed = load_report(&jsonl_path).unwrap();
        assert_eq!(parsed.query_errors, ["miss"]);
        let selected = select_for_download(&parsed, false);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, 2);
        assert_eq!(selected[0].author.as_deref(), Some("Auth"));

        let pretty_path = dir.path().join("pretty.json");
        std::fs::write(
            &pretty_path,
            "{\n  \"query_errors\": [{\"query\": \"q2\"}],\n  \"summary\": {\"total\": 0}\n}\n",
        )
        .unwrap();
        let parsed_pretty = load_report(&pretty_path).unwrap();
        assert_eq!(parsed_pretty.query_errors, ["q2"]);
    }

    #[test]
    fn parses_jsonl_check_report_and_selects_missing_or_invalid() {
        let check = r#"{"id":42,"status":"present","path":"/a.fb2"}
{"id":43,"status":"invalid","path":"/b.fb2","error":"bad xml"}
{"id":44,"status":"missing"}
{"mode":"check","total":3,"present":1,"missing":1,"invalid":1}"#;
        let parsed = parse_report_text(check).unwrap();
        assert_eq!(parsed.books.len(), 3);
        assert!(parsed.query_errors.is_empty());
        let selected = select_for_download(&parsed, false);
        assert_eq!(selected.iter().map(|b| b.id).collect::<Vec<_>>(), [43, 44]);
        let all = select_for_download(&parsed, true);
        assert_eq!(all.iter().map(|b| b.id).collect::<Vec<_>>(), [42, 43, 44]);
    }
}
