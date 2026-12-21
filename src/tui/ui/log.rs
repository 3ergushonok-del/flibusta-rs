//! Экран 2: Кольцевой лог событий с фильтрацией (MVP).

use ratatui::{
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame,
};

use crate::tui::state::{AppState, LogLevel, MAX_LOG_ENTRIES};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let filtered = state.filtered_logs();
    let title = format!(
        " Лог событий [фильтр: {}] ({}/{MAX_LOG_ENTRIES}) ",
        state.log_filter.label(),
        filtered.len()
    );
    if filtered.is_empty() {
        let empty = Paragraph::new("Нет событий для выбранного фильтра.")
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(empty, area);
        return;
    }

    let visible_height = area.height.saturating_sub(2) as usize;
    let skip = state
        .log_scroll
        .min(filtered.len().saturating_sub(visible_height.max(1)));
    let items: Vec<ListItem<'_>> = filtered
        .iter()
        .skip(skip)
        .take(visible_height.max(1))
        .map(|entry| {
            let (tag, color) = match entry.level {
                LogLevel::Info => ("INFO ", Color::Gray),
                LogLevel::Warn => ("WARN ", Color::Yellow),
                LogLevel::Error => ("ERROR", Color::Red),
            };
            let mut spans = vec![
                Span::styled(format!("[{tag}] "), Style::default().fg(color)),
                Span::raw(entry.message.clone()),
            ];
            if let Some(hint) = &entry.hint {
                spans.push(Span::styled(
                    format!("  → {hint}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(title));
    frame.render_widget(list, area);
}
