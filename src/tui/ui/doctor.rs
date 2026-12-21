//! Экран 4: Самодиагностика `doctor` и задел под статус зеркал (v0.3).

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Paragraph, Row, Table, Wrap},
    Frame,
};

use crate::tui::state::AppState;

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(6)])
        .split(area);

    if state.doctor_running {
        let running =
            Paragraph::new("Выполняется диагностика (config / network / auth / library)…")
                .block(Block::default().borders(Borders::ALL).title(" Doctor "));
        frame.render_widget(running, chunks[0]);
    } else if let Some(err) = &state.doctor_error {
        let error = Paragraph::new(format!("Ошибка запуска doctor: {err}"))
            .block(Block::default().borders(Borders::ALL).title(" Doctor "))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: true });
        frame.render_widget(error, chunks[0]);
    } else if let Some(report) = &state.doctor_report {
        let rows: Vec<Row<'_>> = report
            .checks
            .iter()
            .map(|check| {
                let color = match check.status.as_str() {
                    "ok" => Color::Green,
                    "skip" => Color::Yellow,
                    _ => Color::Red,
                };
                Row::new([
                    check.id.clone(),
                    check.status.clone(),
                    check.summary.clone(),
                    check.hint.clone().unwrap_or_default(),
                ])
                .style(Style::default().fg(color))
            })
            .collect();
        let header = Row::new(["Проверка", "Статус", "Итог", "Подсказка"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
        let title = if report.ok {
            " Doctor — ОК (d — повторить) "
        } else {
            " Doctor — есть проблемы (d — повторить) "
        };
        let table = Table::new(
            rows,
            [
                Constraint::Length(12),
                Constraint::Length(8),
                Constraint::Percentage(42),
                Constraint::Percentage(38),
            ],
        )
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(table, chunks[0]);
    } else {
        let empty =
            Paragraph::new("Нажмите `d`, чтобы запустить самодиагностику `flibusta-rs doctor`.")
                .block(Block::default().borders(Borders::ALL).title(" Doctor "));
        frame.render_widget(empty, chunks[0]);
    }

    let mirror_rows: Vec<Row<'_>> = match &state.doctor_report {
        Some(report) if !report.mirrors.is_empty() => report
            .mirrors
            .iter()
            .map(|m| Row::new([m.url.clone(), m.status.clone()]))
            .collect(),
        _ => vec![Row::new([
            state.settings.base_url.clone(),
            "не проверено".to_string(),
        ])],
    };
    let mirrors_table = Table::new(
        mirror_rows,
        [Constraint::Percentage(75), Constraint::Percentage(25)],
    )
    .header(
        Row::new(["Зеркало", "Статус"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Зеркала (резерв под MirrorPool) "),
    );
    frame.render_widget(mirrors_table, chunks[1]);
}
