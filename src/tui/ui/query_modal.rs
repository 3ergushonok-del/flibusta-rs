//! Модальное окно ввода запроса для запуска новой загрузки.

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};

use crate::tui::{state::QueryModalState, ui::centered_rect};

pub fn render(frame: &mut Frame<'_>, area: Rect, modal: &QueryModalState) {
    let popup = centered_rect(72, 36, area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from("Введите ID книги, несколько ID через пробел или поисковый запрос:"),
        Line::from(""),
        Line::from(Span::styled(
            format!("> {}█", modal.input),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    if let Some(error) = &modal.error {
        lines.push(Line::from(Span::styled(
            error.as_str(),
            Style::default().fg(Color::Red),
        )));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "Enter — начать загрузку | Esc — отмена | Backspace — удалить символ",
        Style::default().fg(Color::DarkGray),
    )));

    let widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(" Новая загрузка "),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(widget, popup);
}
