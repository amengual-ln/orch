use std::collections::HashMap;

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use orch::{
    events::{ActivityStatus, AgentEvent},
    session::{Provider, Status, Turn},
};

use super::{App, Conversation, Create, Deletion};

const ACCENT: Color = Color::Cyan;
const PANEL_BACKGROUND: Color = Color::Indexed(235);
const MESSAGE_BACKGROUND: Color = Color::Indexed(237);
const MESSAGE_FOREGROUND: Color = Color::Indexed(255);
pub(super) const SPINNER: [char; 8] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧'];

fn surface(background: Color) -> Style {
    if crossterm::style::Colored::ansi_color_disabled_memoized() {
        Style::default()
    } else {
        Style::default().fg(MESSAGE_FOREGROUND).bg(background)
    }
}

fn panel(title: impl Into<String>, title_style: Style, padding: Padding) -> Block<'static> {
    Block::new()
        .title(Line::styled(
            format!("  {}", title.into()),
            title_style.bold(),
        ))
        .padding(padding)
}

pub(super) fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    if app.quit.is_some() {
        let waiting = app.views.iter().any(|view| view.pending.is_some());
        app.quit_visible = !waiting && area.width >= 30 && area.height >= 3;
        let text = if waiting {
            "Esperando el envío…\nEsc Volver"
        } else if app.quit_visible {
            "¿Descartar borradores y salir?\n\ny Salir    Esc Volver"
        } else {
            "Ampliá la terminal o pulsá Esc"
        };
        frame.render_widget(
            Paragraph::new(text)
                .centered()
                .wrap(Wrap { trim: true })
                .block(Block::new().padding(Padding::new(
                    0,
                    0,
                    area.height.saturating_sub(3) / 2,
                    0,
                ))),
            area,
        );
        return;
    }
    if area.width < 12 || area.height < 6 {
        if let Some(view) = app.views.get_mut(app.selected) {
            view.shown_permission = None;
            view.history_area = Rect::default();
            view.selection.viewport(Rect::default(), 0);
        }
        frame.render_widget(Paragraph::new("Terminal pequeña"), area);
        return;
    }
    let [body, bar] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let small = body.width < 64;
    let [sessions, active] = if small {
        Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).areas(body)
    } else {
        let [sessions, _, active] = Layout::horizontal([
            Constraint::Length((body.width / 4 + 2).clamp(19, 32)),
            Constraint::Length(2),
            Constraint::Min(1),
        ])
        .areas(body);
        [sessions, active]
    };
    let items: Vec<_> = app
        .views
        .iter()
        .map(|view| {
            let status = view.session.inspect(|s| s.status);
            let icon = if view.session.permission().is_some() {
                "?"
            } else {
                indicator(status)
            };
            format!(
                "{} {}",
                icon,
                sidebar_alias(
                    view.session.alias(),
                    sessions.width.saturating_sub(8).into()
                )
            )
        })
        .collect();
    let block = panel(
        "Sesiones",
        Style::default(),
        Padding::new(2, 2, u16::from(!small), 0),
    )
    .style(surface(PANEL_BACKGROUND));
    if items.is_empty() || small {
        let item = items.get(app.selected);
        let text = item.map_or_else(
            || Line::from("Ctrl+n  Nueva"),
            |item| Line::styled(format!("› {item}"), Style::default().bold()),
        );
        frame.render_widget(Paragraph::new(text).block(block), sessions);
    } else {
        let list = List::new(items.into_iter().map(ListItem::new))
            .block(block)
            .highlight_style(Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED))
            .highlight_symbol("› ");
        frame.render_stateful_widget(
            list,
            sessions,
            &mut ListState::default().with_selected(Some(app.selected)),
        );
    }

    let mut status = match (app.views.is_empty(), area.width) {
        (false, 73..) => "Ctrl+n nueva   Ctrl+d eliminar   Alt+↑/↓ sesiones   PgUp/PgDn historial",
        (false, 54..) => "Ctrl+n nueva   Alt+↑/↓ sesiones   PgUp/PgDn historial",
        (false, 32..) => "Ctrl+n nueva   Alt+↑/↓ sesiones",
        _ => "Ctrl+n nueva",
    }
    .to_owned();
    let shared_cwd = app.views.get(app.selected).is_some_and(|selected| {
        app.views
            .iter()
            .filter(|other| other.session.cwd() == selected.session.cwd())
            .count()
            > 1
    });
    if let Some(view) = app.views.get_mut(app.selected) {
        draw_active(
            frame,
            active,
            view,
            app.git.label(),
            app.create.is_none() && app.deletion.is_none(),
            shared_cwd,
            SPINNER[app.spinner],
        );
        if app.create.is_none() && view.session.permission().is_some() {
            status = "Esc cancelar turno   Alt+↑/↓ cambiar".to_owned();
        }
        if !view.notice.is_empty() {
            status = visible(&view.notice);
        }
    } else {
        frame.render_widget(
            Paragraph::new("Creá una sesión con Ctrl+n para empezar.")
                .block(panel("Orch", Style::default(), Padding::new(2, 2, 1, 0)))
                .wrap(Wrap { trim: true }),
            active,
        );
    }
    if let Some(notice) = &app.global_notice {
        status = visible(notice);
    }
    frame.render_widget(Paragraph::new(status).style(surface(PANEL_BACKGROUND)), bar);
    if let Some(create) = &app.create {
        draw_create(frame, area, create);
    }
    if let Some(deletion) = &app.deletion
        && let Some(view) = app.views.get(app.selected)
    {
        draw_deletion(frame, area, deletion, view);
    }
}

