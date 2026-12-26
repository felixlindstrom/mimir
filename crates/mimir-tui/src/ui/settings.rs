//! The settings page: the config file path, then one row per editable setting grouped by
//! section (value, a muted "default"/"unset" marker, the doc line of the selected row and
//! the inline edit field), then a note on what is only edited in `config.toml`.

use super::common;
use crate::app::App;
use crate::keymap::Action;
use crate::theme;
use mimir_core::config_edit::{self, SettingKind, SettingValue};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// Width of the key column.
fn key_width() -> usize {
    config_edit::settings()
        .iter()
        .map(|d| d.key.chars().count())
        .max()
        .unwrap_or(0)
}

/// A value as shown in a row (an empty list as `[]`).
fn value_text(v: &SettingValue) -> String {
    match v {
        SettingValue::StrList(l) if l.is_empty() => "[]".into(),
        v => config_edit::display(v),
    }
}

pub fn draw(f: &mut Frame, app: &App, area: Rect) {
    let area = area.inner(ratatui::layout::Margin::new(1, 0));
    let [head, hints, body] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .areas(area);
    f.render_widget(
        Line::from(vec![
            Span::raw(" "),
            Span::styled("⚙ Settings", theme::bold(theme::TEXT)),
            Span::styled("  saved to config.toml, applied right away", theme::muted()),
        ]),
        Rect {
            y: head.y + 1,
            height: 1,
            ..head
        },
    );
    let path = app.config_path.display().to_string();
    f.render_widget(
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                common::truncate(&path, head.width as usize - 1),
                theme::dim(),
            ),
        ]),
        Rect {
            y: head.y + 2,
            height: 1,
            ..head
        },
    );
    if app.settings.editing.is_some() {
        f.render_widget(
            Line::from(vec![
                Span::raw(" "),
                Span::styled(" enter ", theme::bold(theme::BG).bg(theme::BLUE)),
                Span::styled(" save", theme::bold(theme::TEXT)),
                Span::styled(" · ", theme::dim()),
                Span::styled(" esc ", theme::kbd()),
                Span::styled(" cancel", theme::muted()),
            ]),
            hints,
        );
    } else {
        let items = [
            (Action::SettingsEdit, "edit"),
            (Action::SettingsReset, "reset to default"),
            (Action::Back, "back"),
        ];
        f.render_widget(common::toolbar(app, &items, hints.width as usize), hints);
    }

    let w = body.width as usize;
    let kw = key_width().min(w / 2);
    let mut lines: Vec<Line<'static>> = vec![];
    // (line index, cursor column) of the edit field.
    let mut cursor: Option<(usize, usize)> = None;
    let mut selected_line = 0;
    let mut section = "";
    for (i, def) in config_edit::settings().iter().enumerate() {
        if def.section != section {
            if !section.is_empty() {
                lines.push(Line::from(""));
            }
            section = def.section;
            lines.push(Line::from(Span::styled(
                format!(" {section}"),
                theme::bold(theme::BLUE),
            )));
        }
        let sel = i == app.settings.cursor;
        let cur = config_edit::get(&app.config, def.key);
        let is_default = cur == config_edit::default_value(def.key);
        let key = common::truncate(def.key, kw);
        let pad = kw.saturating_sub(key.chars().count());
        let bg = if sel {
            Style::default().bg(theme::SELECTED_BG)
        } else {
            Style::default()
        };
        let mut spans = vec![
            if sel {
                Span::styled(
                    theme::ACCENT_BAR,
                    Style::default().fg(theme::BLUE).bg(theme::SELECTED_BG),
                )
            } else {
                Span::raw(" ")
            },
            Span::styled(
                format!(" {key}{}  ", " ".repeat(pad)),
                if sel {
                    theme::bold(theme::TEXT)
                } else {
                    theme::text()
                },
            ),
        ];
        let prefix = 1 + 1 + kw + 2;
        let room = w.saturating_sub(prefix + 10).max(8);
        match (&app.settings.editing, sel) {
            (Some(ed), true) => {
                let v = ed.value();
                spans.push(Span::styled(
                    v.clone(),
                    Style::default().fg(theme::TEXT).bg(theme::RAISED),
                ));
                spans.push(Span::styled(" ", Style::default().bg(theme::RAISED)));
                let before: String = v.chars().take(ed.cursor()).collect();
                cursor = Some((lines.len(), prefix + Line::from(before).width()));
            }
            _ => {
                match &cur {
                    Some(v) => {
                        let color = match v {
                            SettingValue::Bool(true) => theme::GREEN,
                            SettingValue::Bool(false) => theme::CORAL,
                            _ => theme::TEXT,
                        };
                        spans.push(Span::styled(
                            common::truncate(&value_text(v), room),
                            Style::default().fg(color),
                        ));
                    }
                    None => spans.push(Span::styled("unset", theme::dim())),
                }
                if is_default && cur.is_some() {
                    spans.push(Span::styled("  default", theme::dim()));
                }
                if sel && let SettingKind::Choice(opts) = def.kind {
                    spans.push(Span::styled(
                        format!("  ({})", opts.join(" · ")),
                        theme::dim(),
                    ));
                }
            }
        }
        if sel {
            selected_line = lines.len();
        }
        lines.push(Line::from(spans).style(bg));
        if sel {
            let doc_indent = " ".repeat(prefix);
            if let Some(err) = &app.settings.error {
                lines.push(Line::from(vec![
                    Span::raw(doc_indent.clone()),
                    Span::styled(
                        common::truncate(&format!("✗ {err}"), w.saturating_sub(prefix)),
                        Style::default().fg(theme::CORAL),
                    ),
                ]));
            }
            lines.push(Line::from(vec![
                Span::raw(doc_indent),
                Span::styled(
                    common::truncate(def.doc, w.saturating_sub(prefix)),
                    theme::muted(),
                ),
            ]));
        }
    }

    // What is only edited in the file.
    let cfg = &app.config;
    let n = |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Edited in config.toml",
        theme::bold(theme::BLUE),
    )));
    let counts = [
        n(cfg.projects.len(), "project", "projects"),
        n(cfg.agents.len(), "agent override", "agent overrides"),
        n(cfg.keys.len(), "key binding", "key bindings"),
        n(
            cfg.factory.projects.len(),
            "per-project factory override",
            "per-project factory overrides",
        ),
    ];
    lines.push(Line::from(Span::styled(
        common::truncate(&format!("   {}", counts.join(" · ")), w),
        theme::muted(),
    )));
    lines.push(Line::from(Span::styled(
        common::truncate(
            "   Projects, agents, keys and [factory.projects.<name>] are not editable here.",
            w,
        ),
        theme::dim(),
    )));

    // Scroll so the selected row (and its doc line) stays visible.
    let h = body.height as usize;
    let offset = (selected_line + 3)
        .saturating_sub(h)
        .min(lines.len().saturating_sub(h));
    for (row, line) in lines.into_iter().enumerate().skip(offset).take(h) {
        let r = Rect {
            y: body.y + (row - offset) as u16,
            height: 1,
            ..body
        };
        if line.style.bg.is_some() {
            f.buffer_mut().set_style(r, line.style);
        }
        f.render_widget(line, r);
    }
    if let Some((row, col)) = cursor
        && row >= offset
        && row < offset + h
        && col < w
    {
        f.set_cursor_position(Position::new(
            body.x + col as u16,
            body.y + (row - offset) as u16,
        ));
    }
}
