//! Naming, atomic publication and lookup by book ID.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Seek},
    path::{Component, Path, PathBuf},
};

use fs2::FileExt;
use tempfile::NamedTempFile;

/// Заменяет символы, недопустимые в именах файлов.
pub fn sanitize(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    let mut prev_space = false;
    for raw in part.chars() {
        let c = match raw {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => ' ',
            c if c.is_control() || c.is_whitespace() => ' ',
            _ => raw,
        };
        if c == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out.trim_end().to_string()
}

// Используется тестами и как короткая обёртка без серии.
#[allow(dead_code)]
pub fn file_name(id: u64, author: &str, title: &str) -> String {
    file_name_for(id, author, title, None)
}

/// Имя файла с серией из метаданных FB2 (`Metadata.sequence`): цикл и номер
/// книги попадают в имя, чтобы библиотека была обозримой без чтения файлов.
/// Формат: `Автор — Название (Цикл · книга N) [flibusta-ID].fb2`.
pub fn file_name_for(
    id: u64,
    author: &str,
    title: &str,
    sequence: Option<&(String, Option<u32>)>,
) -> String {
    let author = sanitize(author);
    let title = sanitize(title);
    let mut label = match (author.is_empty(), title.is_empty()) {
        (false, false) => format!("{author} — {title}"),
        (false, true) => author,
        (true, false) => title,
        (true, true) => String::new(),
    };
    if let Some((series, number)) = sequence {
        let series = sanitize(series);
        if !series.is_empty() {
            let suffix = match number {
                Some(number) => format!("{series} · книга {number}"),
                None => series,
            };
            if label.is_empty() {
                label = format!("({suffix})");
            } else {
                label.push_str(&format!(" ({suffix})"));
            }
        }
    }
    if label.is_empty() {
        label = format!("book-{id}");
    }
    let mut end = label.len().min(210);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [flibusta-{id}].fb2", label[..end].trim_end())
}

fn is_windows_reserved(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['.', ' ']);
    let stem = trimmed.split('.').next().unwrap_or("").trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn target_dir(library: &Path, dest: Option<&str>) -> io::Result<PathBuf> {
    let Some(raw) = dest else {
        return Ok(library.to_path_buf());
    };
    if raw.trim().is_empty()
        || raw.contains('\0')
        || raw.contains('/')
        || raw.contains('\\')
        || raw == "."
        || raw == ".."
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "недопустимая подпапка библиотеки",
        ));
    }
    let sub = sanitize(raw);
    if sub.is_empty()
        || sub == "."
        || sub == ".."
        || raw.ends_with('.')
        || raw.ends_with(' ')
        || sub.ends_with('.')
        || sub.ends_with(' ')
        || is_windows_reserved(&sub)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "недопустимая подпапка библиотеки",
        ));
    }
    Ok(library.join(sub))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBook {
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Exists(StoredBook),
    Written(StoredBook),
}

fn book_id(file_name: &str) -> Option<u64> {
    let (_, tail) = file_name.rsplit_once(" [flibusta-")?;
    if tail.len() < 5 || !tail.as_bytes()[tail.len() - 5..].eq_ignore_ascii_case(b"].fb2") {
        return None;
    }
    let id = tail[..tail.len() - 5].parse::<u64>().ok()?;
    (id != 0).then_some(id)
}

fn collect_stored_entries<T>(
    entries: impl Iterator<Item = io::Result<T>>,
    mut convert: impl FnMut(T) -> Option<io::Result<(u64, StoredBook)>>,
) -> io::Result<Vec<(u64, StoredBook)>> {
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(item) = convert(entry) {
            out.push(item?);
        }
    }
    Ok(out)
}

fn stored_books(dir: &Path) -> io::Result<Vec<(u64, StoredBook)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    collect_stored_entries(entries, |entry| {
        let id = book_id(entry.file_name().to_str()?)?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => return Some(Err(e)),
        };
        (!meta.file_type().is_symlink() && meta.is_file()).then_some(Ok((
            id,
            StoredBook {
                path,
                bytes: meta.len(),
            },
        )))
    })
}

