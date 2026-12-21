//! Экран 1: Очередь и прогресс загрузок (MVP).

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Gauge, Paragraph, Row, Table, TableState},
    Frame,
};

use crate::{
    events::BookPhase,
    report::Status,
    tui::state::{AppState, BookRow},
};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(4)])
        .split(area);

    let counts = state.counts();
    let ratio = state.total_progress_ratio();
    let pct = (ratio * 100.0).round() as u16;
    let gauge_label = format!(
        "{pct}% | ok:{} exists:{} failed:{} active:{} total:{} | сессия: {}",
        counts.ok, counts.exists, counts.failed, counts.active, counts.total, state.session_status
    );
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Общий прогресс "),
        )
        .gauge_style(Style::default().fg(Color::Green).bg(Color::DarkGray))
        .ratio(ratio)
        .label(gauge_label);
    frame.render_widget(gauge, chunks[0]);

    if state.books.is_empty() {
        let empty = Paragraph::new(
            "Очередь пуста. Нажмите n (или Enter), чтобы ввести ID книги или поисковый запрос и начать загрузку.",
        )
        .block(Block::default().borders(Borders::ALL).title(" Книги "));
        frame.render_widget(empty, chunks[1]);
        return;
    }

    let rows: Vec<Row<'_>> = state.books.iter().map(book_row).collect();
    let header = Row::new([
        "ID",
        "Название / Автор",
        "Статус",
        "Прогресс",
        "Попытки",
        "Ошибка",
    ])
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Percentage(34),
            Constraint::Length(14),
            Constraint::Length(14),
            Constraint::Length(8),
            Constraint::Percentage(24),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(" Книги "))
    .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White));

    let mut table_state = TableState::default();
    table_state.select(Some(state.queue_selected.min(state.books.len() - 1)));
    frame.render_stateful_widget(table, chunks[1], &mut table_state);
}

fn book_row(book: &BookRow) -> Row<'_> {
    let label = match (&book.author, book.title.is_empty()) {
        (Some(author), false) => format!("{} — {author}", book.title),
        (None, false) => book.title.clone(),
        (Some(author), true) => author.clone(),
        (None, true) => "(уточняется)".to_string(),
    };
    let (status_text, color) = match book.status {
        Some(Status::Ok) => ("ok", Color::Green),
        Some(Status::Exists) => ("exists", Color::Cyan),
        Some(Status::Failed) => ("failed", Color::Red),
        None => match book.phase {
            BookPhase::Queued => ("в очереди", Color::Gray),
            BookPhase::WaitingLock => ("ожидание lock", Color::Yellow),
            BookPhase::Locked => ("заблокирована", Color::Yellow),
            BookPhase::Downloading => ("загрузка", Color::Blue),
            BookPhase::Validating => ("проверка", Color::Magenta),
            BookPhase::Saving => ("сохранение", Color::Magenta),
            BookPhase::Done => ("готово", Color::Green),
        },
    };
    let progress = match book.total_bytes.filter(|size| *size > 0) {
        Some(total) => format!("{}%", (book.received.saturating_mul(100) / total).min(100)),
        None if book.received > 0 => format!("{} Б", book.received),
        None => "—".to_string(),
    };
    let attempts = if book.attempts > 0 {
        book.attempts.to_string()
    } else {
        "—".to_string()
    };
    let err = book.error.clone().unwrap_or_default();
    Row::new([
        book.id.to_string(),
        label,
        status_text.to_string(),
        progress,
        attempts,
        err,
    ])
    .style(Style::default().fg(color))
}
