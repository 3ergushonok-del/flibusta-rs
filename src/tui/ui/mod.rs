//! Отрисовка экранов TUI.

mod auth_modal;
mod doctor;
mod errors;
mod log;
mod query_modal;
mod queue;
mod settings;

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Tabs, Wrap},
    Frame,
};

use crate::tui::state::{ActiveTab, AppState};

pub fn render(frame: &mut Frame<'_>, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(frame.area());

    render_tabs(frame, chunks[0], state);
    match state.active_tab {
        ActiveTab::Queue => queue::render(frame, chunks[1], state),
        ActiveTab::Log => log::render(frame, chunks[1], state),
        ActiveTab::Errors => errors::render(frame, chunks[1], state),
        ActiveTab::Doctor => doctor::render(frame, chunks[1], state),
        ActiveTab::Settings => settings::render(frame, chunks[1], state),
    }
    render_footer(frame, chunks[2], state);

    if state.show_help {
        render_help(frame, frame.area());
    }
    if let Some(modal) = &state.query_modal {
        query_modal::render(frame, frame.area(), modal);
    } else if let Some(modal) = &state.auth_modal {
        auth_modal::render(frame, frame.area(), modal);
    } else if let Some(confirm) = &state.confirm_modal {
        render_confirm(frame, frame.area(), &confirm.target);
    }
}

fn render_tabs(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let titles: Vec<Line<'_>> = ActiveTab::ALL
        .iter()
        .map(|tab| Line::from(tab.title()))
        .collect();
    let title = if state.cancelling {
        " flibusta-rs [остановка…] "
    } else if state.running {
        " flibusta-rs [выполняется] "
    } else {
        " flibusta-rs "
    };
    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title(title))
        .select(state.active_tab.index())
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, area);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let hint = match state.active_tab {
        ActiveTab::Queue => {
            "1-5/Tab вкладки | n новая загрузка | j/k навигация | q/Ctrl+C выход | ? справка"
        }
        ActiveTab::Log => "1-5/Tab вкладки | f фильтр (All/Warn/Error) | j/k скролл | q выход",
        ActiveTab::Errors => {
            "1-5/Tab вкладки | r повтор | R повтор Retryable | j/k выбор | q выход"
        }
        ActiveTab::Doctor => "1-5/Tab вкладки | d запустить диагностику | q выход",
        ActiveTab::Settings => {
            "1-5/Tab вкладки | j/k поле | Enter правка | s проверить и сохранить | q выход"
        }
    };
    let status = state
        .last_status
        .as_deref()
        .map(|s| format!("  •  {s}"))
        .unwrap_or_default();
    let line = Line::from(vec![
        Span::styled(hint, Style::default().fg(Color::DarkGray)),
        Span::styled(status, Style::default().fg(Color::Cyan)),
    ]);
    let footer = Paragraph::new(line).wrap(Wrap { trim: true });
    frame.render_widget(footer, area);
}

fn render_help(frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(64, 52, area);
    frame.render_widget(Clear, popup);
    let text = vec![
        Line::from("n / Enter (Очередь)   — новая загрузка: ID книги или поисковый запрос"),
        Line::from("1..5 / Tab / Shift+Tab — переключение вкладок"),
        Line::from("j / k / ↑ / ↓          — навигация по списку"),
        Line::from("f                      — фильтр лога (All/Warn/Error)"),
        Line::from("r / R                  — повтор одной / всех Retryable ошибок"),
        Line::from("d                      — запуск doctor"),
        Line::from("s                      — проверить и сохранить настройки"),
        Line::from("q / Ctrl+C             — корректное завершение (повторно — принудительно)"),
        Line::from("? / Esc                — закрыть справку"),
    ];
    let block = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(" Справка "))
        .wrap(Wrap { trim: true });
    frame.render_widget(block, popup);
}

fn render_confirm(frame: &mut Frame<'_>, area: Rect, target: &str) {
    let popup = centered_rect(60, 26, area);
    frame.render_widget(Clear, popup);
    let text = vec![
        Line::from(format!("Сохранить учётные данные в {target}?")),
        Line::from(""),
        Line::from(Span::styled(
            "Enter / y — да   |   Esc / n — нет",
            Style::default().fg(Color::Yellow),
        )),
    ];
    let block = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Подтверждение "),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(block, popup);
}

pub(crate) fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}