fn book_preference_cmp(a: &StoredBook, b: &StoredBook) -> std::cmp::Ordering {
    // Непустые (bytes > 0) всегда приоритетнее 0-байтовых, далее — лексикографически.
    (a.bytes == 0)
        .cmp(&(b.bytes == 0))
        .then_with(|| a.path.cmp(&b.path))
}

fn dedup_stored_books(mut entries: Vec<(u64, StoredBook)>) -> Vec<(u64, StoredBook)> {
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| book_preference_cmp(&a.1, &b.1)));
    let mut seen = std::collections::HashSet::new();
    entries.retain(|(id, _)| seen.insert(*id));
    entries
}

pub fn scan(dir: &Path) -> io::Result<HashMap<u64, StoredBook>> {
    let entries = stored_books(dir)?;
    Ok(dedup_stored_books(entries)
        .into_iter()
        .filter(|(_, book)| book.bytes > 0)
        .collect())
}

/// Все книги папки с id, включая нулевые файлы (для `--check` аудита).
/// При дублях id — непустая первая по пути, как в [`scan`].
pub fn list_books(dir: &Path) -> io::Result<Vec<(u64, StoredBook)>> {
    let mut entries = Vec::new();
    collect_books(dir, &mut entries, 0)?;
    Ok(dedup_stored_books(entries))
}

/// Рекурсивный сбор для аудита: библиотека может держать книги в подпапках.
fn collect_books(dir: &Path, out: &mut Vec<(u64, StoredBook)>, depth: usize) -> io::Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_books(&path, out, depth + 1)?;
        } else if meta.is_file() {
            if let Some(id) = entry.file_name().to_str().and_then(book_id) {
                out.push((
                    id,
                    StoredBook {
                        path,
                        bytes: meta.len(),
                    },
                ));
            }
        }
    }
    Ok(())
}

/// Предпочитаемая книга с данным id в папке — непустая и первая по пути.
pub fn find_existing(dir: &Path, id: u64) -> io::Result<Option<StoredBook>> {
    let mut best: Option<StoredBook> = None;
    for (stored_id, book) in stored_books(dir)? {
        if stored_id != id {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|current| book_preference_cmp(&book, current).is_lt())
        {
            best = Some(book);
        }
    }
    Ok(best)
}

/// fsync каталога после persist: без этого rename может потеряться при краше
/// машины, хотя файл цел. Best-effort: часть ФС операцию не поддерживает.
fn sync_dir(dir: &Path) {
    if let Ok(directory) = File::open(dir) {
        let _ = directory.sync_all();
    }
}

// Полный скан — запасной путь без индекса; основной путь — save_indexed.
#[allow(dead_code)]
pub fn save(
    dir: &Path,
    id: u64,
    name: &str,
    book: &mut File,
    force: bool,
) -> io::Result<WriteOutcome> {
    save_inner(dir, id, name, book, force, None, false).map(|(outcome, _)| outcome)
}

/// Вариант [`save`] с разделяемым индексом библиотеки (scan один раз на пакет):
/// под локом проверяем подсказку индекса вместо полного скана папки на каждую
/// книгу. При промахе подсказки защищает атомарный `persist_noclobber`, а при
/// коллизии — повторный скан под тем же локом (межпроцессная гонка).
pub fn save_indexed(
    dir: &Path,
    id: u64,
    name: &str,
    book: &mut File,
    force: bool,
    index: &std::sync::Mutex<HashMap<u64, StoredBook>>,
) -> io::Result<WriteOutcome> {
    save_inner(dir, id, name, book, force, Some(index), false).map(|(outcome, _)| outcome)
}

/// Как [`save_indexed`], но дополнительно вычисляет SHA-256 за тот же проход `io::copy`.
pub fn save_indexed_with_sha256(
    dir: &Path,
    id: u64,
    name: &str,
    book: &mut File,
    force: bool,
    index: &std::sync::Mutex<HashMap<u64, StoredBook>>,
) -> io::Result<(WriteOutcome, Option<String>)> {
    save_inner(dir, id, name, book, force, Some(index), true)
}

fn validate_file_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "недопустимое имя файла",
        ));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "недопустимое имя файла",
        )),
    }
}

