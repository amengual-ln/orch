mod draft;
mod git;
mod model;
mod selection;
mod view;

use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Result, ensure};
use crossterm::{
    clipboard::CopyToClipboard,
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEvent,
        MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        supports_keyboard_enhancement,
    },
};
use orch::{
    agy::Agy,
    codex::Codex,
    events::AgentEvent,
    session::{CommandError, MAX_PROMPT_BYTES, Provider, Runner, Session, Sessions, Status},
};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Position, Rect},
    text::Line,
};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
    time,
};

pub struct Options {
    pub cwd: PathBuf,
    pub sessions: PathBuf,
    pub codex: PathBuf,
    pub agy: PathBuf,
    pub timeout: Duration,
}

impl Options {
    fn runner(&self, provider: &Provider, cwd: PathBuf) -> Result<Runner> {
        match provider {
            Provider::Agy { model } => Ok(Runner::InteractiveAgy(
                orch::session::InteractiveAgy::new(Agy {
                    executable: self.agy.clone(),
                    cwd,
                    timeout: self.timeout,
                    model: model.clone(),
                })?,
            )),
            Provider::Codex { model } => Ok(Runner::Codex(Codex {
                executable: self.codex.clone(),
                cwd,
                timeout: self.timeout,
                model: model.clone(),
            })),
        }
    }
}

struct RestoreTerminal {
    keyboard_enhanced: bool,
}

impl RestoreTerminal {
    fn enter() -> Result<Self> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "la TUI requiere una terminal. Para la CLI usá --smoke-test"
        );
        enable_raw_mode()?;
        let restore = Self {
            keyboard_enhanced: false,
        };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste,
            EnableMouseCapture
        )?;
        Ok(restore)
    }
    fn enable_keyboard_enhancement(&mut self) -> Result<()> {
        match supports_keyboard_enhancement() {
            Ok(true) => {
                self.keyboard_enhanced = true;
                execute!(
                    io::stdout(),
                    PushKeyboardEnhancementFlags(
                        KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                    )
                )?;
            }
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, "using legacy terminal keyboard input"),
        }
        Ok(())
    }
}

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        if self.keyboard_enhanced
            && let Err(error) = execute!(io::stdout(), PopKeyboardEnhancementFlags)
        {
            tracing::error!(%error, "could not restore keyboard protocol");
        }
        if let Err(error) = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        ) {
            tracing::error!(%error, "could not restore terminal screen");
        }
        if let Err(error) = disable_raw_mode() {
            tracing::error!(%error, "could not restore terminal input");
        }
    }
}

struct Create {
    agy: bool,
    field: usize,
    fields: [String; 3],
    error: Option<String>,
}

impl Create {
    fn new(cwd: &std::path::Path) -> Self {
        Self {
            agy: false,
            field: 0,
            fields: [String::new(), String::new(), cwd.display().to_string()],
            error: None,
        }
    }

    fn runner(&self, options: &Options) -> Result<Runner> {
        let model = self.fields[0].trim();
        let model = (!model.is_empty()).then(|| model.to_owned());
        let provider = if self.agy {
            Provider::Agy { model }
        } else {
            Provider::Codex { model }
        };
        options.runner(&provider, PathBuf::from(&self.fields[2]))
    }
}

struct Submission {
    prompt: String,
    cursor: usize,
    task: JoinHandle<Result<u64, CommandError>>,
}

struct Conversation {
    session: Session,
    model: model::Model,
    draft: draft::Draft,
    pending: Option<Submission>,
    queued: String,
    queued_count: usize,
    notice: String,
    shown_permission: Option<orch::session::Permission>,
    permission_scroll: u16,
    permission_page: u16,
    offset: Option<usize>,
    scroll_request: isize,
    history_area: Rect,
    selection: selection::Selection,
    width: u16,
    transcript_dirty: bool,
    completed_turns: usize,
    completed_lines: usize,
    transcript: Vec<Line<'static>>,
}

