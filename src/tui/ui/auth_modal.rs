//! Модальное окно безопасного ввода логина и пароля (MVP).
//! Пароль всегда отображается маской `•` и хранится в `Zeroizing<String>`.

use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame,
};

use crate::tui::{
    state::{AuthField, AuthModalState},
    ui::centered_rect,
};

pub fn render(frame: &mut Frame<'_>, area: Rect, modal: &AuthModalState) {
    let popup = centered_rect(64, 46, area);
    frame.render_widget(Clear, popup);

    let masked_pass = "•".repeat(modal.password.chars().count());
    let field_style = |active: bool| {
        if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        }
    };
    let checkbox = if modal.save_credentials { "[x]" } else { "[ ]" };

    let lines = vec![
        Line::from(Span::styled(
            format!(
                "Причина: {} (попытка {}/{})",
                modal.reason.description(),
                modal.attempt,
                modal.max_attempts
            ),
            Style::default().fg(Color::Red),
        )),
        Line::from(""),
        Line::from(Span::styled(
            format!("Логин:   {}", modal.username),
            field_style(modal.active_field == AuthField::Username),
        )),
        Line::from(Span::styled(
            format!("Пароль:  {masked_pass}"),
            field_style(modal.active_field == AuthField::Password),
        )),
        Line::from(Span::styled(
            format!("{checkbox} Сохранить учётные данные (keyring/файл)"),
            field_style(modal.active_field == AuthField::SaveToggle),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Tab — поле | Space — переключатель | Enter — отправить | Esc — отмена",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    let widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(" Требуется авторизация "),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(widget, popup);
}
