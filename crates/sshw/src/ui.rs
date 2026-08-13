//! Rendering. Everything here reads state; nothing here changes it, except for
//! recording the geometry panes were drawn at, which the pty resize needs.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction as LayoutDir, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use sshw_proto::{ConnState, Rect as ProtoRect};
use sshw_term::TerminalView;

use crate::client::{Client, Level, Mode};

/// Palette for one frame, resolved from config once at startup.
///
/// Passed down rather than read from a global so the theme is a value like any
/// other and a test can render with a known palette.
#[derive(Debug, Clone, Copy)]
struct P {
    accent: Color,
    dim: Color,
    ok: Color,
    warn: Color,
    err: Color,
    text: Color,
    bg: Option<Color>,
}

impl From<crate::theme::Theme> for P {
    fn from(t: crate::theme::Theme) -> Self {
        P {
            accent: t.accent,
            dim: t.overlay,
            ok: t.green,
            warn: t.yellow,
            err: t.red,
            text: t.text,
            bg: t.panel_bg,
        }
    }
}

pub fn draw(f: &mut Frame, app: &mut Client) {
    let area = f.area();
    let p: P = app.theme.into();
    // Paint the ground first. `panel_bg = "reset"` leaves it transparent, which
    // is the only way to sit correctly on a translucent terminal.
    if let Some(bg) = p.bg {
        f.render_widget(Block::default().style(Style::default().bg(bg)), area);
    }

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
        draw_sidebar(f, app, rect, p);
    }

    // One tab and `hide_tab_bar_when_single_tab` means the row is pure noise;
    // reclaim it for the panes.
    let tabs_high = if app.cfg.ui.hide_tab_bar_when_single_tab
        && app
            .session
            .active_workspace()
            .map(|w| w.tabs.len() <= 1)
            .unwrap_or(false)
    {
        0
    } else {
        1
    };
    let rows = Layout::default()
        .direction(LayoutDir::Vertical)
        .constraints([
            Constraint::Length(tabs_high), // tab bar
            Constraint::Min(1),            // panes
            Constraint::Length(1),         // status
        ])
        .split(main);

    if tabs_high > 0 {
        draw_tabs(f, app, rows[0], p);
    }
    draw_panes(f, app, rows[1], p);
    draw_status(f, app, rows[2], p);
    draw_toasts(f, app, main, p);

    match app.mode.clone() {
        Mode::HostPicker { selected, filter } => draw_picker(f, app, area, selected, &filter, p),
        Mode::Help => draw_help(f, area, p),
        _ => {}
    }
}

fn draw_sidebar(f: &mut Frame, app: &Client, area: Rect, p: P) {
    let block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(p.dim));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        " hosts",
        Style::default().fg(p.dim).add_modifier(Modifier::BOLD),
    )));

    let active = app.session.active;
    for ws in &app.session.workspaces {
        let (icon, colour) = match &ws.conn {
            ConnState::Connected => ("●", p.ok),
            ConnState::Connecting => ("◐", p.warn),
            ConnState::Failed { .. } => ("✗", p.err),
            ConnState::Disconnected => ("○", p.dim),
        };
        let selected = Some(ws.id) == active;
        // `[hosts.<alias>] color` exists so prod never looks like staging.
        let host_colour = app
            .cfg
            .host(&ws.host_alias)
            .color
            .as_deref()
            .and_then(crate::theme::parse_colour)
            .unwrap_or(p.accent);
        let name_style = if selected {
            Style::default()
                .fg(host_colour)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.text)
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
            && let Some(cwd) = app.remote_path(ws, false)
        {
            lines.push(Line::from(Span::styled(
                format!(
                    "     {}",
                    shorten(cwd, inner.width.saturating_sub(6) as usize)
                ),
                Style::default().fg(p.dim),
            )));
        }
    }

    if app.session.workspaces.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "   no hosts open",
            Style::default().fg(p.dim),
        )));
        lines.push(Line::from(Span::styled(
            "   prefix+w",
            Style::default().fg(p.dim),
        )));
    }

    // Second section: what is running, so the Fresh pane is one glance away.
    if let Some(ws) = app.session.active_workspace()
        && let Some(tab) = ws.active_tab()
    {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " panes",
            Style::default().fg(p.dim).add_modifier(Modifier::BOLD),
        )));
        for pane in &tab.panes {
            let focused = tab.focused == Some(pane.id);
            let label = pane.kind.label();
            let title = app
                .term(pane.id)
                .and_then(|t| t.label().map(str::to_string))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::raw(if focused { " ▸ " } else { "   " }),
                Span::styled(
                    format!("{} {label}", pane.number),
                    if focused {
                        Style::default().fg(p.accent)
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
                    Style::default().fg(p.dim),
                ),
            ]));
        }
    }

    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_tabs(f: &mut Frame, app: &Client, area: Rect, p: P) {
    let Some(ws) = app.session.active_workspace() else {
        f.render_widget(
            Paragraph::new(Span::styled(
                " sshw — prefix+w to open a host, prefix+? for help",
                Style::default().fg(p.dim),
            )),
            area,
        );
        return;
    };
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in ws.tabs.iter().enumerate() {
        let active = i == ws.active_tab;
        let style = if active {
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.dim)
        };
        spans.push(Span::styled(
            format!(" {} {} ", tab.number, tab.display_name()),
            style,
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_panes(f: &mut Frame, app: &mut Client, area: Rect, p: P) {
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
                    Style::default().fg(p.dim),
                )),
                Line::from(Span::styled(
                    "  prefix+?   all keys",
                    Style::default().fg(p.dim),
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
            let label = kind.label();
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(if is_focused {
                    BorderType::Thick
                } else {
                    BorderType::Plain
                })
                .border_style(Style::default().fg(if is_focused { p.accent } else { p.dim }))
                .title(Span::styled(
                    format!(" {number} {label} "),
                    Style::default().fg(if is_focused { p.accent } else { p.dim }),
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
                    Style::default().fg(p.err),
                )),
                inner,
            );
            continue;
        }

        if let Some(term) = app.term(id) {
            let view = TerminalView::new(term).focused(is_focused);
            f.render_widget(view, inner);
            if is_focused && let Some(pos) = view.cursor_position(inner) {
                f.set_cursor_position(pos);
            }
        } else {
            f.render_widget(
                Paragraph::new(Span::styled(" starting…", Style::default().fg(p.dim))),
                inner,
            );
        }
    }
}