fn draw_deletion(frame: &mut Frame, area: Rect, deletion: &Deletion, view: &Conversation) {
    let width = area.width.min(62);
    let height = area.height.min(9);
    let modal = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let alias: String = visible(view.session.alias())
        .chars()
        .take(usize::from(width.saturating_sub(4)))
        .collect();
    let description = if matches!(view.session.provider(), Provider::Agy { .. }) {
        "Se borrarán el historial local y el perfil de agy."
    } else {
        "Se borrará el historial local."
    };
    let action = match deletion {
        Deletion::Confirm => "y Eliminar   Esc Volver",
        Deletion::Pending(_) => "Eliminando…",
    };
    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(alias, Style::default().bold()),
            Line::from(description),
            Line::from(action),
        ])
        .block(
            panel(
                "Eliminar sesión",
                Style::default().fg(Color::Yellow),
                Padding::new(2, 2, 1, 0),
            )
            .style(surface(PANEL_BACKGROUND)),
        )
        .wrap(Wrap { trim: true }),
        modal,
    );
}

fn input_title(label: &str, count: usize, width: u16) -> String {
    if count == 0 {
        return label.to_owned();
    }
    let queue = format!("En cola: {count}");
    let full = format!("{label} · {queue}");
    let available = usize::from(width.saturating_sub(2));
    if full.width() <= available {
        full
    } else if queue.len() <= available {
        queue
    } else {
        format!("Cola {count}")
    }
}

