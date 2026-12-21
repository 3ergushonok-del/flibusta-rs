//! Bounded archive extraction and validation of the complete FB2 document.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::Path,
};

use xml::reader::{ParserConfig2, XmlEvent};

use crate::report::ErrorKind;

pub const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FB2_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 512;
const MAX_ZIP_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_XML_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum ValidateError {
    #[error("ответ не является книгой (ожидался FB2 или ZIP с FB2)")]
    NotABook,
    #[error("архив не содержит FB2")]
    NoFb2InArchive,
    #[error("архив повреждён: {0}")]
    BadArchive(#[from] zip::result::ZipError),
    #[error("размер FB2 превышает {MAX_FB2_BYTES} байт")]
    TooLarge,
    #[error("FB2 повреждён: {0}")]
    BadFb2(String),
    #[error("ошибка чтения файла: {0}")]
    Io(#[from] io::Error),
}

impl ValidateError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Io(_) => ErrorKind::Storage,
            Self::NotABook
            | Self::NoFb2InArchive
            | Self::BadArchive(_)
            | Self::TooLarge
            | Self::BadFb2(_) => ErrorKind::Validation,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub title: Option<String>,
    pub authors: Vec<String>,
    pub sequence: Option<(String, Option<u32>)>,
}

pub struct Book {
    pub file: File,
    pub metadata: Metadata,
}

/// Подготовленный к публикации файл книги (результат [`extract_book_in`]).
#[allow(dead_code)]
pub struct StagedFile {
    pub temp: tempfile::NamedTempFile,
    pub bytes: u64,
    pub sha256: String,
}

#[allow(dead_code)]
pub enum BookPayload {
    File(File),
    Staged(StagedFile),
}

#[allow(dead_code)]
pub struct StagedBook {
    pub payload: BookPayload,
    pub metadata: Metadata,
}

pub(crate) fn is_zip_magic(head: &[u8]) -> bool {
    matches!(
        head.get(..4),
        Some(b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08")
    )
}

/// Проверка файла на валидность FB2 (сигнатура/полный XML-прогон) — для `--check`.
/// Отклоняет переименованные ZIP-архивы и пустые документы без содержимого.
pub fn check_book_file(path: &std::path::Path) -> Result<(), ValidateError> {
    let mut file = File::open(path)?;
    file.rewind()?;
    let mut reader = BufReader::new(&mut file);
    let head = reader.fill_buf()?;
    if head.is_empty() || is_zip_magic(head) {
        return Err(ValidateError::NotABook);
    }
    inspect_file_with_options(&file, true)?;
    Ok(())
}

pub fn extract_book(mut payload: File) -> Result<Book, ValidateError> {
    payload.rewind()?;
    let mut reader = BufReader::new(payload);
    let head = reader.fill_buf()?;
    if head.is_empty() {
        return Err(ValidateError::NotABook);
    }
    if is_zip_magic(head) {
        let staged = extract_from_zip(reader, None)?;
        let BookPayload::File(file) = staged.payload else {
            unreachable!("extract_book without target_dir always returns BookPayload::File");
        };
        return Ok(Book {
            file,
            metadata: staged.metadata,
        });
    }
    let file = reader.into_inner();
    let metadata = inspect_file(&file)?;
    Ok(Book { file, metadata })
}

/// Как [`extract_book`], но для ZIP-архивов распаковывает `.fb2` напрямую во
/// временный файл внутри `target_dir` (без записи в `%TEMP%` и с расчётом SHA-256
/// за один проход), чтобы публикация в `store` обошлась без лишней копии.
#[allow(dead_code)]
pub fn extract_book_in(mut payload: File, target_dir: &Path) -> Result<StagedBook, ValidateError> {
    payload.rewind()?;
    let mut reader = BufReader::new(payload);
    let head = reader.fill_buf()?;
    if head.is_empty() {
        return Err(ValidateError::NotABook);
    }
    if is_zip_magic(head) {
        return extract_from_zip(reader, Some(target_dir));
    }
    let file = reader.into_inner();
    let metadata = inspect_file(&file)?;
    Ok(StagedBook {
        payload: BookPayload::File(file),
        metadata,
    })
}

/// Полный XML-прогон одного файла: кодировки + метаданные. Используется и для
/// обычного FB2, и для каждого `.fb2` внутри ZIP (перебор при битом первом).
fn inspect_file(file: &File) -> Result<Metadata, ValidateError> {
    inspect_file_with_options(file, true)
}

fn inspect_file_with_options(
    file: &File,
    require_body_content: bool,
) -> Result<Metadata, ValidateError> {
    if file.metadata()?.len() > MAX_FB2_BYTES {
        return Err(ValidateError::TooLarge);
    }
    let mut cloned = file.try_clone()?;
    cloned.rewind()?;
    let mut reader = BufReader::new(cloned);
    let head = reader.fill_buf()?;
    if head.is_empty() {
        return Err(ValidateError::NotABook);
    }
    match head {
        [b'<', 0, ..] => inspect_xml(reader, Some(xml::Encoding::Utf16Le), require_body_content),
        [0, b'<', ..] => inspect_xml(reader, Some(xml::Encoding::Utf16Be), require_body_content),
        _ => {
            if let Some(end) = windows_1251_decl_end(head) {
                reader.consume(end);
                let decoded = encoding_rs_io::DecodeReaderBytesBuilder::new()
                    .encoding(Some(encoding_rs::WINDOWS_1251))
                    .build(reader);
                inspect_xml(decoded, Some(xml::Encoding::Utf8), require_body_content)
            } else {
                inspect_xml(reader, None, require_body_content)
            }
        }
    }
}

#[allow(dead_code)]
fn declares_windows_1251(head: &[u8]) -> bool {
    windows_1251_decl_end(head).is_some()
}

fn windows_1251_decl_end(head: &[u8]) -> Option<usize> {
    let bom_len = if head.starts_with(b"\xEF\xBB\xBF") {
        3
    } else {
        0
    };
    let trimmed = &head[bom_len..];
    let ws_len = trimmed
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    let after_prefix = trimmed[ws_len..].strip_prefix(b"<?xml")?;
    let decl_close = after_prefix.windows(2).position(|pair| pair == b"?>")?;
    let declaration = std::str::from_utf8(&after_prefix[..decl_close]).ok()?;
    let lower = declaration.to_ascii_lowercase();
    let mut search_from = 0usize;
    let mut matches_1251 = false;
    while let Some(rel) = lower[search_from..].find("encoding") {
        let pos = search_from + rel;
        search_from = pos + "encoding".len();
        if pos > 0 && !declaration.as_bytes()[pos - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = &declaration[search_from..];
        let Some(value) = rest.trim_start().strip_prefix('=').map(str::trim_start) else {
            continue;
        };
        let Some((quote, value)) = value.split_at_checked(1) else {
            continue;
        };
        if matches!(quote, "\"" | "'") {
            if let Some((label, _)) = value.split_once(quote) {
                let label = label.trim();
                matches_1251 = label.eq_ignore_ascii_case("windows-1251")
                    || label.eq_ignore_ascii_case("cp1251");
                break;
            }
        }
    }
    matches_1251.then_some(bom_len + ws_len + 5 + decl_close + 2)
}

enum ZipTemp {
    Anonymous(File),
    Named(tempfile::NamedTempFile),
}

impl ZipTemp {
    fn create(target_dir: Option<&Path>) -> io::Result<Self> {
        match target_dir {
            Some(dir) => crate::store::temporary_file_in(dir).map(Self::Named),
            None => tempfile::tempfile().map(Self::Anonymous),
        }
    }

    fn as_file(&self) -> &File {
        match self {
            Self::Anonymous(f) => f,
            Self::Named(t) => t.as_file(),
        }
    }

    fn as_file_mut(&mut self) -> &mut File {
        match self {
            Self::Anonymous(f) => f,
            Self::Named(t) => t.as_file_mut(),
        }
    }
}

fn copy_zip_entry_hashed(
    mut entry: impl Read,
    dest: &mut File,
    max_read: u64,
    compute_sha256: bool,
) -> Result<(u64, Option<String>), ValidateError> {
    use sha2::Digest;
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let mut hasher = compute_sha256.then(sha2::Sha256::new);
    loop {
        let remaining = max_read.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        let chunk = buf.len().min(remaining as usize);
        let read = entry
            .read(&mut buf[..chunk])
            .map_err(|e| ValidateError::BadArchive(e.into()))?;
        if read == 0 {
            break;
        }
        dest.write_all(&buf[..read]).map_err(ValidateError::Io)?;
        if let Some(h) = &mut hasher {
            h.update(&buf[..read]);
        }
        total += read as u64;
    }
    let sha256 = hasher.map(crate::store::format_sha256_hex);
    Ok((total, sha256))
}

fn extract_from_zip(
    reader: BufReader<File>,
    target_dir: Option<&Path>,
) -> Result<StagedBook, ValidateError> {
    extract_from_zip_with_limits(
        reader,
        target_dir,
        MAX_ZIP_ENTRIES,
        MAX_FB2_BYTES,
        MAX_ZIP_TOTAL_BYTES,
    )
}

fn extract_from_zip_with_limits(
    reader: BufReader<File>,
    target_dir: Option<&Path>,
    max_entries: usize,
    max_fb2_bytes: u64,
    max_total_bytes: u64,
) -> Result<StagedBook, ValidateError> {
    let mut archive = zip::ZipArchive::new(reader)?;
    if archive.len() > max_entries {
        return Err(ValidateError::TooLarge);
    }
    let mut last_error: Option<ValidateError> = None;
    let mut saw_fb2 = false;
    let mut saw_too_large = false;
    let mut total_unpacked: u64 = 0;
    for index in 0..archive.len() {
        // Сначала проверяем имя через raw-заголовок, чтобы неподдерживаемый метод
        // сжатия не-FB2 файла (напр. readme.txt) не маскировал NoFb2InArchive.
        let (is_file, is_fb2) = match archive.by_index_raw(index) {
            Ok(raw) => {
                let name = raw.name();
                (
                    raw.is_file(),
                    name.len() >= 4
                        && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".fb2"),
                )
            }
            Err(error) => {
                last_error = Some(ValidateError::BadArchive(error));
                continue;
            }
        };
        if !is_file || !is_fb2 {
            continue;
        }
        saw_fb2 = true;
        // Неподдерживаемый метод сжатия/битая запись одного файла не должна
        // хоронить весь архив: пробуем следующий .fb2 (stored и deflate
        // поддерживаются фичами zip; прочие методы дадут UnsupportedArchive).
        let entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(error) => {
                last_error = Some(ValidateError::BadArchive(error));
                continue;
            }
        };
        let remaining = max_total_bytes.saturating_sub(total_unpacked);
        if remaining == 0 {
            return Err(ValidateError::TooLarge);
        }
        if entry.size() > max_fb2_bytes {
            saw_too_large = true;
            continue;
        }
        let limit = max_fb2_bytes.min(remaining);
        if entry.size() > limit {
            return Err(ValidateError::TooLarge);
        }
        let mut temp = ZipTemp::create(target_dir)?;
        let (copied, sha256) =
            match copy_zip_entry_hashed(entry, temp.as_file_mut(), limit + 1, target_dir.is_some())
            {
                Ok((copied, sha256)) => {
                    total_unpacked = total_unpacked.saturating_add(copied);
                    if copied > max_fb2_bytes {
                        saw_too_large = true;
                        if total_unpacked > max_total_bytes {
                            return Err(ValidateError::TooLarge);
                        }
                        continue;
                    }
                    if copied > remaining || total_unpacked > max_total_bytes {
                        return Err(ValidateError::TooLarge);
                    }
                    (copied, sha256)
                }
                Err(ValidateError::Io(error)) => return Err(ValidateError::Io(error)),
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
        match inspect_file(temp.as_file()) {
            Ok(metadata) => {
                let payload = match temp {
                    ZipTemp::Anonymous(file) => BookPayload::File(file),
                    ZipTemp::Named(named) => BookPayload::Staged(StagedFile {
                        temp: named,
                        bytes: copied,
                        sha256: sha256.unwrap_or_default(),
                    }),
                };
                return Ok(StagedBook { payload, metadata });
            }
            Err(error) => last_error = Some(error),
        }
    }
    if !saw_fb2 {
        return Err(last_error.take().unwrap_or(ValidateError::NoFb2InArchive));
    }
    if saw_too_large && last_error.is_none() {
        return Err(ValidateError::TooLarge);
    }
    Err(last_error.unwrap_or(ValidateError::TooLarge))
}

#[derive(Default)]
struct Author {
    first: String,
    middle: String,
    last: String,
    nickname: String,
    plain: String,
}

impl Author {
    fn name(self) -> String {
        let parts = [&self.first, &self.middle, &self.last];
        if !self.last.is_empty() {
            return parts
                .into_iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
        }
        if !self.nickname.is_empty() {
            return self.nickname;
        }
        if !self.plain.is_empty() {
            return self.plain;
        }
        self.first
    }
}

fn append_metadata(field: &mut String, text: &str) {
    if field.len() + text.len() <= MAX_METADATA_BYTES {
        field.push_str(text);
        return;
    }
    for ch in text.chars() {
        if field.len() + ch.len_utf8() > MAX_METADATA_BYTES {
            break;
        }
        field.push(ch);
    }
}

fn clean_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn inspect_xml(
    reader: impl Read,
    encoding: Option<xml::Encoding>,
    require_body_content: bool,
) -> Result<Metadata, ValidateError> {
    let mut config = ParserConfig2::new()
        .allow_multiple_root_elements(false)
        .max_data_length(MAX_XML_TEXT_BYTES)
        .max_attribute_length(MAX_METADATA_BYTES)
        .max_attributes(128)
        .max_name_length(256)
        .max_entity_expansion_length(MAX_METADATA_BYTES)
        .max_entity_expansion_depth(4)
        .cdata_to_characters(true);
    config.override_encoding = encoding;
    config.ignore_invalid_encoding_declarations = encoding == Some(xml::Encoding::Utf8);
    let parser = config.create_reader(reader);
    let mut stack = Vec::<String>::new();
    let mut title_info_depth = 0usize;
    let mut root_seen = false;
    let mut body_seen = false;
    let mut body_has_content = false;
    let mut author = None;
    let mut authors = Vec::<(String, bool)>::new();
    let mut title = String::new();
    let mut sequence = None;

    for event in parser {
        match event.map_err(|e| ValidateError::BadFb2(e.to_string()))? {
            XmlEvent::StartElement {
                name, attributes, ..
            } => {
                let name = name.local_name;
                if stack.is_empty() {
                    if name != "FictionBook" {
                        return Err(ValidateError::NotABook);
                    }
                    root_seen = true;
                }
                if stack.len() == 1 && name == "body" {
                    body_seen = true;
                }
                if stack.len() >= 128 {
                    return Err(ValidateError::BadFb2(
                        "слишком глубокая вложенность XML".into(),
                    ));
                }
                let in_title = stack.last().is_some_and(|tag| tag == "title-info");
                let title_metadata = in_title || stack.len() == 1;
                if name == "book-title"
                    && title_info_depth > 0
                    && !title.is_empty()
                    && !title.ends_with(char::is_whitespace)
                {
                    append_metadata(&mut title, " ");
                } else if name == "author" && title_metadata {
                    author = Some(Author::default());
                } else if name == "sequence" && title_metadata && sequence.is_none() {
                    let attr = |name| attributes.iter().find(|a| a.name.local_name == name);
                    if let Some(name) = attr("name") {
                        let seq_name = clean_text(&name.value);
                        if !seq_name.is_empty() {
                            sequence = Some((
                                seq_name,
                                attr("number").and_then(|a| a.value.trim().parse().ok()),
                            ));
                        }
                    }
                }
                if name == "title-info" {
                    title_info_depth += 1;
                }
                stack.push(name);
            }
            XmlEvent::Characters(text) => {
                if stack.get(1).map(String::as_str) == Some("body") && !text.trim().is_empty() {
                    body_has_content = true;
                }
                let tag = stack.last().map(String::as_str);
                if let Some(author) = author.as_mut() {
                    let field = match tag {
                        Some("first-name") => &mut author.first,
                        Some("middle-name") => &mut author.middle,
                        Some("last-name") => &mut author.last,
                        Some("nickname") => &mut author.nickname,
                        Some("author") => &mut author.plain,
                        _ => continue,
                    };
                    append_metadata(field, &text);
                } else if tag == Some("book-title") && title_info_depth > 0 {
                    append_metadata(&mut title, &text);
                }
            }
            XmlEvent::EndElement { name } => {
                if name.local_name == "author" {
                    if let Some(author) = author.take() {
                        let complete = !author.last.trim().is_empty()
                            || !author.nickname.trim().is_empty()
                            || !author.plain.trim().is_empty();
                        let name = clean_text(&author.name());
                        if !name.is_empty() {
                            authors.push((name, complete));
                        }
                    }
                }
                if let Some(popped) = stack.pop() {
                    if popped == "title-info" {
                        title_info_depth = title_info_depth.saturating_sub(1);
                    }
                }
            }
            _ => {}
        }
    }
    if !root_seen {
        return Err(ValidateError::NotABook);
    }
    if !body_seen {
        return Err(ValidateError::BadFb2("отсутствует элемент body".into()));
    }
    if require_body_content && !body_has_content {
        return Err(ValidateError::BadFb2("пустой элемент body".into()));
    }

    let has_complete_author = authors.iter().any(|(_, complete)| *complete);
    let mut seen = std::collections::HashSet::new();
    let authors = authors
        .into_iter()
        .filter(|(name, complete)| {
            (*complete || !has_complete_author) && seen.insert(name.to_lowercase())
        })
        .map(|(name, _)| name)
        .collect();
    let title = clean_text(&title);
    Ok(Metadata {
        title: (!title.is_empty()).then_some(title),
        authors,
        sequence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn file(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    fn zip_with(name: &str, bytes: &[u8]) -> File {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(bytes).unwrap();
        file(&writer.finish().unwrap().into_inner())
    }

    #[test]
    fn rejects_incomplete_fb2_and_multiple_roots() {
        for contents in [
            b"<FictionBook><body>" as &[u8],
            b"<FictionBook/><FictionBook/>",
        ] {
            assert!(matches!(
                extract_book(file(contents)),
                Err(ValidateError::BadFb2(_))
            ));
        }
    }

    #[test]
    fn reads_complete_utf16_fb2_without_reencoding_saved_contents() {
        let contents = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><FictionBook><description><title-info><book-title>Тест</book-title></title-info></description><body><p>ok</p></body></FictionBook>";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(contents.encode_utf16().flat_map(u16::to_le_bytes));
        let mut book = extract_book(file(&bytes)).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Тест"));
        book.file.rewind().unwrap();
        let mut saved = Vec::new();
        book.file.read_to_end(&mut saved).unwrap();
        assert_eq!(saved, bytes);
    }

    #[test]
    fn reads_legacy_windows_1251_metadata() {
        let contents = "<?xml version=\"1.0\" encoding='windows-1251'?><FictionBook><description><title-info><book-title>Тест</book-title></title-info></description><body><p>ok</p></body></FictionBook>";
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(contents);
        let book = extract_book(file(&bytes)).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Тест"));
    }

    #[test]
    fn extracts_fb2_from_zip_and_rejects_non_book_archives() {
        let valid = zip_with(
            "test.fb2",
            b"<FictionBook><body><p>ok</p></body></FictionBook>",
        );
        assert!(extract_book(valid).is_ok());
        let invalid = zip_with("readme.txt", b"no FB2");
        assert!(matches!(
            extract_book(invalid),
            Err(ValidateError::NoFb2InArchive)
        ));
    }

    #[test]
    fn non_ascii_zip_entry_names_are_handled_without_panicking() {
        let weird = zip_with_entries(&[("😀a", zip::CompressionMethod::Stored, b"not fb2")]);
        assert!(matches!(
            extract_book(weird),
            Err(ValidateError::NoFb2InArchive)
        ));
        let valid = zip_with_entries(&[("Книга 😀.fb2", zip::CompressionMethod::Stored, GOOD_FB2)]);
        assert!(extract_book(valid).is_ok());
    }

    fn zip_with_entries(entries: &[(&str, zip::CompressionMethod, &[u8])]) -> File {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, method, bytes) in entries {
            writer
                .start_file(
                    name,
                    zip::write::SimpleFileOptions::default().compression_method(*method),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        file(&writer.finish().unwrap().into_inner())
    }

    const GOOD_FB2: &[u8] = b"<FictionBook><description><title-info><book-title>\xd0\xa1\xd0\xb5\xd1\x80\xd0\xb8\xd1\x8f-\xd0\xba\xd0\xbd\xd0\xb8\xd0\xb3\xd0\xb0</book-title><sequence name=\"\xd0\xa6\xd0\xb8\xd0\xba\xd0\xbb\" number=\"2\"/></title-info></description><body><p>ok</p></body></FictionBook>";

    #[test]
    fn zip_supports_stored_and_deflate_and_skips_broken_first_fb2() {
        use zip::CompressionMethod;
        // Stored-метод.
        let stored = zip_with_entries(&[("book.fb2", CompressionMethod::Stored, GOOD_FB2)]);
        let book = extract_book(stored).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Серия-книга"));
        assert_eq!(book.metadata.sequence, Some(("Цикл".into(), Some(2))));
        // Первый .fb2 битый — пробуем следующий, а не сдаёмся.
        let mixed = zip_with_entries(&[
            (
                "broken.fb2",
                CompressionMethod::Deflated,
                b"<FictionBook><body>",
            ),
            ("good.fb2", CompressionMethod::Stored, GOOD_FB2),
        ]);
        let book = extract_book(mixed).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Серия-книга"));
        // Все битые — ошибка валидации последнего.
        let all_bad = zip_with_entries(&[
            ("a.fb2", CompressionMethod::Stored, b"not xml"),
            ("b.fb2", CompressionMethod::Stored, b"<FictionBook><body>"),
        ]);
        assert!(matches!(
            extract_book(all_bad),
            Err(ValidateError::BadFb2(_))
        ));
        assert_eq!(
            ValidateError::BadFb2("x".into()).kind(),
            ErrorKind::Validation
        );
    }

    #[test]
    fn one_parse_preserves_distinct_coauthors_and_handles_entities() {
        let contents = r#"<FictionBook><description>
          <title-info>
            <book-title>Путь &amp; свет</book-title>
            <author><first-name>Анна</first-name><last-name>Романова</last-name></author>
            <author><first-name>Jane</first-name><last-name>Doe</last-name></author>
            <author><first-name>Unknown</first-name><last-name/></author>
            <sequence name="Цикл" number="2"/>
          </title-info>
          <src-title-info><author><first-name>Anna</first-name><last-name>Romanova</last-name></author></src-title-info>
          <document-info><author><nickname>Конвертер</nickname></author></document-info>
        </description><body><p>ok</p></body></FictionBook>"#;
        let book = extract_book(file(contents.as_bytes())).unwrap();
        assert_eq!(book.metadata.authors, ["Анна Романова", "Jane Doe"]);
        assert_eq!(book.metadata.title.as_deref(), Some("Путь & свет"));
        assert_eq!(book.metadata.sequence, Some(("Цикл".into(), Some(2))));
    }

    #[test]
    fn zip_limits_entries_and_total_unpacked_bytes() {
        use zip::CompressionMethod;
        let many = zip_with_entries(&[
            ("a.fb2", CompressionMethod::Stored, GOOD_FB2),
            ("b.fb2", CompressionMethod::Stored, GOOD_FB2),
            ("c.fb2", CompressionMethod::Stored, GOOD_FB2),
        ]);
        let err = extract_from_zip_with_limits(
            BufReader::new(many),
            None,
            2,
            MAX_FB2_BYTES,
            MAX_ZIP_TOTAL_BYTES,
        )
        .err()
        .unwrap();
        assert!(matches!(err, ValidateError::TooLarge));
        assert_eq!(err.kind(), ErrorKind::Validation);

        let broken_fb2 = b"<FictionBook><body>";
        let bomb = zip_with_entries(&[
            ("1.fb2", CompressionMethod::Deflated, broken_fb2),
            ("2.fb2", CompressionMethod::Deflated, broken_fb2),
            ("3.fb2", CompressionMethod::Deflated, GOOD_FB2),
        ]);
        let err = extract_from_zip_with_limits(
            BufReader::new(bomb),
            None,
            MAX_ZIP_ENTRIES,
            MAX_FB2_BYTES,
            (broken_fb2.len() * 2) as u64,
        )
        .err()
        .unwrap();
        assert!(matches!(err, ValidateError::TooLarge));
    }

    #[test]
    fn corrupt_zip_stream_is_bad_archive_validation_error() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "book.fb2",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(GOOD_FB2).unwrap();
        let mut raw = writer.finish().unwrap().into_inner();
        // Портим байт внутри сжатого тела (после 30-байтового заголовка + имени "book.fb2").
        raw[40] ^= 0xFF;
        let err = extract_book(file(&raw)).err().unwrap();
        assert!(matches!(err, ValidateError::BadArchive(_)));
        assert_eq!(err.kind(), ErrorKind::Validation);
    }

    #[test]
    fn uncompressed_fb2_respects_max_fb2_bytes() {
        let oversized = file(b"<FictionBook>");
        oversized.set_len(MAX_FB2_BYTES + 1).unwrap();
        let err = extract_book(oversized).err().unwrap();
        assert!(matches!(err, ValidateError::TooLarge));
        assert_eq!(err.kind(), ErrorKind::Validation);
    }

    #[test]
    fn declares_windows_1251_supports_bom_whitespace_and_case() {
        let contents = "\r\n  <?xml version=\"1.0\" ENCODING=\"CP1251\"?><FictionBook><description><title-info><book-title>Привет</book-title></title-info></description><body><p>ok</p></body></FictionBook>";
        let (encoded, _, _) = encoding_rs::WINDOWS_1251.encode(contents);
        let mut with_bom = b"\xEF\xBB\xBF".to_vec();
        with_bom.extend_from_slice(&encoded);
        let book = extract_book(file(&with_bom)).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Привет"));
    }

    #[test]
    fn inspect_xml_handles_sequence_blank_author_and_multiple_titles() {
        let contents = r#"<FictionBook><description><title-info>
            <book-title>Том 1</book-title>
            <book-title>Том 2</book-title>
            <author><first-name>Иван</first-name><last-name>   </last-name></author>
            <author><first-name>Пётр</first-name><last-name>Иванов</last-name></author>
            <sequence name="   " number="1"/>
            <sequence name="Сага" number=" 3 "/>
        </title-info></description><body><p>ok</p></body></FictionBook>"#;
        let book = extract_book(file(contents.as_bytes())).unwrap();
        assert_eq!(book.metadata.title.as_deref(), Some("Том 1 Том 2"));
        assert_eq!(book.metadata.authors, ["Пётр Иванов"]);
        assert_eq!(book.metadata.sequence, Some(("Сага".into(), Some(3))));
    }

    #[test]
    fn check_book_file_rejects_zip_and_empty_body() {
        let dir = tempfile::tempdir().unwrap();
        let zip_as_fb2 = dir.path().join("zip.fb2");
        let mut z = zip_with(
            "book.fb2",
            b"<FictionBook><body><p>ok</p></body></FictionBook>",
        );
        z.rewind().unwrap();
        let mut z_bytes = Vec::new();
        z.read_to_end(&mut z_bytes).unwrap();
        std::fs::write(&zip_as_fb2, &z_bytes).unwrap();
        assert!(matches!(
            check_book_file(&zip_as_fb2),
            Err(ValidateError::NotABook)
        ));

        let empty_body = dir.path().join("empty.fb2");
        std::fs::write(&empty_body, b"<FictionBook><body>   </body></FictionBook>").unwrap();
        assert!(matches!(
            check_book_file(&empty_body),
            Err(ValidateError::BadFb2(_))
        ));

        let valid = dir.path().join("valid.fb2");
        std::fs::write(
            &valid,
            b"<FictionBook><body><p>text</p></body></FictionBook>",
        )
        .unwrap();
        assert!(check_book_file(&valid).is_ok());
        // Скачивание (extract_book) применяет то же правило: пустой body — брак.
        assert!(matches!(
            extract_book(file(b"<FictionBook><body>   </body></FictionBook>")),
            Err(ValidateError::BadFb2(_))
        ));
    }

    #[test]
    fn non_fb2_unsupported_compression_returns_no_fb2_in_archive() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "readme.txt",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(b"hello").unwrap();
        let mut raw = writer.finish().unwrap().into_inner();
        // Меняем метод сжатия в local header (offset 8..10) и central directory (offset after PK\x01\x02 + 10) на неподдерживаемый (12 = BZip2).
        raw[8] = 12;
        raw[9] = 0;
        if let Some(cd_pos) = raw.windows(4).position(|w| w == b"PK\x01\x02") {
            raw[cd_pos + 10] = 12;
            raw[cd_pos + 11] = 0;
        }
        let err = extract_book(file(&raw)).err().unwrap();
        assert!(matches!(err, ValidateError::NoFb2InArchive));
    }

    #[test]
    fn extract_book_in_stages_zip_in_target_dir_with_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let archive = zip_with("book.fb2", GOOD_FB2);
        let staged = extract_book_in(archive, dir.path()).unwrap();
        assert_eq!(staged.metadata.title.as_deref(), Some("Серия-книга"));
        let BookPayload::Staged(file) = staged.payload else {
            panic!("expected staged payload for ZIP");
        };
        assert_eq!(file.bytes, GOOD_FB2.len() as u64);
        assert_eq!(file.sha256.len(), 64);
        assert_eq!(file.temp.path().parent(), Some(dir.path()));
    }
}
