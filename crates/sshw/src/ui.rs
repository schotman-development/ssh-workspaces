//! Rendering. Everything here reads state; nothing here changes it, except for
//! recording the geometry panes were drawn at, which the pty resize needs.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction as LayoutDir, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use sshw_proto::{ConnState, PaneKind, Rect as ProtoRect};
use sshw_term::TerminalView;

use crate::app::{App, Level, Mode};

const ACCENT: Color = Color::Rgb(217, 119, 87);
const DIM: Color = Color::Rgb(120, 118, 112);
const OK: Color = Color::Rgb(92, 123, 53);
const WARN: Color = Color::Rgb(168, 98, 22);
const ERR: Color = Color::Rgb(204, 47, 31);

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();

    let (sidebar, main) = if app.session.sidebar_visible && area.width > 50 {
        let parts = Layout::default()
            .direction(LayoutDir::Horizontal)
            .constraints([
                Constraint::Length(app.session.sidebar_width.clamp(18, 40)),
                Constraint::Min(20),
            ])
            .split(area);
        (Some(parts[0]), parts[1])
    } else {
        (None, area)
    };

    if let Some(rect) = sidebar {
        draw_sidebar(f, app, rect);
    }

    let rows = Layout::default()
        .direction(LayoutDir::Vertical)
        .constraints([
            Constraint::Length(1), // tab bar
            Constraint::Min(1),    // panes
            Constraint::Length(1), // status
        ])
        .split(main);

    draw_tabs(f, app, rows[0]);
    draw_panes(f, app, rows[1]);
    draw_status(f, app, rows[2]);
    draw_toasts(f, app, main);

    match app.mode.clone() {
        Mode::HostPicker { selected, filter } => draw_picker(f, app, area, selected, &filter),
        Mode::Help => draw_help(f, area),
        _ => {}
    }
}

