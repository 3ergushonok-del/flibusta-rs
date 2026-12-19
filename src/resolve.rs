//! Query resolution: turn a free-form query into a concrete list of books.
//!
//! Four query kinds are supported: book id, book title, author name, cycle name.
//! Markup parsers are pure functions over HTML so they can be unit-tested offline.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use scraper::{ElementRef, Html, Selector};
use serde::Serialize;

/// Вид запроса, определённый по аргументу.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryKind {
    /// Числовой id или ссылка /b/<id>.
    Id(u64),
    /// Свободный текст — вид определится поиском.
    Text(String),
}

/// Извлекает числовой id из строки вида "526549" или "/b/526549/fb2".
///
/// Якорная проверка: принимается только положительный числовой id, путь,
/// начинающийся с `/b/`, полный HTTP(S) URL (`https://хост/b/<id>…`) или
/// `//хост/b/<id>`. Идентификатор `0` и произвольный текст с `/b/` в середине
/// отклоняются.
pub fn parse_book_id(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("пустой идентификатор книги".to_string());
    }
    if let Some(rest) = anchored_book_path(trimmed) {
        return parse_id_prefix(rest)
            .ok_or_else(|| format!("не удалось разобрать id из ссылки: {raw}"));
    }
    if trimmed.contains("://") || trimmed.starts_with("//") || trimmed.starts_with('/') {
        return Err(format!("некорректная ссылка на книгу: {raw}"));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "некорректный id книги: {raw} (ожидается число или /b/<id>)"
        ));
    }
    let id = trimmed
        .parse::<u64>()
        .map_err(|_| format!("некорректный id книги: {raw} (ожидается число или /b/<id>)"))?;
    if id == 0 {
        return Err("идентификатор книги должен быть больше 0".to_string());
    }
    Ok(id)
}

fn anchored_book_path(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("/b/") {
        return Some(rest);
    }
    let host_and_path = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
            return None;
        }
        rest
    } else {
        trimmed.strip_prefix("//")?
    };
    let (host, path) = host_and_path.split_once('/')?;
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    path.strip_prefix("b/")
}

fn parse_id_prefix(rest: &str) -> Option<u64> {
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    let digits = &rest[..digits_len];
    // После цифр допустим только конец, '/', '?' или '#' — не буква/цифра.
    match rest[digits_len..].chars().next() {
        None | Some('/' | '?' | '#') => digits.parse::<u64>().ok().filter(|&id| id != 0),
        _ => None,
    }
}

/// Классифицирует аргумент без сетевых запросов.
pub fn classify(raw: &str) -> QueryKind {
    let query = raw.trim();
    match parse_book_id(query) {
        Ok(id) => QueryKind::Id(id),
        Err(_) => QueryKind::Text(query.to_string()),
    }
}

/// Одна найденная книга.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Candidate {
    pub id: u64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Номер внутри цикла, если известен.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
}

/// Найденный автор.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuthorHit {
    pub id: u64,
    pub name: String,
}

/// Найденный цикл.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CycleHit {
    pub id: u64,
    pub name: String,
    pub book_count: Option<u32>,
}

pub fn normalized_text(value: &str) -> String {
    value
        .to_lowercase()
        .replace('ё', "е")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn element_text(element: ElementRef<'_>) -> String {
    element
        .text()
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

static LINKS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("static selector"));
static ROWS: LazyLock<Selector> = LazyLock::new(|| Selector::parse("li").expect("static selector"));
static CHECKBOXES: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input[name^='bchk']").expect("static selector"));

fn extract_link_path(href: &str) -> Option<&str> {
    let raw = href.trim().split(['?', '#']).next()?;
    if let Some((scheme, rest)) = raw.split_once("://") {
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
            return None;
        }
        let slash = rest.find('/')?;
        let host = &rest[..slash];
        if host.is_empty() || host.chars().any(char::is_whitespace) {
            return None;
        }
        return Some(&rest[slash..]);
    }
    if let Some(rest) = raw.strip_prefix("//") {
        let slash = rest.find('/')?;
        let host = &rest[..slash];
        if host.is_empty() || host.chars().any(char::is_whitespace) {
            return None;
        }
        return Some(&rest[slash..]);
    }
    Some(raw)
}

fn id_from_link(link: ElementRef<'_>, prefix: &str) -> Option<u64> {
    let path = extract_link_path(link.value().attr("href")?)?;
    let id = path
        .strip_prefix(prefix)?
        .trim_end_matches('/')
        .parse::<u64>()
        .ok()?;
    (id != 0).then_some(id)
}

/// URL поиска книг.
pub fn search_books_url(q: &str) -> String {
    format!("/booksearch?ask={}&chb=on", urlencode(q))
}

/// URL поиска авторов.
pub fn search_authors_url(q: &str) -> String {
    format!("/booksearch?ask={}&cha=on", urlencode(q))
}

/// URL поиска серий.
pub fn search_cycles_url(q: &str) -> String {
    format!("/booksearch?ask={}&chs=on", urlencode(q))
}

pub fn author_url(id: u64) -> String {
    format!("/a/{id}")
}

pub fn cycle_url(id: u64) -> String {
    format!("/sequence/{id}")
}