fn update_index(
    index: Option<&std::sync::Mutex<HashMap<u64, StoredBook>>>,
    id: u64,
    book: Option<StoredBook>,
) {
    let Some(index) = index else {
        return;
    };
    let mut guard = index
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match book {
        Some(stored) if stored.bytes > 0 => {
            guard.insert(id, stored);
        }
        _ => {
            guard.remove(&id);
        }
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Option<sha2::Sha256>,
}

impl<W: io::Write> io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use sha2::Digest;
        let written = self.inner.write(buf)?;
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buf[..written]);
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn format_sha256_hex(hasher: sha2::Sha256) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn save_inner(
    dir: &Path,
    id: u64,
    name: &str,
    book: &mut File,
    force: bool,
    index: Option<&std::sync::Mutex<HashMap<u64, StoredBook>>>,
    compute_sha256: bool,
) -> io::Result<(WriteOutcome, Option<String>)> {
    validate_file_name(name)?;
    fs::create_dir_all(dir)?;

    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".flibusta.lock"))?;
    FileExt::lock_exclusive(&lock)?;

    let mut dest = dir.join(name);
    let mut replace = force;
    let mut resolved_existing = false;

    // Индексная подсказка: один stat вместо скана всей папки.
    if let Some(index) = index {
        let hint = index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .cloned();
        if let Some(hint) = hint {
            match fs::symlink_metadata(&hint.path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    let existing = StoredBook {
                        path: hint.path.clone(),
                        bytes: meta.len(),
                    };
                    if existing.bytes != hint.bytes {
                        update_index(Some(index), id, Some(existing.clone()));
                    }
                    if !force && existing.bytes > 0 {
                        return Ok((WriteOutcome::Exists(existing), None));
                    }
                    dest = existing.path;
                    replace = true;
                    resolved_existing = true;
                }
                _ => {
                    update_index(Some(index), id, None);
                }
            }
        }
    }

    if !resolved_existing {
        if let Some(existing) = find_existing(dir, id)? {
            if !force && existing.bytes > 0 {
                update_index(index, id, Some(existing.clone()));
                return Ok((WriteOutcome::Exists(existing), None));
            }
            dest = existing.path;
            replace = true;
        }
    }

    // Проверка существования уже выполнена: создаём и синхронизируем временный файл.
    let mut temporary = temporary_file_in(dir)?;
    book.rewind()?;
    let mut writer = HashingWriter {
        inner: temporary.as_file_mut(),
        hasher: compute_sha256.then(<sha2::Sha256 as sha2::Digest>::new),
    };
    let bytes = io::copy(book, &mut writer)?;
    let sha256 = writer.hasher.take().map(format_sha256_hex);
    temporary.as_file().sync_all()?;

    if replace {
        temporary.persist(&dest)?;
    } else {
        temporary.persist_noclobber(&dest)?;
    }
    let stored = StoredBook { path: dest, bytes };
    update_index(index, id, Some(stored.clone()));
    sync_dir(dir);
    Ok((WriteOutcome::Written(stored), sha256))
}

