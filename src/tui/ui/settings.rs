//! Экран 5: Настройки / Setup (v0.3).
//! Прокси отображается строго в маскированном виде (`схема://хост:порт`).

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
    Frame,
};

use crate::tui::state::{AppState, SettingsField};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let form = &state.settings;
    let field_style = |field: SettingsField| {
        if form.active_field == field {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        }
    };
    let proxy_shown = if form.editing && form.active_field == SettingsField::Proxy {
        let len = form
            .proxy_override
            .as_ref()
            .map(|p| p.chars().count())
            .unwrap_or(0);
        format!("{} (ввод скрыт)", "•".repeat(len))
    } else {
        form.proxy_masked.clone()
    };

    let mut lines = vec![
        Line::from(Span::styled(
            format!("Зеркало (base_url): {}", form.base_url),
            field_style(SettingsField::BaseUrl),
        )),
        Line::from(Span::styled(
            format!("Прокси (proxy):     {proxy_shown}"),
            field_style(SettingsField::Proxy),
        )),
        Line::from(Span::styled(
            format!("Библиотека:         {}", form.library),
            field_style(SettingsField::Library),
        )),
        Line::from(""),
        Line::from(Span::styled(
            if form.editing {
                "Режим редактирования: ввод символов | Backspace | Enter/Esc завершить"
            } else {
                "j/k — выбрать поле | Enter — редактировать | s — проверить вход и сохранить config.toml"
            },
            Style::default().fg(Color::DarkGray),
        )),
    ];
    if form.saving {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Проверка и сохранение настроек…",
            Style::default().fg(Color::Cyan),
        )));
    } else if let Some(status) = &form.status {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::Green),
        )));
    }

    let widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Настройки (config.toml) "),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(widget, area);
}