/// Минимальное процентное кодирование для кириллицы и спецсимволов.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b' ' => {
                if *b == b' ' {
                    out.push('+');
                } else {
                    out.push(*b as char);
                }
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

const SECTION_MARKERS: [&str; 3] = ["Найденные писатели", "Найденные серии", "Найденные книги"];

fn find_raw_end_tag(html: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = from;
    while i + 2 + tag.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag.len()].eq_ignore_ascii_case(tag.as_bytes())
        {
            let after = i + 2 + tag.len();
            if after < bytes.len() && (bytes[after] == b'>' || bytes[after].is_ascii_whitespace()) {
                if let Some(rel_gt) = bytes[after..].iter().position(|&b| b == b'>') {
                    return Some(after + rel_gt + 1);
                }
            }
        }
        i += 1;
    }
    None
}

/// Ищет заголовок секции в HTML, игнорируя атрибуты тегов, комментарии,
/// `<title>`, `<script>`, `<style>` и `<textarea>`. Сначала ищет внутри `<h1>..<h6>`,
/// затем — в обычном тексте. Возвращает диапазон байт совпадения `(start, end)`.
fn find_section_marker(html: &str, marker: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let mut in_tag = false;
    let mut quote: Option<u8> = None;
    let mut heading_depth = 0usize;
    let mut skip_depth = 0usize;
    let mut text_fallback: Option<(usize, usize)> = None;
    let mut i = from;
    while i < bytes.len() {
        let b = bytes[i];
        if in_tag {
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if b == b'<' {
            let rest = &html[i + 1..];
            if let Some(comment) = rest.strip_prefix("!--") {
                if let Some(end_rel) = comment.find("-->") {
                    i = i + 1 + 3 + end_rel + 3;
                    continue;
                }
                break;
            }
            if let Some(tag_name) = parse_tag_name(rest) {
                let closing = rest.starts_with('/');
                if !closing && is_raw_text_tag(tag_name) {
                    if let Some(tag_close) = bytes[i + 1..].iter().position(|&ch| ch == b'>') {
                        let content_start = i + 2 + tag_close;
                        if let Some(after_end) = find_raw_end_tag(html, content_start, tag_name) {
                            i = after_end;
                            continue;
                        }
                        break;
                    }
                }
                if tag_name.eq_ignore_ascii_case("title") {
                    if closing {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else {
                        skip_depth += 1;
                    }
                } else if is_heading_tag(tag_name) {
                    if closing {
                        heading_depth = heading_depth.saturating_sub(1);
                    } else {
                        heading_depth += 1;
                    }
                }
            }
            in_tag = true;
            i += 1;
            continue;
        }
        if skip_depth == 0 && html.is_char_boundary(i) && html[i..].starts_with(marker) {
            let span = (i, i + marker.len());
            if heading_depth > 0 {
                return Some(span);
            }
            if text_fallback.is_none() {
                text_fallback = Some(span);
            }
        }
        i += 1;
    }
    text_fallback
}

fn parse_tag_name(after_lt: &str) -> Option<&str> {
    let s = after_lt.strip_prefix('/').unwrap_or(after_lt);
    let len = s.bytes().take_while(|b| b.is_ascii_alphanumeric()).count();
    (len > 0).then(|| &s[..len])
}

fn is_raw_text_tag(name: &str) -> bool {
    name.eq_ignore_ascii_case("script")
        || name.eq_ignore_ascii_case("style")
        || name.eq_ignore_ascii_case("textarea")
}

fn is_heading_tag(name: &str) -> bool {
    name.len() == 2
        && (name.as_bytes()[0] == b'h' || name.as_bytes()[0] == b'H')
        && matches!(name.as_bytes()[1], b'1'..=b'6')
}

fn search_section(html: &str, heading: &str) -> Html {
    let Some((_, start)) = find_section_marker(html, heading, 0) else {
        return Html::parse_fragment("");
    };
    let end = SECTION_MARKERS
        .into_iter()
        .filter(|marker| *marker != heading)
        .filter_map(|marker| find_section_marker(html, marker, start).map(|(pos, _)| pos))
        .min()
        .unwrap_or(html.len());
    Html::parse_fragment(&html[start..end])
}

pub fn parse_authors(html: &str) -> Vec<AuthorHit> {
    let section = search_section(html, "Найденные писатели");
    let mut seen = HashSet::new();
    section
        .select(&LINKS)
        .filter_map(|link| {
            let id = id_from_link(link, "/a/")?;
            let name = element_text(link);
            (!name.is_empty() && seen.insert(id)).then_some(AuthorHit { id, name })
        })
        .collect()
}

pub fn parse_cycles(html: &str) -> Vec<CycleHit> {
    let section = search_section(html, "Найденные серии");
    let mut seen = HashSet::new();
    section
        .select(&LINKS)
        .filter_map(|link| {
            let id = id_from_link(link, "/sequence/")?;
            let name = element_text(link);
            if name.is_empty() || !seen.insert(id) {
                return None;
            }
            let book_count = link
                .next_siblings()
                .filter_map(|node| node.value().as_text())
                .find_map(|text| {
                    let (before, _) = text.split_once("книг")?;
                    before
                        .trim_end()
                        .rsplit(|ch: char| !ch.is_ascii_digit())
                        .next()?
                        .parse()
                        .ok()
                });
            Some(CycleHit {
                id,
                name,
                book_count,
            })
        })
        .collect()
}

/// Разбирает автора только внутри карточки конкретной книги.
pub fn parse_books(html: &str) -> Vec<Candidate> {
    let doc = if find_section_marker(html, "Найденные книги", 0).is_some() {
        search_section(html, "Найденные книги")
    } else {
        Html::parse_fragment(html)
    };
    let mut seen = HashSet::new();
    doc.select(&ROWS)
        .filter_map(|row| {
            let row_links: Vec<ElementRef<'_>> = row
                .select(&LINKS)
                .filter(|link| {
                    link.ancestors()
                        .filter_map(ElementRef::wrap)
                        .find(|elem| elem.value().name() == "li")
                        .is_some_and(|parent| parent.id() == row.id())
                })
                .collect();
            let (id, title) = row_links.iter().copied().find_map(book_link)?;
            let author = row_links
                .iter()
                .copied()
                .filter(|link| id_from_link(*link, "/a/").is_some())
                .map(element_text)
                .find(|name| !name.is_empty());
            seen.insert(id).then_some(Candidate {
                id,
                title,
                author,
                order: None,
            })
        })
        .collect()
}

fn book_link(link: ElementRef<'_>) -> Option<(u64, String)> {
    let id = id_from_link(link, "/b/")?;
    let title = element_text(link);
    (!title.is_empty()).then_some((id, title))
}

fn elem_key(el: ElementRef<'_>) -> usize {
    std::ptr::from_ref(el.value()) as usize
}

pub fn parse_author_page(html: &str) -> Vec<Candidate> {
    let doc = Html::parse_fragment(html);
    let elements: Vec<ElementRef<'_>> = doc.select(&ALL_ELEMENTS).collect();
    let mut positions: HashMap<usize, usize> = HashMap::with_capacity(elements.len());
    for (idx, element) in elements.iter().enumerate() {
        positions.insert(elem_key(*element), idx);
    }
    let mut excluded: HashSet<usize> = HashSet::new();
    for element in &elements {
        let parent_excluded = element
            .parent()
            .and_then(ElementRef::wrap)
            .is_some_and(|parent| excluded.contains(&elem_key(parent)));
        if parent_excluded || is_chrome_or_sidebar(*element) {
            excluded.insert(elem_key(*element));
        }
    }
    let scope = works_scope(&doc, &elements, &positions, &excluded);
    let mut seen = HashSet::new();
    let mut books: Vec<Candidate> = doc
        .select(&LINKS)
        .filter(|link| in_works_scope(*link, scope.as_ref(), &positions, &excluded))
        .filter_map(book_link)
        .filter(|(id, _)| seen.insert(*id))
        .map(|(id, title)| Candidate {
            id,
            title,
            author: None,
            order: None,
        })
        .collect();
    // Одно название — одно издание: дубли одного романа в разных загрузках
    // схлопываем по правилу D10; разные тома (разные нормализованные
    // названия, напр. «… Том 1» и «… Том 2») остаются отдельными книгами.
    books = dedupe_by_title(std::mem::take(&mut books));
    books
}

/// Граница блока произведений на странице автора, если разметка её даёт.
#[derive(Clone, Copy)]
enum WorksScope {
    /// Диапазон позиций в pre-order внутри контейнера (start..=end).
    ContainerRange(usize, usize),
    /// Диапазон между заголовком блока и следующим заголовком (позиции в порядке документа).
    HeadingRange(usize, usize),
}

static ALL_ELEMENTS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("*").expect("static selector"));

fn marker_text(element: ElementRef<'_>) -> String {
    let mut text = element
        .value()
        .attr("id")
        .unwrap_or_default()
        .to_lowercase();
    text.push(' ');
    text.push_str(
        &element
            .value()
            .attr("class")
            .unwrap_or_default()
            .to_lowercase(),
    );
    text
}

fn has_cross_sell_marker(element: ElementRef<'_>) -> bool {
    let markers = marker_text(element);
    [
        "recommend",
        "related",
        "similar",
        "also",
        "похож",
        "рекоменд",
    ]
    .iter()
    .any(|m| markers.contains(m))
}

fn is_chrome_or_sidebar(element: ElementRef<'_>) -> bool {
    if has_cross_sell_marker(element) {
        return true;
    }
    let tag = element.value().name();
    if matches!(
        tag,
        "aside" | "nav" | "header" | "footer" | "script" | "style"
    ) {
        return true;
    }
    let markers = marker_text(element);
    [
        "sidebar",
        "side-bar",
        "aside",
        "widget",
        "nav",
        "menu",
        "footer",
        "header",
        "popular",
        "top-book",
        "top_book",
        "recent",
        "latest",
        "random",
        "comment",
        "forum",
        "poll",
        "banner",
        "advert",
        "promo",
        "популярн",
        "новинк",
        "меню",
        "сайдбар",
    ]
    .iter()
    .any(|m| markers.contains(m))
}

fn has_works_marker(element: ElementRef<'_>) -> bool {
    if is_chrome_or_sidebar(element) || matches!(element.value().name(), "html" | "head" | "body") {
        return false;
    }
    let markers = marker_text(element);
    ["book", "work", "bibliogr", "произведен"]
        .iter()
        .any(|m| markers.contains(m))
}

fn works_scope(
    document: &Html,
    elements: &[ElementRef<'_>],
    positions: &HashMap<usize, usize>,
    excluded: &HashSet<usize>,
) -> Option<WorksScope> {
    // Размеры поддеревьев за O(N) обратным проходом по pre-order.
    let mut subtree_sizes = vec![1usize; elements.len()];
    for idx in (0..elements.len()).rev() {
        if let Some(parent) = elements[idx].parent().and_then(ElementRef::wrap) {
            if let Some(&parent_idx) = positions.get(&elem_key(parent)) {
                subtree_sizes[parent_idx] += subtree_sizes[idx];
            }
        }
    }

    let mut candidate_books: HashMap<usize, HashSet<u64>> = HashMap::new();
    for element in elements {
        let key = elem_key(*element);
        if !excluded.contains(&key) && has_works_marker(*element) {
            candidate_books.insert(key, HashSet::new());
        }
    }
    if !candidate_books.is_empty() {
        for link in document.select(&LINKS) {
            if excluded.contains(&elem_key(link)) {
                continue;
            }
            let Some((id, _)) = book_link(link) else {
                continue;
            };
            for ancestor in link.ancestors().filter_map(ElementRef::wrap) {
                if let Some(ids) = candidate_books.get_mut(&elem_key(ancestor)) {
                    ids.insert(id);
                }
            }
        }
    }

    // 1) Контейнер с маркером блока произведений: больше всего книг внутри,
    //    при равенстве — меньшее поддерево (вложенный список точнее внешней обёртки).
    let mut best: Option<(usize, usize, usize)> = None; // (pos, book_count, subtree_size)
    for (node_key, ids) in &candidate_books {
        if ids.is_empty() {
            continue;
        }
        let pos = positions[node_key];
        let size = subtree_sizes[pos];
        let count = ids.len();
        let better = match best {
            None => true,
            Some((_, best_count, best_size)) => {
                count > best_count || (count == best_count && size < best_size)
            }
        };
        if better {
            best = Some((pos, count, size));
        }
    }
    if let Some((pos, _, size)) = best {
        return Some(WorksScope::ContainerRange(pos, pos + size - 1));
    }

    // 2) Заголовок блока («Книги автора», «Произведения») до следующего заголовка.
    static HEADINGS: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("h1, h2, h3, h4").expect("static selector"));
    let headings: Vec<ElementRef<'_>> = document
        .select(&HEADINGS)
        .filter(|h| !excluded.contains(&elem_key(*h)))
        .collect();
    for (index, heading) in headings.iter().enumerate() {
        let text = element_text(*heading).to_lowercase();
        if ![
            "книги автора",
            "произведения",
            "список книг",
            "books by",
            "works by",
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            continue;
        }
        let start = *positions.get(&elem_key(*heading))?;
        let end = headings
            .get(index + 1)
            .and_then(|next| positions.get(&elem_key(*next)).copied())
            .unwrap_or(usize::MAX);
        return Some(WorksScope::HeadingRange(start, end));
    }
    None
}

fn in_works_scope(
    link: ElementRef<'_>,
    scope: Option<&WorksScope>,
    positions: &HashMap<usize, usize>,
    excluded: &HashSet<usize>,
) -> bool {
    let key = elem_key(link);
    if excluded.contains(&key) {
        return false;
    }
    let Some(&pos) = positions.get(&key) else {
        return false;
    };
    match scope {
        None => true,
        Some(WorksScope::ContainerRange(start, end)) => pos >= *start && pos <= *end,
        Some(WorksScope::HeadingRange(start, end)) => pos > *start && pos < *end,
    }
}

fn parse_order_text(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('-') {
        return rest
            .trim_start()
            .split_once('.')
            .and_then(|(number, _)| number.trim().parse().ok());
    }
    if let Some((number, _)) = trimmed.split_once('.') {
        let num = number.trim();
        if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
            return num.parse().ok();
        }
    }
    None
}