fn draw_permission(
    frame: &mut Frame,
    area: Rect,
    view: &mut Conversation,
    description: Vec<String>,
    workspace_read: bool,
) {
    let accent = Style::default().fg(Color::Yellow);
    let block = panel(
        input_title("Permiso de agy", view.queued_count, area.width),
        accent,
        Padding::new(2, 2, 0, 1),
    )
    .style(surface(PANEL_BACKGROUND));
    let inside = block.inner(area);
    let available = inside.height.saturating_sub(1 + u16::from(workspace_read));
    let clipped = description.len() > usize::from(available);
    view.permission_page = available.saturating_sub(u16::from(clipped));
    let rows = usize::from(view.permission_page);
    let offset = usize::from(view.permission_scroll).min(description.len().saturating_sub(rows));
    view.permission_scroll = offset as u16;
    let mut text: Vec<_> = description
        .into_iter()
        .skip(offset)
        .take(rows)
        .map(Line::from)
        .collect();
    if clipped {
        text.push(Line::from("PgUp/PgDn ver detalles"));
    }
    text.push(Line::styled("y Permitir   n Denegar", accent.bold()));
    if workspace_read {
        text.push(Line::styled(
            if inside.width >= 34 {
                "a Lecturas del proyecto (sesión)"
            } else {
                "a Proyecto (sesión)"
            },
            accent.bold(),
        ));
    }
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn sidebar_alias(alias: &str, width: usize) -> String {
    let alias = visible(alias);
    if alias.width() <= width {
        return alias;
    }
    if let Some((prefix, suffix)) = alias.rsplit_once('-')
        && suffix.len() == 8
        && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        && width > suffix.len()
    {
        let mut room = width - suffix.len() - 1;
        let prefix: String = prefix
            .chars()
            .take_while(|ch| {
                let cells = ch.width().unwrap_or(0);
                let fits = cells <= room;
                room = room.saturating_sub(cells);
                fits
            })
            .collect();
        return format!("{prefix}…{suffix}");
    }
    alias
}

fn indicator(status: Status) -> &'static str {
    match status {
        Status::Idle => "·",
        Status::Running => "▶",
        Status::Cancelling => "…",
        Status::Error => "!",
        Status::Interrupted => "!",
        Status::Closed => "×",
    }
}