impl Conversation {
    fn new(session: Session) -> Self {
        Self {
            session,
            model: model::Model::default(),
            draft: draft::Draft::default(),
            pending: None,
            queued: String::new(),
            queued_count: 0,
            notice: String::new(),
            shown_permission: None,
            permission_scroll: 0,
            permission_page: 0,
            offset: None,
            scroll_request: 0,
            history_area: Rect::default(),
            selection: selection::Selection::default(),
            width: 0,
            transcript: Vec::new(),
            transcript_dirty: true,
            completed_turns: 0,
            completed_lines: 0,
        }
    }

    async fn refresh(&mut self) -> bool {
        let updated = self.session.take_update();
        let model_updated = self.model.refresh(&self.session).await;
        if updated {
            self.transcript_dirty = true;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|submission| submission.task.is_finished())
            && let Some(Submission {
                prompt,
                cursor,
                task,
            }) = self.pending.take()
        {
            self.notice = match task.await {
                Ok(Ok(_)) => return true,
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
            };
            self.restore_queue();
            self.draft.restore(prompt, cursor);
            return true;
        }
        updated || model_updated
    }

    fn dispatch_queue(&mut self) -> bool {
        if self.pending.is_none() && self.queued_count > 0 {
            let (status, completed) = self.session.inspect(|state| {
                (
                    state.status,
                    matches!(
                        state.history.last().and_then(|turn| turn.events.last()),
                        Some(AgentEvent::TurnCompleted { .. })
                    ),
                )
            });
            if !matches!(status, Status::Running | Status::Cancelling) {
                if status == Status::Idle && completed {
                    let prompt = self.take_queue();
                    let cursor = prompt.len();
                    self.start(prompt, cursor);
                } else {
                    self.restore_queue();
                    self.notice = "Mensajes pendientes devueltos al borrador".into();
                }
                return true;
            }
        }
        false
    }

    fn take_queue(&mut self) -> String {
        self.queued_count = 0;
        std::mem::take(&mut self.queued)
    }

    fn restore_queue(&mut self) {
        if self.queued_count > 0 {
            let prompt = self.take_queue();
            let cursor = prompt.len();
            self.draft.restore(prompt, cursor);
        }
    }

    fn submit(&mut self) {
        if self.draft.text.trim().is_empty() {
            return;
        }
        self.notice.clear();
        if self.pending.is_some()
            || self.queued_count > 0
            || self
                .session
                .inspect(|state| matches!(state.status, Status::Running | Status::Cancelling))
        {
            let separator = if self.queued_count == 0 { "" } else { "\n\n" };
            if self.queued.len() + separator.len() + self.draft.text.len() > MAX_PROMPT_BYTES {
                self.notice = "El lote supera 64 KiB. El mensaje sigue en el borrador.".into();
                return;
            }
            self.queued.push_str(separator);
            self.queued.push_str(&self.draft.take().0);
            self.queued_count += 1;
            return;
        }
        let (prompt, cursor) = self.draft.take();
        self.start(prompt, cursor);
    }

    fn start(&mut self, prompt: String, cursor: usize) {
        let session = self.session.clone();
        let sent = prompt.clone();
        self.pending = Some(Submission {
            prompt,
            cursor,
            task: tokio::spawn(async move { session.send_turn(sent).await }),
        });
    }

    fn cancel(&mut self) {
        // A successful provider exit can win the race with cancellation.
        self.restore_queue();
        if self.session.inspect(|s| s.status) == Status::Running {
            let session = self.session.clone();
            tokio::spawn(async move {
                if let Err(error) = session.cancel().await {
                    tracing::warn!(%error, "could not request turn cancellation");
                }
            });
        }
    }

    fn is_waiting(&self) -> bool {
        self.pending.is_some()
            || self
                .session
                .inspect(|state| state.status == Status::Running)
    }
}

enum Deletion {
    Confirm,
    Pending(oneshot::Receiver<Result<Option<String>>>),
}

struct App {
    options: Options,
    sessions: Sessions,
    git: git::Git,
    views: Vec<Conversation>,
    selected: usize,
    spinner: usize,
    create: Option<Create>,
    deletion: Option<Deletion>,
    global_notice: Option<String>,
    quit: Option<bool>,
    quit_visible: bool,
}