fn find_sequence_row_container(input: ElementRef<'_>) -> Option<ElementRef<'_>> {
    input.ancestors().filter_map(ElementRef::wrap).find(|el| {
        if !matches!(el.value().name(), "tr" | "li" | "p" | "div" | "dd") {
            return false;
        }
        let mut checkboxes = el.select(&CHECKBOXES);
        checkboxes.next().is_some() && checkboxes.next().is_none()
    })
}

pub fn parse_sequence_page(html: &str) -> Vec<Candidate> {
    let doc = Html::parse_fragment(html);
    let mut seen = HashSet::new();
    let mut books = Vec::new();
    for input in doc.select(&CHECKBOXES) {
        let Some(id) = input
            .value()
            .attr("name")
            .and_then(|name| name.strip_prefix("bchk"))
            .and_then(|digits| digits.parse::<u64>().ok())
            .filter(|&id| id != 0)
        else {
            continue;
        };
        let mut order = None;
        let mut matched: Option<(u64, String)> = None;
        for node in input.next_siblings() {
            if let Some(text) = node.value().as_text() {
                if order.is_none() {
                    order = parse_order_text(text);
                }
            } else if let Some(element) = ElementRef::wrap(node) {
                if CHECKBOXES.matches(&element) || element.select(&CHECKBOXES).next().is_some() {
                    break;
                }
                let candidate = std::iter::once(element)
                    .chain(element.select(&LINKS))
                    .filter_map(book_link)
                    .find(|(book_id, _)| *book_id == id);
                if let Some(found) = candidate {
                    matched = Some(found);
                    break;
                }
            }
        }
        // Фолбэк для табличной/обёрнутой разметки (<tr><td><input></td>...</tr>, <div><span><input></span>...</div>).
        if matched.is_none() {
            if let Some(container) = find_sequence_row_container(input) {
                if let Some(found) = container
                    .select(&LINKS)
                    .filter_map(book_link)
                    .find(|(book_id, _)| *book_id == id)
                {
                    if order.is_none() {
                        for text in container.text() {
                            if let Some(parsed) = parse_order_text(text) {
                                order = Some(parsed);
                                break;
                            }
                        }
                    }
                    matched = Some(found);
                }
            }
        }
        if let Some((id, title)) = matched {
            if seen.insert(id) {
                books.push(Candidate {
                    id,
                    title,
                    author: None,
                    order,
                });
            }
        }
    }
    books.sort_by_key(|item| (item.order.unwrap_or(u32::MAX), item.id));
    books
}

/// Нормализует название для сравнения: без квадратных и круглых скобок, нижний
/// регистр. Скобочные группы с номером тома/части сохраняются, чтобы
/// «Саган (Том 1)» и «Саган (Том 2)» не считались одним изданием.
pub fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut groups = Vec::new();
    let mut group = String::new();
    let mut stack: Vec<char> = Vec::new();
    for c in s.chars() {
        match c {
            '(' | '[' => {
                if stack.is_empty() {
                    group.clear();
                } else {
                    group.push(c);
                }
                stack.push(c);
            }
            ')' | ']' => {
                let expected = if c == ')' { '(' } else { '[' };
                if let Some(open) = stack.pop() {
                    if open == expected && stack.is_empty() {
                        if is_volume_group(&group) {
                            groups.push(group.trim().to_string());
                        }
                        group.clear();
                    } else if open == expected {
                        group.push(c);
                    } else {
                        stack.push(open);
                    }
                }
            }
            _ if stack.is_empty() => out.push(c),
            _ => group.push(c),
        }
    }
    for group in groups {
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str(&group);
    }
    out.to_lowercase()
        .replace('ё', "е")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_roman_numeral(word: &str) -> bool {
    matches!(
        word,
        "i" | "ii"
            | "iii"
            | "iv"
            | "v"
            | "vi"
            | "vii"
            | "viii"
            | "ix"
            | "x"
            | "xi"
            | "xii"
            | "xiii"
            | "xiv"
            | "xv"
    )
}

fn is_volume_group(content: &str) -> bool {
    let lower = content.to_lowercase().replace('ё', "е");
    let has_number = lower.chars().any(|c| c.is_ascii_digit())
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(is_roman_numeral);
    if !has_number {
        return false;
    }
    lower.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "том"
                | "тома"
                | "томов"
                | "часть"
                | "части"
                | "книга"
                | "книги"
                | "кн"
                | "выпуск"
                | "vol"
                | "volume"
                | "book"
                | "part"
                | "tome"
        )
    })
}

