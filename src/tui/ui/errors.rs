//! Экран 3: Ошибки и выборочный/массовый retry (v0.3).

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};

use crate::tui::state::AppState;

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.errors.is_empty() {
        let empty = Paragraph::new("Ошибок нет.")
            .block(Block::default().borders(Borders::ALL).title(" Ошибки "));
        frame.render_widget(empty, area);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(5)])
        .split(area);

    let rows: Vec<Row<'_>> = state
        .errors
        .iter()
        .map(|err| {
            let target = match (err.id, &err.query) {
                (Some(id), _) => format!("#{id}"),
                (None, Some(query)) => format!("«{query}»"),
                (None, None) => "—".to_string(),
            };
            let code = err
                .code
                .map(|c| format!("{c:?}"))
                .unwrap_or_else(|| "—".to_string());
            let retry = if err.retryable { "да" } else { "нет" };
            let color = if err.retryable {
                Color::Yellow
            } else {
                Color::Red
            };
            Row::new([target, code, retry.to_string(), err.message.clone()])
                .style(Style::default().fg(color))
        })
        .collect();

    let header = Row::new(["Цель", "Код", "Retry", "Сообщение"]).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(14),
            Constraint::Length(22),
            Constraint::Length(7),
            Constraint::Min(20),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Ошибки (r — повтор, R — все Retryable) "),
    )
    .row_highlight_style(Style::default().bg(Color::Blue).fg(Color::White));

    let selected = state.error_selected.min(state.errors.len() - 1);
    let mut table_state = TableState::default();
    table_state.select(Some(selected));
    frame.render_stateful_widget(table, chunks[0], &mut table_state);

    let current = &state.errors[selected];
    let details = format!(
        "Попыток: {} | Категория: {:?}\nПодсказка: {}",
        current.attempts,
        current.category,
        current.hint.as_deref().unwrap_or("—")
    );
    let detail_box = Paragraph::new(details)
        .block(Block::default().borders(Borders::ALL).title(" Детали "))
        .wrap(Wrap { trim: true });
    frame.render_widget(detail_box, chunks[1]);
}