impl App {
    fn mouse(&mut self, mouse: MouseEvent) -> (bool, Option<String>) {
        if self.create.is_some() || self.deletion.is_some() {
            return (false, None);
        }
        let Some(active) = self.views.get_mut(self.selected) else {
            return (false, None);
        };
        let lines = match mouse.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return active.selection.mouse(mouse, &active.transcript),
        };
        if active
            .history_area
            .contains(Position::new(mouse.column, mouse.row))
        {
            active.scroll_request = active.scroll_request.saturating_add(lines);
            return (true, None);
        }
        (false, None)
    }

    fn refresh_deletion(&mut self) -> bool {
        let Some(Deletion::Pending(response)) = &mut self.deletion else {
            return false;
        };
        let outcome = match response.try_recv() {
            Ok(outcome) => outcome,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(error) => Err(error.into()),
        };
        self.deletion = None;
        match outcome {
            Ok(notice) => {
                let mut view = self.views.remove(self.selected);
                view.model.shutdown();
                self.sessions.forget_closed(view.session.id());
                self.selected = self.selected.min(self.views.len().saturating_sub(1));
                self.global_notice =
                    Some(notice.unwrap_or_else(|| "Sesión eliminada de Orch.".into()));
            }
            Err(error) => {
                self.global_notice = Some(format!("No se pudo eliminar la sesión: {error}"));
            }
        }
        true
    }

    async fn handle(&mut self, input: Event) {
        let key = match &input {
            Event::Key(key) if key.kind != KeyEventKind::Release => Some(*key),
            Event::Paste(_) => None,
            _ => return,
        };

        self.global_notice = None;
        if self.deletion.is_some() {
            if matches!(self.deletion, Some(Deletion::Confirm)) {
                match key {
                    Some(key) if key.code == KeyCode::Esc => self.deletion = None,
                    Some(KeyEvent {
                        code: KeyCode::Char('y'),
                        modifiers: KeyModifiers::NONE,
                        kind: KeyEventKind::Press,
                        ..
                    }) => match self.views[self.selected].session.request_deletion() {
                        Ok(response) => self.deletion = Some(Deletion::Pending(response)),
                        Err(error) => {
                            self.deletion = None;
                            self.global_notice =
                                Some(format!("No se pudo eliminar la sesión: {error}"));
                        }
                    },
                    _ => {}
                }
            }
            return;
        }
        if let Some(create) = &mut self.create {
            match key.map(|key| key.code) {
                Some(KeyCode::Esc) => self.create = None,
                Some(KeyCode::Tab | KeyCode::Down) => create.field = (create.field + 1) % 4,
                Some(KeyCode::BackTab | KeyCode::Up) => create.field = (create.field + 3) % 4,
                Some(KeyCode::Enter) => {
                    let result = match create.runner(&self.options) {
                        Ok(runner) => self.sessions.create_saved(&create.fields[1], runner).await,
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(session) => {
                            self.selected = self.views.len();
                            self.views.push(Conversation::new(session));
                            self.create = None;
                        }
                        Err(error) => create.error = Some(error.to_string()),
                    }
                }
                Some(KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')) if create.field == 0 => {
                    create.agy = !create.agy;
                }
                _ => {
                    if let Some(field) = create.field.checked_sub(1) {
                        let value = &mut create.fields[field];
                        let mut cursor = value.len();
                        draft::edit(value, &mut cursor, input, false);
                    }
                }
            }
            return;
        }
        if key.is_some_and(|key| control(key, 'n'))
            && self
                .views
                .get(self.selected)
                .is_none_or(|view| view.session.permission().is_none())
        {
            if let Some(active) = self.views.get_mut(self.selected) {
                active.selection.clear();
            }
            self.create = Some(Create::new(&self.options.cwd));
            return;
        }
        let Some(active) = self.views.get_mut(self.selected) else {
            return;
        };
        match key {
            Some(key) if control(key, 'd') && key.kind == KeyEventKind::Press => {
                if active.queued_count > 0
                    || active.pending.is_some()
                    || active
                        .session
                        .inspect(|s| matches!(s.status, Status::Running | Status::Cancelling))
                {
                    active.notice =
                        "Cancelá el turno o esperá a que termine antes de eliminar.".into();
                } else {
                    active.notice.clear();
                    active.selection.clear();
                    self.deletion = Some(Deletion::Confirm);
                }
            }
            Some(key) if key.modifiers == KeyModifiers::ALT && key.code == KeyCode::Down => {
                active.shown_permission = None;
                active.history_area = Rect::default();
                active.selection.viewport(Rect::default(), 0);
                self.selected = (self.selected + 1) % self.views.len();
            }
            Some(key) if key.modifiers == KeyModifiers::ALT && key.code == KeyCode::Up => {
                active.shown_permission = None;
                active.history_area = Rect::default();
                active.selection.viewport(Rect::default(), 0);
                self.selected = (self.selected + self.views.len() - 1) % self.views.len();
            }
            _ if active.shown_permission.is_some() || active.session.permission().is_some() => {
                match key {
                    Some(KeyEvent {
                        code: KeyCode::Char(letter @ ('y' | 'n' | 'a')),
                        modifiers: KeyModifiers::NONE,
                        kind: KeyEventKind::Press,
                        ..
                    }) => {
                        if let Some(permission) = &active.shown_permission {
                            if letter == 'a' {
                                permission.allow_workspace();
                            } else {
                                permission.answer(letter == 'y');
                            }
                        }
                    }
                    Some(key) if key.code == KeyCode::PageDown => {
                        active.permission_scroll = active
                            .permission_scroll
                            .saturating_add(active.permission_page);
                    }
                    Some(key) if key.code == KeyCode::PageUp => {
                        active.permission_scroll = active
                            .permission_scroll
                            .saturating_sub(active.permission_page);
                    }
                    Some(key) if key.code == KeyCode::Esc => active.cancel(),
                    _ => {}
                }
            }
            Some(key) if matches!(key.code, KeyCode::PageDown | KeyCode::PageUp) => {
                let page =
                    isize::try_from((active.history_area.height.saturating_sub(2) / 2).max(1))
                        .unwrap_or(1);
                active.scroll_request = if key.code == KeyCode::PageUp {
                    active.scroll_request.saturating_sub(page)
                } else {
                    active.scroll_request.saturating_add(page)
                };
            }
            Some(key) if key.code == KeyCode::Enter && key.modifiers.is_empty() => active.submit(),
            Some(key) if key.code == KeyCode::Esc => {
                active.cancel();
            }
            _ => active.draft.handle(input),
        }
    }
}