/// Правило D10: выбирает одно издание из нескольких вариантов одной книги.
///
/// Приоритет (от главного):
/// 1. Ближе к запросу `wanted` по нормализованному названию (точное совпадение лучше).
/// 2. Короче нормализованное название — меньше мусора вроде «сборник», «том 1-2».
/// 3. Наличие `[...]` — признак настоящего перевода. Сравнивается **раньше**
///    сырой длины: иначе у одинаковой нормализованной базы вариант со скобками
///    всегда длиннее сырого и критерий никогда не срабатывает.
/// 4. Короче сырое название.
/// 5. Больше id — более поздняя загрузка.
pub fn pick_best(
    variants: &[Candidate],
    wanted: Option<&str>,
) -> Option<(Candidate, Vec<Candidate>)> {
    if variants.is_empty() {
        return None;
    }
    let want_norm = wanted.map(normalize_title);

    let mut scored: Vec<(u8, usize, u8, usize, u64, &Candidate)> = variants
        .iter()
        .map(|c| {
            let norm = normalize_title(&c.title);
            let exact = match &want_norm {
                Some(w) if norm == *w => 0u8,
                Some(w) if norm.contains(w.as_str()) => 1u8,
                _ => 2u8,
            };
            let has_bracket = c.title.contains('[') as u8;
            (
                exact,
                norm.chars().count(),
                has_bracket,
                c.title.chars().count(),
                c.id,
                c,
            )
        })
        .collect();

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(b.2.cmp(&a.2))
            .then(a.3.cmp(&b.3))
            .then(b.4.cmp(&a.4))
    });

    let best = scored[0].5.clone();
    let rest = variants
        .iter()
        .filter(|c| c.id != best.id)
        .cloned()
        .collect();
    Some((best, rest))
}