fn draw_sidebar(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(DIM));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        " hosts",
        Style::default().fg(DIM).add_modifier(Modifier::BOLD),
    )));

    let active = app.session.active;
    for ws in &app.session.workspaces {
        let (icon, colour) = match &ws.conn {
            ConnState::Connected => ("●", OK),
            ConnState::Connecting => ("◐", WARN),
            ConnState::Failed { .. } => ("✗", ERR),
            ConnState::Disconnected => ("○", DIM),
        };
        let selected = Some(ws.id) == active;
        let name_style = if selected {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::raw(if selected { " ▸ " } else { "   " }),
            Span::styled(icon, Style::default().fg(colour)),
            Span::raw(" "),
            Span::styled(ws.display_name().to_string(), name_style),
        ]));

        // The live remote path, straight from `ya sub` — the thing that makes
        // the sidebar tell you where you are without switching to the pane.
        if app.cfg.ui.show_remote_path
            && let Some(conn) = app.runtime.host(&ws.host_alias)
            && let Some(tab) = ws.active_tab()
            && let Some(client) = tab.panes.iter().find_map(|p| p.kind.client_id())
            && let Some(cwd) = conn.cwd_of(client)
        {
            lines.push(Line::from(Span::styled(
                format!(
                    "     {}",
                    shorten(cwd, inner.width.saturating_sub(6) as usize)
                ),
                Style::default().fg(DIM),
            )));
        }
    }

    if app.session.workspaces.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "   no hosts open",
            Style::default().fg(DIM),
        )));
        lines.push(Line::from(Span::styled(
            "   prefix+w",
            Style::default().fg(DIM),
        )));
    }

    // Second section: what is running, so the Fresh pane is one glance away.
    if let Some(ws) = app.session.active_workspace()
        && let Some(tab) = ws.active_tab()
    {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " panes",
            Style::default().fg(DIM).add_modifier(Modifier::BOLD),
        )));
        for pane in &tab.panes {
            let focused = tab.focused == Some(pane.id);
            let label = match &pane.kind {
                PaneKind::Browser { .. } => "yazi",
                PaneKind::Editor { .. } => "fresh",
                PaneKind::RemoteShell => "shell",
                PaneKind::LocalShell => "local",
            };
            let title = app
                .runtime
                .pane(pane.id)
                .and_then(|s| s.term().label().map(str::to_string))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::raw(if focused { " ▸ " } else { "   " }),
                Span::styled(
                    format!("{} {label}", pane.number),
                    if focused {
                        Style::default().fg(ACCENT)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(
                    if title.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", shorten(&title, 12))
                    },
                    Style::default().fg(DIM),
                ),
            ]));
        }
    }

    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let Some(ws) = app.session.active_workspace() else {
        f.render_widget(
            Paragraph::new(Span::styled(
                " sshw — prefix+w to open a host, prefix+? for help",
                Style::default().fg(DIM),
            )),
            area,
        );
        return;
    };
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in ws.tabs.iter().enumerate() {
        let active = i == ws.active_tab;
        let style = if active {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(DIM)
        };
        spans.push(Span::styled(
            format!(" {} {} ", tab.number, tab.display_name()),
            style,
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_panes(f: &mut Frame, app: &mut App, area: Rect) {
    app.pane_rects.clear();

    let Some(ws) = app.session.active_workspace() else {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  No host open.",
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  prefix+w   choose a host from ~/.ssh/config",
                    Style::default().fg(DIM),
                )),
                Line::from(Span::styled(
                    "  prefix+?   all keys",
                    Style::default().fg(DIM),
                )),
            ]),
            area,
        );
        return;
    };
    let Some(tab) = ws.active_tab() else { return };

    let proto = ProtoRect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
    };
    let geometry = tab.geometry(proto);
    let focused = tab.focused;
    let borders = app.cfg.ui.pane_borders;

    // Collect first: rendering borrows the runtime while pane_rects needs &mut.
    let items: Vec<_> = geometry
        .iter()
        .filter_map(|(id, rect)| {
            tab.pane(*id).map(|p| {
                (
                    *id,
                    *rect,
                    p.kind.clone(),
                    p.number,
                    p.state.clone(),
                    focused == Some(*id),
                )
            })
        })
        .collect();

    for (id, rect, kind, number, state, is_focused) in items {
        let outer = Rect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        };
        if outer.width == 0 || outer.height == 0 {
            continue;
        }

        let inner = if borders {
            let label = match &kind {
                PaneKind::Browser { .. } => "yazi",
                PaneKind::Editor { .. } => "fresh",
                PaneKind::RemoteShell => "shell",
                PaneKind::LocalShell => "local",
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(if is_focused {
                    BorderType::Thick
                } else {
                    BorderType::Plain
                })
                .border_style(Style::default().fg(if is_focused { ACCENT } else { DIM }))
                .title(Span::styled(
                    format!(" {number} {label} "),
                    Style::default().fg(if is_focused { ACCENT } else { DIM }),
                ));
            let inner = block.inner(outer);
            f.render_widget(block, outer);
            inner
        } else {
            outer
        };

        app.pane_rects.insert(
            id,
            ProtoRect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: inner.height,
            },
        );

        if let sshw_proto::PaneState::Failed { message } = &state {
            f.render_widget(
                Paragraph::new(Span::styled(
                    format!(" {message}"),
                    Style::default().fg(ERR),
                )),
                inner,
            );
            continue;
        }

        if let Some(pty) = app.runtime.pane(id) {
            let term = pty.term();
            let view = TerminalView::new(&term).focused(is_focused);
            f.render_widget(view, inner);
            if is_focused && let Some(pos) = view.cursor_position(inner) {
                f.set_cursor_position(pos);
            }
        } else {
            f.render_widget(
                Paragraph::new(Span::styled(" starting…", Style::default().fg(DIM))),
                inner,
            );
        }
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();

    if app.mode == Mode::Prefix {
        spans.push(Span::styled(
            " PREFIX ",
            Style::default().bg(ACCENT).fg(Color::Black),
        ));
    }

    if let Some(ws) = app.session.active_workspace() {
        spans.push(Span::styled(
            format!(" {} ", ws.display_name()),
            Style::default().fg(ACCENT),
        ));
        if let ConnState::Failed { message } = &ws.conn {
            spans.push(Span::styled(
                format!("{} ", first_line(message)),
                Style::default().fg(ERR),
            ));
        }
        // The live Yazi path doubles as a preview of what prefix+e would open.
        if let Some(conn) = app.runtime.host(&ws.host_alias)
            && let Some(tab) = ws.active_tab()
            && let Some(client) = tab.panes.iter().find_map(|p| p.kind.client_id())
            && let Some(target) = conn.target_of(client)
        {
            spans.push(Span::styled(
                format!("{} ", shorten(target, area.width as usize / 2)),
                Style::default().fg(DIM),
            ));
        }
    }

    spans.push(Span::styled("prefix+? help", Style::default().fg(DIM)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_toasts(f: &mut Frame, app: &App, area: Rect) {
    if app.toasts.is_empty() {
        return;
    }
    let width = area.width.saturating_sub(4).min(70);
    let height = app.toasts.len() as u16 + 2;
    if area.height < height + 2 || width < 20 {
        return;
    }
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width + 2),
        y: area.y + 1,
        width,
        height,
    };
    let lines: Vec<Line> = app
        .toasts
        .iter()
        .map(|t| {
            let colour = match t.level {
                Level::Info => OK,
                Level::Warn => WARN,
                Level::Error => ERR,
            };
            Line::from(Span::styled(
                shorten(&t.text, width.saturating_sub(2) as usize),
                Style::default().fg(colour),
            ))
        })
        .collect();
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(DIM)),
        ),
        rect,
    );
}