fn control(key: KeyEvent, letter: char) -> bool {
    key.code == KeyCode::Char(letter) && key.modifiers.contains(KeyModifiers::CONTROL)
}

pub async fn run(options: Options, mut signal: watch::Receiver<bool>) -> Result<bool> {
    // The default hook writes to stderr before unwinding. Keep diagnostics in the file.
    std::panic::set_hook(Box::new(|info| {
        tracing::error!(location = ?info.location(), "terminal UI panicked");
    }));
    let mut restore = RestoreTerminal::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    ensure!(
        size.width > 0 && size.height > 0,
        "la terminal informó un tamaño vacío"
    );
    restore.enable_keyboard_enhancement()?;
    let (sessions, restored) = Sessions::restore(options.sessions.clone(), |provider, cwd| {
        options.runner(provider, cwd)
    })
    .await?;
    let mut app = App {
        options,
        sessions,
        git: git::Git::default(),
        views: restored.into_iter().map(Conversation::new).collect(),
        selected: 0,
        spinner: 0,
        create: None,
        deletion: None,
        global_notice: None,
        quit: None,
        quit_visible: false,
    };
    let mut ticks = time::interval(Duration::from_millis(40));
    ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let started = time::Instant::now();
    let result = async {
        let mut dirty = true;
        loop {
            tokio::select! {
                _ = signal.wait_for(|value| *value) => return Ok(true),
                _ = ticks.tick() => {}
            }
            dirty |= app.refresh_deletion();
            for conversation in &mut app.views {
                dirty |= conversation.refresh().await;
            }
            for _ in 0..32 {
                // The Unix poll backend preserves keyboard readiness alongside SIGWINCH.
                if !event::poll(Duration::from_millis(1))? {
                    break;
                }
                let input = event::read()?;
                if let Some(interrupted) = app.quit {
                    if let Event::Key(key) = input
                        && key.kind == KeyEventKind::Press
                    {
                        if key.code == KeyCode::Esc {
                            app.quit = None;
                            app.quit_visible = false;
                        } else if app.quit_visible
                            && key.code == KeyCode::Char('y')
                            && key.modifiers.is_empty()
                        {
                            return Ok(interrupted);
                        }
                    }
                    dirty = true;
                    continue;
                }
                if let Event::Mouse(mouse) = input {
                    let (changed, copy) = app.mouse(mouse);
                    dirty |= changed;
                    if let Some(text) = copy {
                        execute!(
                            terminal.backend_mut(),
                            CopyToClipboard::to_clipboard_from(text)
                        )?;
                    }
                    continue;
                }
                dirty = true;
                if let Event::Key(key) = &input
                    && key.kind != KeyEventKind::Release
                    && (control(*key, 'c')
                        || (key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::ALT))
                {
                    if app.views.iter().any(|view| {
                        view.queued_count > 0 || view.pending.is_some() || view.draft.has_more()
                    }) {
                        for view in &mut app.views {
                            view.restore_queue();
                        }
                        app.quit = Some(control(*key, 'c'));
                        break;
                    }
                    return Ok(control(*key, 'c'));
                }
                app.handle(input).await;
            }
            // Process Esc and quit before handing a batch to the controller.
            for view in &mut app.views {
                dirty |= view.dispatch_queue();
            }
            let cwd = app.views.get(app.selected).map(|view| view.session.cwd());
            dirty |= app.git.refresh(cwd).await;
            let spinner =
                (started.elapsed().as_millis() / 120 % view::SPINNER.len() as u128) as usize;
            if app.spinner != spinner {
                app.spinner = spinner;
                dirty |= app.create.is_none()
                    && app
                        .views
                        .get(app.selected)
                        .is_some_and(Conversation::is_waiting);
            }
            if dirty {
                terminal.draw(|frame| view::draw(&mut app, frame))?;
                dirty = false;
            }
        }
    }
    .await;
    drop(terminal);
    drop(restore);
    let (shutdown, ()) = tokio::join!(app.sessions.shutdown(), app.git.shutdown());
    for view in &mut app.views {
        view.model.shutdown();
    }
    shutdown?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn escape_withdraws_follow_up_even_if_provider_already_succeeded() -> Result<()> {
        let cwd = tempfile::tempdir()?;
        let executable = cwd.path().join("provider");
        std::fs::write(
            &executable,
            concat!(
                "#!/usr/bin/env python3\n",
                include_str!("../../tests/support/tui_provider.py")
            ),
        )?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        let mut sessions = Sessions::default();
        let session = sessions.create(
            "late-cancel",
            Runner::Codex(orch::codex::Codex {
                executable,
                cwd: cwd.path().into(),
                timeout: Duration::from_secs(5),
                model: None,
            }),
        )?;
        let mut view = Conversation::new(session);
        view.start("first".into(), 5);
        view.draft.restore("next".into(), 4);
        view.submit();
        assert_eq!(view.queued_count, 1);

        // Hold back dispatch to reproduce completion between redraw and Esc.
        time::timeout(Duration::from_secs(8), async {
            loop {
                view.refresh().await;
                if view.pending.is_none() && view.session.inspect(|s| s.status != Status::Running) {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(view.session.inspect(|s| matches!(
            s.history.last().and_then(|turn| turn.events.last()),
            Some(AgentEvent::TurnCompleted { .. })
        )));
        view.cancel();
        assert!(!view.dispatch_queue());
        assert_eq!(view.draft.text, "next");
        assert!(view.pending.is_none());
        sessions.shutdown().await
    }
}