/// Схлопывает издания одного названия в одно (по D10), сохраняя разные тома.
///
/// Ключ группы — (номер в цикле, нормализованное название без скобок):
/// «Путь королей» и «Путь королей [The Way of Kings-ru]» — одно издание,
/// а «… Том 1» / «… Том 2» и книги с разными номерами цикла — разные книги.
/// Применяется и с `order`, и без (страница автора).
pub fn dedupe_by_title(items: Vec<Candidate>) -> Vec<Candidate> {
    let mut groups: HashMap<(Option<u32>, String), usize> = HashMap::new();
    let mut out: Vec<Candidate> = Vec::new();
    for item in items {
        let key = (item.order, normalize_title(&item.title));
        if let Some(index) = groups.get(&key).copied() {
            let wanted = out[index].title.clone();
            let pair = vec![out[index].clone(), item];
            if let Some((best, _)) = pick_best(&pair, Some(&wanted)) {
                out[index] = best;
            }
            continue;
        }
        groups.insert(key, out.len());
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_plain_id() {
        assert_eq!(classify("526549"), QueryKind::Id(526549));
    }

    #[test]
    fn classifies_link() {
        assert_eq!(classify("/b/526549/fb2"), QueryKind::Id(526549));
        assert_eq!(
            classify("https://flibusta.is/b/463175"),
            QueryKind::Id(463175)
        );
    }

    #[test]
    fn classifies_free_text() {
        assert_eq!(
            classify("Брендон Сандерсон"),
            QueryKind::Text("Брендон Сандерсон".into())
        );
    }

    #[test]
    fn classifies_cycle_name_as_text() {
        assert_eq!(
            classify("Архив Буресвета"),
            QueryKind::Text("Архив Буресвета".into())
        );
    }

    #[test]
    fn search_cards_decode_entities_without_borrowing_another_author() {
        let html = r#"<ul><li><a href="/b/1">Книга &amp; свет</a></li>
            <li><a href="/b/2">Другая книга</a> <a href="/a/7">Анна Романова</a></li></ul>"#;
        let found = parse_books(html);
        assert_eq!(found[0].title, "Книга & свет");
        assert_eq!(found[0].author, None);
        assert_eq!(found[1].author.as_deref(), Some("Анна Романова"));
    }

    #[test]
    fn related_titles_and_same_titles_in_different_volumes_stay_distinct() {
        let html = r#"<input name="bchk1"> - 1. <a href="/b/1">Северный ветер</a>
                      <input name="bchk2"> - 2. <a href="/b/2">Северный ветер: Возвращение</a>
                      <input name="bchk3"> - 3. <a href="/b/3">Северный ветер</a>"#;
        let found = dedupe_by_title(parse_sequence_page(html));
        assert_eq!(
            found.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn builds_encoded_urls() {
        let u = search_cycles_url("Архив Буресвета");
        assert!(u.contains("chs=on"));
        assert!(u.contains("%D0"));
        assert!(!u.contains(' '));
    }

    #[test]
    fn parses_author_search_block() {
        let html = r#"
        <h3>Найденные писатели (1 - 2 из 2):</h3>
        <ul><li><a href="/a/24262">Брендон Сандерсон</a></li>
        <li><a href="/a/245875">Кэтрин Сандерсон</a></li></ul>
        "#;
        let a = parse_authors(html);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].id, 24262);
        assert_eq!(a[0].name, "Брендон Сандерсон");
    }

    #[test]
    fn parses_cycle_search_block() {
        let html = r#"
        <h3>Найденные серии (1 - 1 из 1):</h3>
        <ul><li><a href="/sequence/110115">Космер. <b>Архив</b> <b>Буресвета</b></a> (15 книг)</li></ul>
        "#;
        let c = parse_cycles(html);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].id, 110115);
        assert_eq!(c[0].book_count, Some(15));
        assert!(c[0].name.contains("Архив"));
    }

    #[test]
    fn parses_book_search_results() {
        let html = r#"
        <ul><li><a href="/b/526549"><b>Путь</b> <b>королей</b> [The Way of Kings-ru]</a> - <a href="/a/24262">Брендон Сандерсон</a></li>
        <li><a href="/b/324064"><b>Путь</b> <b>королей</b></a> - <a href="/a/56663">Татьяна Алексеевна Форш</a></li></ul>
        "#;
        let books = parse_books(html);
        assert_eq!(books.len(), 2);
        assert_eq!(books[0].id, 526549);
        assert_eq!(books[0].author.as_deref(), Some("Брендон Сандерсон"));
        assert!(books[0].title.contains("The Way of Kings"));
    }

    #[test]
    fn parses_sequence_page_with_order() {
        let html = r#"
        <input type="checkbox" id="-1" name="bchk526549"> - 1.  <a href="/b/526549">Путь королей</a> [The Way of Kings-ru]  <span>8504K, 1175 с.</span> <a href="/b/526549/read">(читать)</a>
        <input type="checkbox" id="-2" name="bchk503589"> - 2.  <a href="/b/503589">Гранетанцор</a>
        <input type="checkbox" id="-3" name="bchk463175"> - 2.  <a href="/b/463175">Слова сияния</a>
        "#;
        let books = parse_sequence_page(html);
        assert_eq!(books.len(), 3);
        assert_eq!(books[0].id, 526549);
        assert_eq!(books[0].order, Some(1));
        assert_eq!(books[0].title, "Путь королей");
        // порядок: 1, 2, 2
        assert_eq!(books[1].order, Some(2));
        assert_eq!(books[2].order, Some(2));
    }

    #[test]
    fn parses_author_page_skipping_service_links() {
        let html = r#"
        <a href="/b/203749">Алькатрас и Пески Рашида</a>
        <a href="/b/203749/read">(читать)</a>
        <a href="/b/203749/fb2">(fb2)</a>
        <a href="/b/217009">Пепел и сталь</a>
        "#;
        let books = parse_author_page(html);
        assert_eq!(books.len(), 2);
        assert_eq!(books[0].id, 203749);
        assert_eq!(books[1].id, 217009);
    }

    #[test]
    fn dedupes_same_id() {
        let html = r#"
        <a href="/b/203749">Книга</a>
        <a href="/b/203749">Книга</a>
        "#;
        assert_eq!(parse_author_page(html).len(), 1);
    }

    #[test]
    fn picks_variant_with_bracket_and_higher_id() {
        let v = vec![
            Candidate {
                id: 330615,
                title: "Обреченное королевство".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 526549,
                title: "Путь королей [The Way of Kings-ru]".into(),
                author: None,
                order: None,
            },
        ];
        let (best, rest) = pick_best(&v, Some("Путь королей")).unwrap();
        assert_eq!(best.id, 526549);
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn bracket_wins_on_same_normalized_base_despite_lower_id_and_longer_raw() {
        // Одинаковая нормализованная база: решает именно скобка, а не id/сырая длина.
        let v = vec![
            Candidate {
                id: 999_999,
                title: "Путь королей".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 1,
                title: "Путь королей [The Way of Kings-ru]".into(),
                author: None,
                order: None,
            },
        ];
        let (best, _) = pick_best(&v, Some("Путь королей")).unwrap();
        assert_eq!(best.id, 1);
    }

    #[test]
    fn author_page_uses_works_block_and_dedupes_editions_keeping_volumes() {
        let html = r#"
        <div id="author-books"><ul>
          <li><a href="/b/1">Путь королей</a></li>
          <li><a href="/b/2">Путь королей [The Way of Kings-ru]</a></li>
          <li><a href="/b/3">Слова сияния. Том 1</a></li>
          <li><a href="/b/4">Слова сияния. Том 2</a></li>
        </ul></div>
        <div class="recommended-books"><a href="/b/5">Чужая книга</a></div>
        <a href="/b/6">Похожая вне блока</a>
        "#;
        let books = parse_author_page(html);
        assert_eq!(
            books.iter().map(|b| b.id).collect::<Vec<_>>(),
            [2, 3, 4],
            "скобки-выпускник D10, тома сохранены, кросс-продажи отсечены: {books:?}"
        );
    }

    #[test]
    fn author_page_heading_scope_stops_at_next_heading() {
        let html = r#"
        <h3>Книги автора</h3>
        <a href="/b/1">Первая</a>
        <h3>Похожие книги</h3>
        <a href="/b/2">Чужая</a>
        "#;
        let books = parse_author_page(html);
        assert_eq!(books.iter().map(|b| b.id).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn dedupe_without_order_keeps_distinct_volumes() {
        let items = vec![
            Candidate {
                id: 1,
                title: "Название. Том 1".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 2,
                title: "Название. Том 2".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 3,
                title: "Название. Том 1 [серия]".into(),
                author: None,
                order: None,
            },
        ];
        let out = dedupe_by_title(items);
        assert_eq!(out.iter().map(|c| c.id).collect::<Vec<_>>(), [3, 2]);
    }

    #[test]
    fn dedupe_keeps_volumes_marked_in_brackets() {
        let items = vec![
            Candidate {
                id: 1,
                title: "Саган (Том 1)".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 2,
                title: "Саган (Том 2)".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 3,
                title: "Саган (Том 1) [доп. издание]".into(),
                author: None,
                order: None,
            },
        ];
        let out = dedupe_by_title(items);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out.iter().map(|c| c.id).collect::<Vec<_>>(),
            [3, 2],
            "тома в скобках различны, издания одного тома схлопываются"
        );
        let html = r#"<div id="author-books">
            <a href="/b/1">Саган (Том 1)</a>
            <a href="/b/2">Саган (Том 2)</a>
        </div>"#;
        assert_eq!(
            parse_author_page(html)
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(normalize_title("Саган (Том 1)"), "саган том 1");
        assert_eq!(normalize_title("Путь королей [The Way]"), "путь королей");
    }

    #[test]
    fn prefers_exact_title_over_collection() {
        // Сборник с большим id и скобками не должен выигрывать у чистого тома.
        let v = vec![
            Candidate {
                id: 513209,
                title: "Пепел и сталь [сборник][Одиннадцатый металл, Пепел и сталь]".into(),
                author: None,
                order: None,
            },
            Candidate {
                id: 217009,
                title: "Пепел и сталь [The Final Empire-ru]".into(),
                author: None,
                order: None,
            },
        ];
        let (best, _) = pick_best(&v, Some("Пепел и сталь")).unwrap();
        assert_eq!(best.id, 217009);
    }

    #[test]
    fn normalize_strips_brackets_and_case() {
        assert_eq!(normalize_title("Путь королей [The Way]"), "путь королей");
        assert_eq!(normalize_title("СЛОВА (сияния)"), "слова");
        assert_eq!(
            normalize_title("Ветер и Правда. Том 1"),
            "ветер и правда. том 1"
        );
    }

    #[test]
    fn dedupe_collapses_same_titles() {
        let items = vec![
            Candidate {
                id: 463175,
                title: "Слова сияния".into(),
                author: None,
                order: Some(2),
            },
            Candidate {
                id: 495162,
                title: "Слова сияния".into(),
                author: None,
                order: Some(2),
            },
            Candidate {
                id: 503589,
                title: "Гранетанцор".into(),
                author: None,
                order: Some(2),
            },
        ];
        let out = dedupe_by_title(items);
        assert_eq!(out.len(), 2);
        let titles: Vec<&str> = out.iter().map(|c| c.title.as_str()).collect();
        assert!(titles.contains(&"Слова сияния"));
        assert!(titles.contains(&"Гранетанцор"));
    }

    #[test]
    fn pick_best_on_empty_is_none() {
        assert!(pick_best(&[], None).is_none());
    }

    #[test]
    fn empty_html_yields_nothing() {
        assert!(parse_authors("<html></html>").is_empty());
        assert!(parse_cycles("<html></html>").is_empty());
        assert!(parse_books("<html></html>").is_empty());
        assert!(parse_sequence_page("<html></html>").is_empty());
    }

    #[test]
    fn parse_book_id_validates_scheme_host_and_nonzero() {
        assert_eq!(parse_book_id("526549").unwrap(), 526549);
        assert_eq!(parse_book_id("https://flibusta.is/b/42/fb2").unwrap(), 42);
        assert_eq!(parse_book_id("//flibusta.is/b/7").unwrap(), 7);
        assert!(parse_book_id("0").is_err());
        assert!(parse_book_id("/b/0").is_err());
        assert!(parse_book_id(":///b/123").is_err());
        assert!(parse_book_id("https:///b/123").is_err());
        assert!(parse_book_id("ftp://flibusta.is/b/123").is_err());
        assert_eq!(classify("0"), QueryKind::Text("0".into()));
    }

    #[test]
    fn parse_books_handles_author_before_book_and_scopes_to_books_section() {
        let html = r#"
        <input name="ask" value="Найденные книги">
        <h3>Найденные писатели</h3>
        <ul><li><a href="/a/1">Писатель</a></li></ul>
        <h3>Найденные книги</h3>
        <ul>
            <li><a href="/a/7">Автор До</a> — <a href="/b/10">Книга</a></li>
        </ul>
        <h3>Найденные серии</h3>
        <ul><li><a href="/b/99">Чужая</a></li></ul>
        "#;
        let books = parse_books(html);
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].id, 10);
        assert_eq!(books[0].author.as_deref(), Some("Автор До"));
    }

    #[test]
    fn author_page_ignores_sidebar_books_and_supports_absolute_urls() {
        let html = r#"
        <div id="sidebar"><div class="top-books"><a href="/b/999">Популярное</a></div></div>
        <aside class="books"><a href="/b/998">Сайдбар</a></aside>
        <div id="author-books"><a href="https://flibusta.is/b/101">Своя книга</a></div>
        "#;
        let books = parse_author_page(html);
        assert_eq!(books.iter().map(|b| b.id).collect::<Vec<_>>(), [101]);
    }

    #[test]
    fn parses_tabular_and_wrapped_sequence_markup() {
        let html = r#"
        <table>
            <tr><td><input name="bchk10"></td><td>2.</td><td><a href="/b/10">Вторая</a></td></tr>
            <tr><td><span><input name="bchk20"></span></td><td>1.</td><td><a href="https://flibusta.is/b/20">Первая</a></td></tr>
        </table>
        "#;
        let books = parse_sequence_page(html);
        assert_eq!(books.len(), 2);
        assert_eq!(books[0].id, 20);
        assert_eq!(books[0].order, Some(1));
        assert_eq!(books[1].id, 10);
        assert_eq!(books[1].order, Some(2));
    }

    #[test]
    fn parse_book_id_rejects_plus_and_section_marker_skips_comments_and_scripts() {
        assert!(parse_book_id("+42").is_err());
        assert_eq!(classify("+42"), QueryKind::Text("+42".into()));

        let html = r#"
        <!-- <h3>Найденные книги</h3> -->
        <script>if (a < b && "<h3>Найденные книги</h3>") {}</script>
        <h3>Найденные книги</h3>
        <ul><li><a href="/b/77">Настоящая книга</a></li></ul>
        "#;
        let books = parse_books(html);
        assert_eq!(books.iter().map(|b| b.id).collect::<Vec<_>>(), [77]);
    }

    #[test]
    fn dedupe_keeps_roman_numeral_volumes() {
        let candidates = vec![
            Candidate {
                id: 1,
                title: "Эпопея (Том I)".into(),
                author: Some("Автор".into()),
                order: None,
            },
            Candidate {
                id: 2,
                title: "Эпопея (Том II)".into(),
                author: Some("Автор".into()),
                order: None,
            },
        ];
        let deduped = dedupe_by_title(candidates);
        assert_eq!(deduped.len(), 2);
    }
}