/// Временный файл для публикации книги: в отличие от `NamedTempFile::new_in`
/// (0600), создаётся с обычными правами 0666 с учётом umask, чтобы итоговый
/// `.fb2` был читаем другими сервисами библиотеки (OPDS/filebrowser).
fn temporary_file_in(dir: &Path) -> io::Result<NamedTempFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o666))
            .tempfile_in(dir)
    }
    #[cfg(not(unix))]
    {
        NamedTempFile::new_in(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, thread};

    fn book(bytes: &[u8]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file
    }

    #[test]
    fn file_name_keeps_title_and_id() {
        assert_eq!(
            file_name(42, "Автор/Имя", "Название"),
            "Автор Имя — Название [flibusta-42].fb2",
        );
        assert!(file_name(u64::MAX, &"Я".repeat(150), "Книга").len() <= 255);
    }

    #[test]
    fn different_ids_with_the_same_title_both_survive() {
        let dir = tempfile::tempdir().unwrap();
        for (id, contents) in [(42, b"one"), (43, b"two")] {
            let name = file_name(id, "Author", "Title");
            let result = save(dir.path(), id, &name, &mut book(contents), false).unwrap();
            assert!(matches!(result, WriteOutcome::Written(_)));
            assert_eq!(fs::read(dir.path().join(name)).unwrap(), contents);
        }
        assert_eq!(scan(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn concurrent_save_same_id_with_different_metadata_publishes_once() {
        let dir = tempfile::tempdir().unwrap();
        thread::scope(|scope| {
            let dir = dir.path();
            let handles = ["one", "two"].map(|title| {
                scope.spawn(move || {
                    save(
                        dir,
                        42,
                        &file_name(42, "Author", title),
                        &mut book(title.as_bytes()),
                        false,
                    )
                    .unwrap()
                })
            });
            let outcomes = handles.map(|h| h.join().unwrap());
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|o| matches!(o, WriteOutcome::Written(_)))
                    .count(),
                1
            );
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|o| matches!(o, WriteOutcome::Exists(_)))
                    .count(),
                1
            );
        });
    }

    #[test]
    fn file_name_for_includes_series_from_metadata() {
        let seq = ("Архив Буресвета".to_string(), Some(2));
        assert_eq!(
            file_name_for(42, "Автор", "Название", Some(&seq)),
            "Автор — Название (Архив Буресвета · книга 2) [flibusta-42].fb2"
        );
        let seq = ("Цикл".to_string(), None);
        assert_eq!(
            file_name_for(42, "Автор", "Название", Some(&seq)),
            "Автор — Название (Цикл) [flibusta-42].fb2"
        );
        assert_eq!(
            file_name(42, "Автор", "Название"),
            "Автор — Название [flibusta-42].fb2"
        );
    }

    #[test]
    fn scan_dedupes_duplicate_ids_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        for prefix in ["zzz", "aaa"] {
            fs::write(
                dir.path().join(format!("{prefix} — T [flibusta-42].fb2")),
                b"x",
            )
            .unwrap();
        }
        let index = scan(dir.path()).unwrap();
        assert_eq!(index.len(), 1);
        assert!(index[&42].path.to_str().unwrap().contains("aaa"));
    }

    #[test]
    fn save_indexed_reuses_and_updates_the_index() {
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let index = Mutex::new(HashMap::new());
        let first = save_indexed(
            dir.path(),
            42,
            &file_name(42, "Author", "One"),
            &mut book(b"one"),
            false,
            &index,
        )
        .unwrap();
        assert!(matches!(first, WriteOutcome::Written(_)));
        assert!(index.lock().unwrap().contains_key(&42));
        // Другое имя того же id: индекс-подсказка без скана даёт Exists.
        let second = save_indexed(
            dir.path(),
            42,
            &file_name(42, "Author", "Two"),
            &mut book(b"two"),
            false,
            &index,
        )
        .unwrap();
        assert!(matches!(second, WriteOutcome::Exists(_)));
        assert_eq!(scan(dir.path()).unwrap().len(), 1);
        // Force через индекс перезаписывает тот же файл.
        save_indexed(
            dir.path(),
            42,
            &file_name(42, "Author", "Two"),
            &mut book(b"new"),
            true,
            &index,
        )
        .unwrap();
        let only = scan(dir.path()).unwrap();
        assert_eq!(fs::read(&only[&42].path).unwrap(), b"new");
    }

    #[test]
    fn list_books_walks_subdirectories() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("Фантастика").join("Цикл");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join(file_name(42, "Автор", "Книга")), b"fb2").unwrap();
        let listed = list_books(dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, 42);
    }

    #[test]
    fn force_replaces_only_the_file_with_the_requested_id() {
        let dir = tempfile::tempdir().unwrap();
        let name = file_name(42, "Author", "Old title");
        save(dir.path(), 42, &name, &mut book(b"old"), false).unwrap();
        let legacy = dir.path().join("Author — Old title.fb2");
        fs::write(&legacy, b"legacy").unwrap();
        save(
            dir.path(),
            42,
            &file_name(42, "Author", "New title"),
            &mut book(b"new"),
            true,
        )
        .unwrap();
        assert_eq!(fs::read(dir.path().join(&name)).unwrap(), b"new");
        assert_eq!(fs::read(legacy).unwrap(), b"legacy");
        assert_eq!(scan(dir.path()).unwrap().len(), 1);
    }

    #[test]
    fn dedup_prefers_nonempty_file_over_zero_byte_consistently() {
        let dir = tempfile::tempdir().unwrap();
        let zero = dir.path().join("aaa — T [flibusta-42].fb2");
        let valid = dir.path().join("zzz — T [flibusta-42].fb2");
        fs::write(&zero, b"").unwrap();
        fs::write(&valid, b"content").unwrap();

        let scanned = scan(dir.path()).unwrap();
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[&42].path, valid);

        let listed = list_books(dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1.path, valid);

        let found = find_existing(dir.path(), 42).unwrap().unwrap();
        assert_eq!(found.path, valid);

        let outcome = save(
            dir.path(),
            42,
            &file_name(42, "Author", "New"),
            &mut book(b"other"),
            false,
        )
        .unwrap();
        assert_eq!(
            outcome,
            WriteOutcome::Exists(StoredBook {
                path: valid,
                bytes: 7,
            })
        );
    }

    #[test]
    fn save_indexed_checks_find_existing_on_index_miss() {
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let existing_name = file_name(42, "Author", "Existing");
        fs::write(dir.path().join(&existing_name), b"already").unwrap();

        // Индекс пуст (имитация промаха подсказки или параллельного процесса).
        let index = Mutex::new(HashMap::new());
        let new_name = file_name(42, "Author", "Different");
        let outcome = save_indexed(
            dir.path(),
            42,
            &new_name,
            &mut book(b"fresh"),
            false,
            &index,
        )
        .unwrap();
        assert_eq!(
            outcome,
            WriteOutcome::Exists(StoredBook {
                path: dir.path().join(&existing_name),
                bytes: 7,
            })
        );
        assert!(!dir.path().join(&new_name).exists());
        assert_eq!(index.lock().unwrap()[&42].bytes, 7);

        // Нулевой файл на диске и пустой индекс: перезаписывает существующий файл без дубля.
        let dir2 = tempfile::tempdir().unwrap();
        let zero_name = file_name(77, "Author", "Zero");
        fs::write(dir2.path().join(&zero_name), b"").unwrap();
        let index2 = Mutex::new(HashMap::new());
        let other_name = file_name(77, "Author", "Renamed");
        let outcome2 = save_indexed(
            dir2.path(),
            77,
            &other_name,
            &mut book(b"filled"),
            false,
            &index2,
        )
        .unwrap();
        assert_eq!(
            outcome2,
            WriteOutcome::Written(StoredBook {
                path: dir2.path().join(&zero_name),
                bytes: 6,
            })
        );
        assert!(!dir2.path().join(&other_name).exists());
        assert_eq!(list_books(dir2.path()).unwrap().len(), 1);
    }

    #[test]
    fn save_and_save_indexed_reject_path_traversal_and_bad_names() {
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let index = Mutex::new(HashMap::new());
        for bad in [
            "",
            ".",
            "..",
            "../escape.fb2",
            "sub/book.fb2",
            "sub\\book.fb2",
            "/abs.fb2",
            "C:\\abs.fb2",
            "bad\0.fb2",
        ] {
            let err = save(dir.path(), 1, bad, &mut book(b"x"), false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad}");
            let err = save_indexed(dir.path(), 1, bad, &mut book(b"x"), true, &index).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn target_dir_rejects_windows_reserved_and_trailing_dot_or_space() {
        let lib = Path::new("lib");
        for bad in [
            ".",
            "..",
            "...",
            "foo.",
            "foo ",
            "CON",
            "con.txt",
            "PRN.",
            "AUX",
            "NUL.fb2",
            "COM1",
            "com9.tar.gz",
            "LPT1",
            "LPT9 .txt",
            "   ",
            "a/b",
            "a\\b",
            "../outside",
        ] {
            let err = target_dir(lib, Some(bad)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad}");
        }
        assert_eq!(target_dir(lib, None).unwrap(), lib);
        assert_eq!(target_dir(lib, Some("Sci-Fi")).unwrap(), lib.join("Sci-Fi"));
    }

    #[test]
    fn book_id_accepts_uppercase_extension() {
        assert_eq!(book_id("A — T [flibusta-42].FB2"), Some(42));
        assert_eq!(book_id("A — T [flibusta-42].Fb2"), Some(42));
        assert_eq!(book_id("A — T [flibusta-42].fb2"), Some(42));
        assert_eq!(book_id("A — T [flibusta-42].txt"), None);
    }

    #[test]
    fn book_id_handles_non_ascii_tails_without_panicking() {
        assert_eq!(book_id("X [flibusta-фффф"), None);
        assert_eq!(book_id("X [flibusta-aяяя"), None);
        assert_eq!(book_id("X [flibusta-42].txt"), None);
    }

    #[test]
    fn file_name_for_omits_leading_space_when_author_empty() {
        assert_eq!(
            file_name_for(42, "", "Название", None),
            "Название [flibusta-42].fb2"
        );
        assert_eq!(
            file_name_for(42, "   ", "", None),
            "book-42 [flibusta-42].fb2"
        );
        assert_eq!(
            file_name_for(42, "", "", Some(&("Цикл".into(), Some(1)))),
            "(Цикл · книга 1) [flibusta-42].fb2"
        );
        assert_eq!(book_id(&file_name_for(42, "", "Название", None)), Some(42));
    }

    #[test]
    fn save_indexed_updates_stale_size_skips_zero_and_handles_poisoned_mutex() {
        use std::sync::Mutex;
        let dir = tempfile::tempdir().unwrap();
        let index = Mutex::new(HashMap::new());

        // 0-байтовая книга не попадает в index.
        let zero_name = file_name(10, "A", "Z");
        save_indexed(dir.path(), 10, &zero_name, &mut book(b""), false, &index).unwrap();
        assert!(!index.lock().unwrap().contains_key(&10));

        // Устаревший размер в index обновляется при Exists.
        let real_name = file_name(11, "A", "R");
        let real_path = dir.path().join(&real_name);
        fs::write(&real_path, b"12345").unwrap();
        index.lock().unwrap().insert(
            11,
            StoredBook {
                path: real_path.clone(),
                bytes: 999,
            },
        );
        let outcome =
            save_indexed(dir.path(), 11, &real_name, &mut book(b"x"), false, &index).unwrap();
        assert_eq!(
            outcome,
            WriteOutcome::Exists(StoredBook {
                path: real_path,
                bytes: 5,
            })
        );
        assert_eq!(index.lock().unwrap()[&11].bytes, 5);

        // Отравленный Mutex не вызывает панику.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = index.lock().unwrap();
            panic!("poison");
        }));
        let out = save_indexed(
            dir.path(),
            12,
            &file_name(12, "A", "P"),
            &mut book(b"ok"),
            false,
            &index,
        )
        .unwrap();
        assert!(matches!(out, WriteOutcome::Written(_)));
    }

    #[test]
    fn stored_books_ignores_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.fb2");
        fs::write(&outside_file, b"secret").unwrap();
        let link_path = dir.path().join("A — T [flibusta-99].fb2");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside_file, &link_path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside_file, &link_path).is_ok();
        if linked {
            assert!(scan(dir.path()).unwrap().is_empty());
            assert!(list_books(dir.path()).unwrap().is_empty());
        }
    }

    #[test]
    fn stored_entries_propagate_read_dir_item_errors() {
        let entries = vec![Ok(1u32), Err(io::Error::other("readdir failed"))];
        let result = collect_stored_entries(entries.into_iter(), |_| None);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Other));
    }

    #[cfg(unix)]
    #[test]
    fn saved_book_permissions_follow_umask_like_regular_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("control");
        fs::write(&control, b"x").unwrap();
        let control_mode = fs::metadata(&control).unwrap().permissions().mode() & 0o777;

        let outcome = save(
            dir.path(),
            42,
            &file_name(42, "Author", "Title"),
            &mut book(b"book"),
            false,
        )
        .unwrap();
        let WriteOutcome::Written(saved) = outcome else {
            panic!("expected written outcome");
        };
        let saved_mode = fs::metadata(&saved.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(saved_mode, control_mode);
    }
}