fn draw_active(
    frame: &mut Frame,
    area: Rect,
    view: &mut Conversation,
    git_label: Option<&str>,
    editing: bool,
    shared_cwd: bool,
    spinner: char,
) {
    view.history_area = Rect::default();
    let permission = editing.then(|| view.session.permission()).flatten();
    let workspace_read = permission
        .as_ref()
        .is_some_and(|request| request.workspace_read);
    if view
        .shown_permission
        .as_ref()
        .zip(permission.as_ref())
        .is_none_or(|(shown, pending)| !shown.same_request(pending))
    {
        view.permission_scroll = 0;
    }
    if permission.is_some() && (area.width < 24 || area.height < 6 + u16::from(workspace_read)) {
        view.shown_permission = None;
        view.selection.viewport(Rect::default(), 0);
        frame.render_widget(
            Paragraph::new("Ampliá la terminal para ver el permiso").wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    view.shown_permission = permission;
    let description = view
        .shown_permission
        .as_ref()
        .map(|request| wrap(&request.description, usize::from(area.width - 4)));
    let input_height = description.as_ref().map_or_else(
        || if area.height > 10 { 4 } else { 3 },
        |lines| {
            let extra = u16::from(workspace_read);
            (lines.len() + 3 + usize::from(extra))
                .min(usize::from((area.height / 2).max(5 + extra))) as u16
        },
    );
    let git_label = git_label.filter(|_| area.height.saturating_sub(input_height) >= 6);
    let detail_height = 2 + u16::from(git_label.is_some());
    let [detail, history, input] = Layout::vertical([
        Constraint::Length(if description.is_some() {
            area.height
                .saturating_sub(input_height + 3)
                .min(detail_height)
        } else {
            detail_height
        }),
        Constraint::Min(1),
        Constraint::Length(input_height),
    ])
    .areas(area);
    view.history_area = history;
    let (provider, model) = match view.session.provider() {
        Provider::Codex { model } => ("Codex", model),
        Provider::Agy { model } => ("agy", model),
    };
    let (status, id) = view
        .session
        .inspect(|s| (s.status, s.provider_session_id.is_some()));
    let state = match status {
        Status::Idle if view.pending.is_some() => "",
        Status::Idle if id => " · Lista · reanuda",
        Status::Idle => " · Lista",
        Status::Running | Status::Cancelling => "",
        Status::Error => " · Error",
        Status::Interrupted => " · Interrumpida",
        Status::Closed => " · Cerrada",
    };
    let compact = area.width < 44;
    let model = visible(
        view.model
            .reported()
            .or(model.as_deref())
            .unwrap_or(if compact {
                "automático"
            } else {
                "modelo automático"
            }),
    );
    let metadata = if compact {
        format!("{state}  {model}")
    } else {
        format!("  {model}{state}")
    };
    let mut detail_text = vec![
        Line::from(vec![
            Span::styled(provider, Style::default().bold()),
            Span::raw(metadata),
        ]),
        Line::from(format!(
            "{}{}",
            if shared_cwd { "cwd compartido  " } else { "" },
            visible(&view.session.cwd().display().to_string()),
        )),
    ];
    if let Some(git) = git_label {
        detail_text.push(Line::from(visible(git)));
    }
    frame.render_widget(
        Paragraph::new(detail_text).block(Block::new().padding(Padding::horizontal(2))),
        detail,
    );

    let activity = if status == Status::Cancelling {
        Some(Line::styled(
            "  Cancelando",
            Style::default().fg(Color::Yellow).bold(),
        ))
    } else if view.is_waiting() {
        Some(Line::styled(
            format!("  {spinner} Respondiendo"),
            Style::default().fg(ACCENT).bold(),
        ))
    } else {
        None
    };
    let padding = Padding::new(2, 2, u16::from(activity.is_none()), 0);
    let mut block = Block::new().padding(padding);
    if let Some(activity) = activity {
        block = block.title_bottom(activity);
    }
    let inside = block.clone().title("").inner(history);
    if inside.width != view.width {
        view.width = inside.width;
        view.completed_turns = 0;
        view.completed_lines = 0;
        view.transcript_dirty = true;
    }
    if view.transcript_dirty {
        view.transcript_dirty = false;
        view.transcript.truncate(view.completed_lines);
        let width = usize::from(inside.width.max(1));
        view.session.inspect(|snapshot| {
            for turn in &snapshot.history[view.completed_turns..] {
                render_turn(&mut view.transcript, turn, width);
                if matches!(
                    turn.events.last(),
                    Some(
                        AgentEvent::TurnCompleted { .. }
                            | AgentEvent::TurnFailed { .. }
                            | AgentEvent::TurnCancelled
                            | AgentEvent::TurnInterrupted
                    )
                ) {
                    view.completed_turns += 1;
                    view.completed_lines = view.transcript.len();
                }
            }
        });
    }
    let height = usize::from(inside.height);
    let bottom = view.transcript.len().saturating_sub(height);
    let mut offset = view.offset.unwrap_or(bottom).min(bottom);
    if view.scroll_request != 0 {
        offset = offset
            .saturating_add_signed(view.scroll_request)
            .min(bottom);
        view.offset = (offset < bottom).then_some(offset);
        view.scroll_request = 0;
    } else if let Some(saved) = &mut view.offset {
        *saved = offset;
    }
    let lines = view
        .transcript
        .iter()
        .skip(offset)
        .take(height)
        .cloned()
        .collect::<Vec<_>>();
    let title = if offset < bottom {
        "  Conversación   PgDn bajar"
    } else {
        "  Conversación"
    };
    let block = block.title(Line::styled(title, Style::default().bold()));
    frame.render_widget(Paragraph::new(lines).block(block), history);
    let visible_rows = view.transcript.len().saturating_sub(offset).min(height) as u16;
    view.selection.viewport(
        Rect {
            height: visible_rows,
            ..inside
        },
        offset,
    );
    view.selection.draw(frame);

    if let Some(description) = description {
        draw_permission(frame, input, view, description, workspace_read);
        return;
    }
    let label = if view.draft.has_more() {
        "Más borradores"
    } else {
        "Mensaje"
    };
    let title = input_title(label, view.queued_count, input.width);
    let prompt =
        panel(title, Style::default(), Padding::new(2, 2, 0, 1)).style(surface(PANEL_BACKGROUND));
    let inside = prompt.inner(input);
    let (lines, column, row) = view.draft.visible(
        usize::from(inside.width.max(1)),
        usize::from(inside.height.max(1)),
    );
    let lines: Vec<_> = lines.into_iter().map(Line::from).collect();
    if editing && inside.width > 0 && inside.height > 0 {
        let column = column.min(usize::from(inside.width - 1)) as u16;
        let row = row as u16;
        frame.set_cursor_position((inside.x + column, inside.y + row));
    }
    frame.render_widget(Paragraph::new(lines).block(prompt), input);
}

enum TranscriptStyle {
    Reply,
    Progress,
    Tool(ActivityStatus),
}

fn render_turn(lines: &mut Vec<Line<'static>>, turn: &Turn, width: usize) {
    let inset = usize::from(width > 2);
    let content_width = width.saturating_sub(inset * 2).max(1);
    let style = surface(MESSAGE_BACKGROUND);
    let style = if style.bg.is_none() {
        style.reversed()
    } else {
        style
    };
    lines.extend(wrap(&turn.prompt, content_width).into_iter().map(|text| {
        let padding = width.saturating_sub(UnicodeWidthStr::width(text.as_str()) + inset);
        Line::styled(
            format!("{}{text}{}", " ".repeat(inset), " ".repeat(padding)),
            style,
        )
    }));
    let mut messages = Vec::new();
    let mut indices = HashMap::new();
    let mut progress_indices = HashMap::new();
    for event in &turn.events {
        match event {
            AgentEvent::TextDelta { message_id, text }
            | AgentEvent::MessageCompleted { message_id, text } => {
                let index = *indices.entry((false, message_id)).or_insert_with(|| {
                    messages.push((String::new(), TranscriptStyle::Reply));
                    messages.len() - 1
                });
                let message = &mut messages[index].0;
                if matches!(event, AgentEvent::MessageCompleted { .. }) {
                    message.clear();
                }
                message.push_str(text);
            }
            AgentEvent::ProgressDelta { message_id, text } => {
                let index = *progress_indices.entry(message_id).or_insert_with(|| {
                    messages.push((String::new(), TranscriptStyle::Progress));
                    messages.len() - 1
                });
                messages[index].0.push_str(text);
            }
            AgentEvent::Activity { id, label, status } => {
                let index = *indices.entry((true, id)).or_insert_with(|| {
                    messages.push(("Herramienta".to_owned(), TranscriptStyle::Tool(*status)));
                    messages.len() - 1
                });
                if !label.is_empty() {
                    messages[index].0.clone_from(label);
                }
                messages[index].1 = TranscriptStyle::Tool(*status);
            }
            _ => {}
        }
    }
    let terminal = turn.events.last();
    if !messages.is_empty()
        || matches!(
            terminal,
            Some(
                AgentEvent::TurnFailed { .. }
                    | AgentEvent::TurnCancelled
                    | AgentEvent::TurnCompleted { .. }
                    | AgentEvent::TurnInterrupted
            )
        )
    {
        lines.push(Line::default());
    }
    // Providers can consolidate several replies into final_text.
    let last_reply = messages
        .iter()
        .rposition(|(_, style)| matches!(style, TranscriptStyle::Reply));
    let completed = matches!(terminal, Some(AgentEvent::TurnCompleted { .. }));
    for (index, (message, status)) in messages.iter().enumerate() {
        let (text, style) = match status {
            TranscriptStyle::Tool(ActivityStatus::Running) => (
                format!("› {message} · En curso"),
                Style::default().fg(ACCENT),
            ),
            TranscriptStyle::Tool(ActivityStatus::Completed) => {
                (format!("✓ {message}"), Style::default().fg(ACCENT))
            }
            TranscriptStyle::Tool(ActivityStatus::Failed) => (
                format!("! {message} · Falló"),
                Style::default().fg(Color::Yellow),
            ),
            TranscriptStyle::Progress => (
                message.trim_end_matches('\n').to_owned(),
                Style::default().fg(ACCENT).add_modifier(Modifier::ITALIC),
            ),
            TranscriptStyle::Reply if completed && Some(index) == last_reply => (
                message.trim_end_matches('\n').to_owned(),
                Style::default().bold(),
            ),
            TranscriptStyle::Reply => (message.trim_end_matches('\n').to_owned(), Style::default()),
        };
        lines.extend(
            wrap(&text, width)
                .into_iter()
                .map(|line| Line::styled(line, style)),
        );
    }
    match terminal {
        Some(AgentEvent::TurnFailed { message, .. }) => {
            lines.push(Line::styled(
                "Error",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            lines.extend(wrap(message, width).into_iter().map(Line::from));
        }
        Some(AgentEvent::TurnCancelled) => {
            lines.push(Line::styled("Turno cancelado", Color::Yellow))
        }
        Some(AgentEvent::TurnInterrupted) => {
            lines.push(Line::styled("Turno interrumpido", Color::Yellow))
        }
        Some(AgentEvent::TurnCompleted { final_text })
            if last_reply.is_none() && !final_text.is_empty() =>
        {
            lines.extend(
                wrap(final_text.trim_end_matches('\n'), width)
                    .into_iter()
                    .map(|line| Line::styled(line, Style::default().bold())),
            );
        }
        _ => {}
    }
    lines.push(Line::default());
}

fn visible(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut column = 0;
    let mut line = String::new();
    let text = text.replace('\t', "    ");
    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut line));
            column = 0;
            continue;
        }
        let Some(size) = ch.width() else {
            continue;
        };
        if column > 0 && column + size > width {
            lines.push(std::mem::take(&mut line));
            column = 0;
        }
        line.push(ch);
        column += size;
    }
    lines.push(line);
    lines
}