fn draw_picker(f: &mut Frame, app: &App, area: Rect, selected: usize, filter: &str) {
    let hosts = app.filtered_hosts(filter);
    let width = 50.min(area.width.saturating_sub(4));
    let height = (hosts.len() as u16 + 4)
        .min(area.height.saturating_sub(4))
        .max(5);
    let rect = centred(area, width, height);

    let mut lines = vec![Line::from(vec![
        Span::styled("host: ", Style::default().fg(DIM)),
        Span::styled(filter.to_string(), Style::default().fg(ACCENT)),
        Span::styled("▏", Style::default().fg(ACCENT)),
    ])];

    if hosts.is_empty() {
        lines.push(Line::from(Span::styled(
            if app.hosts.is_empty() {
                "  no Host blocks in ~/.ssh/config"
            } else {
                "  no match"
            },
            Style::default().fg(DIM),
        )));
    }
    for (i, host) in hosts.iter().enumerate() {
        let style = if i == selected {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::raw(if i == selected { " ▸ " } else { "   " }),
            Span::styled(host.clone(), style),
        ]));
    }

    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" open host "),
        ),
        rect,
    );
}

fn draw_help(f: &mut Frame, area: Rect) {
    const ROWS: &[(&str, &str)] = &[
        ("prefix+w", "open a host from ~/.ssh/config"),
        ("prefix+y", "Yazi pane, on the host"),
        ("prefix+e", "open what Yazi is looking at in the editor"),
        ("prefix+enter", "shell on the host"),
        ("prefix+c / n / p", "new tab / next / previous"),
        ("prefix+v / prefix+-", "split vertical / horizontal"),
        ("prefix+h j k l", "focus pane"),
        ("prefix+z / x", "zoom / close pane"),
        ("prefix+b", "toggle sidebar"),
        ("prefix+R", "reconnect this host"),
        ("prefix+q", "quit"),
    ];
    let width = 58.min(area.width.saturating_sub(4));
    let height = (ROWS.len() as u16 + 4).min(area.height);
    let rect = centred(area, width, height);
    let mut lines = vec![Line::from("")];
    for (key, what) in ROWS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {key:<22}"), Style::default().fg(ACCENT)),
            Span::raw(*what),
        ]));
    }
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" keys — any key closes "),
        ),
        rect,
    );
}

fn centred(area: Rect, width: u16, height: u16) -> Rect {
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

/// Trim to fit, keeping the tail — for a path, the end is the informative part.
fn shorten(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max || max < 2 {
        return text.to_string();
    }
    let tail: String = chars[chars.len() - (max - 1)..].iter().collect();
    format!("…{tail}")
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_keeps_the_end_of_a_path() {
        assert_eq!(
            shorten("/home/claude/repositories/tui-notes", 12),
            "…s/tui-notes"
        );
        assert_eq!(shorten("short", 12), "short");
    }
}