fn draw_status(f: &mut Frame, app: &Client, area: Rect, p: P) {
    let mut spans = Vec::new();

    if app.mode == Mode::Prefix {
        spans.push(Span::styled(
            " PREFIX ",
            Style::default().bg(p.accent).fg(Color::Black),
        ));
    }

    if let Some(ws) = app.session.active_workspace() {
        spans.push(Span::styled(
            format!(" {} ", ws.display_name()),
            Style::default().fg(p.accent),
        ));
        if let ConnState::Failed { message } = &ws.conn {
            spans.push(Span::styled(
                format!("{} ", first_line(message)),
                Style::default().fg(p.err),
            ));
        }
        // The live Yazi path doubles as a preview of what prefix+e would open.
        if let Some(target) = app.remote_path(ws, true) {
            spans.push(Span::styled(
                format!("{} ", shorten(target, area.width as usize / 2)),
                Style::default().fg(p.dim),
            ));
        }
    }

    spans.push(Span::styled("prefix+? help", Style::default().fg(p.dim)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_toasts(f: &mut Frame, app: &Client, area: Rect, p: P) {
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
                Level::Info => p.ok,
                Level::Warn => p.warn,
                Level::Error => p.err,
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
                .border_style(Style::default().fg(p.dim)),
        ),
        rect,
    );
}

fn draw_picker(f: &mut Frame, app: &Client, area: Rect, selected: usize, filter: &str, p: P) {
    let hosts = app.filtered_hosts(filter);
    let width = 50.min(area.width.saturating_sub(4));
    let height = (hosts.len() as u16 + 4)
        .min(area.height.saturating_sub(4))
        .max(5);
    let rect = centred(area, width, height);

    let mut lines = vec![Line::from(vec![
        Span::styled("host: ", Style::default().fg(p.dim)),
        Span::styled(filter.to_string(), Style::default().fg(p.accent)),
        Span::styled("▏", Style::default().fg(p.accent)),
    ])];

    if hosts.is_empty() {
        lines.push(Line::from(Span::styled(
            if app.hosts.is_empty() {
                "  no Host blocks in ~/.ssh/config"
            } else {
                "  no match"
            },
            Style::default().fg(p.dim),
        )));
    }
    for (i, host) in hosts.iter().enumerate() {
        let style = if i == selected {
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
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
                .border_style(Style::default().fg(p.accent))
                .title(" open host "),
        ),
        rect,
    );
}

fn draw_help(f: &mut Frame, area: Rect, p: P) {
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
            Span::styled(format!("  {key:<22}"), Style::default().fg(p.accent)),
            Span::raw(*what),
        ]));
    }
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(p.accent))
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