fn draw_create(frame: &mut Frame, area: Rect, create: &Create) {
    let width = area.width.min(72);
    let height = area.height.min(11);
    let modal = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, modal);
    let values = [
        (if create.agy { "agy" } else { "Codex" }).to_owned(),
        if create.fields[0].is_empty() {
            "predeterminado".to_owned()
        } else {
            visible(&create.fields[0])
        },
        visible(&create.fields[1]),
        visible(&create.fields[2]),
    ];
    let mut text: Vec<_> = ["Proveedor", "Modelo opcional", "Alias opcional", "Cwd"]
        .into_iter()
        .zip(values)
        .enumerate()
        .map(|(index, (label, value))| {
            let style = if create.field == index {
                Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            Line::from(Span::styled(
                format!(
                    "{} {label}  {value}",
                    if create.field == index { "›" } else { " " }
                ),
                style,
            ))
        })
        .collect();
    if let Some(error) = &create.error {
        text.push(Line::styled(visible(error), Color::Red));
    }
    text.push(Line::from(
        "Tab campo   ←/→ proveedor   Enter crear   Esc cerrar",
    ));
    frame.render_widget(
        Paragraph::new(text)
            .block(
                panel("Nueva sesión", Style::default(), Padding::new(2, 2, 1, 0))
                    .style(surface(PANEL_BACKGROUND)),
            )
            .wrap(Wrap { trim: true }),
        modal,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_final_replies_are_bold() {
        let mut turn = Turn {
            id: 1,
            prompt: "prompt".into(),
            events: vec![
                AgentEvent::MessageCompleted {
                    message_id: "1".into(),
                    text: "avance".into(),
                },
                AgentEvent::TextDelta {
                    message_id: "2".into(),
                    text: "respuesta".into(),
                },
            ],
        };
        let bold_lines = |turn: &Turn| {
            let mut lines = Vec::new();
            render_turn(&mut lines, turn, 40);
            lines
                .into_iter()
                .filter(|line| line.style.add_modifier.contains(Modifier::BOLD))
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
        };
        assert!(bold_lines(&turn).is_empty());
        turn.events.push(AgentEvent::TurnCancelled);
        assert!(bold_lines(&turn).is_empty());
        turn.events.pop();
        turn.events.push(AgentEvent::TurnCompleted {
            final_text: "avance\n\nrespuesta".into(),
        });
        assert_eq!(bold_lines(&turn), ["respuesta"]);
        turn.events = vec![AgentEvent::TurnCompleted {
            final_text: "solo resultado".into(),
        }];
        assert_eq!(bold_lines(&turn), ["solo resultado"]);
    }
}
