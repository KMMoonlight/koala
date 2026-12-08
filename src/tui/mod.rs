use crate::config::{PermissionMode, Theme};
mod attachments;
mod btw;
mod clipboard;
mod composer;
mod controls;
mod extension_ui;
mod graph;
mod input;
mod logo;
mod markdown;
mod mentions;
mod mouse;
#[cfg(test)]
mod mouse_tests;
mod panels;
mod pastes;
mod permission;
mod queue;
#[cfg(test)]
mod queue_tests;
mod setup;
mod text;
mod theme;
mod transcript;
mod view;

use crate::agent::Agent;
use crate::agent::event::{SessionCommand, TaskView, UiEvent};
use crate::agent::session::{self, SessionHandle};
use crate::config::Config;
use crate::i18n::{self, Key, Lang};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures_util::StreamExt;
use permission::PermissionPrompt;
use ratatui::style::Style;
#[cfg(test)]
use ratatui::text::Line;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
#[cfg(test)]
use transcript::ToolEntry;
use transcript::{EntryKind, Scroll, ToolState, Transcript};
use tui_textarea::TextArea;
use view::draw;

enum Panel {
    Graph(Box<graph::View>),
    Theme {
        selected: usize,
    },
    Sessions {
        selected: usize,
        loading: bool,
    },
    Permissions {
        selected: usize,
    },
    Model {
        selected: usize,
    },
    Effort {
        selected: usize,
    },
    Todos {
        scroll: usize,
    },
    Help {
        scroll: usize,
    },
    History {
        query: String,
        selected: usize,
    },
    Tasks {
        selected: Option<usize>,
        output: bool,
        scroll: usize,
    },
}

/// UI state only; all agent operations go through SessionCommand / UiEvent.
struct App {
    extension_ui: extension_ui::View,
    session: SessionHandle,
    btw: Option<btw::Conversation>,
    temporary: bool,
    history: input::History,
    menu_selected: usize,
    menu_dismissed: bool,
    panel: Option<Panel>,
    login_form: Option<setup::Form>,
    llm_config: crate::config::LlmConfig,
    graph: crate::agent::graph::Graph,
    graph_received: Instant,
    tasks: Vec<TaskView>,
    sessions: Vec<crate::agent::transcripts::SessionView>,
    tasks_received: Instant,
    model: String,
    models: Vec<String>,
    reasoning_efforts: Vec<String>,
    reasoning_effort: Option<String>,
    context_window: Option<u64>,
    context_used: Option<u64>,
    token_usage: Option<crate::llm::TokenUsage>,
    directory: String,
    plan_mode: bool,
    permission_mode: PermissionMode,
    pending_permission_mode: Option<PermissionMode>,
    /// Interface language; drives every label and the system prompt.
    lang: Lang,
    language_path: Option<std::path::PathBuf>,
    theme: Theme,
    theme_path: Option<std::path::PathBuf>,
    background_count: usize,
    transcript: Transcript,
    input: TextArea<'static>,
    composer: composer::Viewport,
    images: attachments::DraftImages,
    pastes: pastes::Pastes,
    clipboard_pending: Option<clipboard::Pending>,
    clipboard_copy_pending: Option<clipboard::CopyPending>,
    clipboard_owner: clipboard::CopyOwner,
    mouse: mouse::State,
    terminal_selection: bool,
    permission: Option<PermissionPrompt>,
    busy: bool,
    queue: queue::Queue,
    restarting: bool,
    status: String,
    started: Option<Instant>,
    last_elapsed: Option<Duration>,
    hint: Option<String>,
    quit: bool,
}

fn new_input(lang: Lang) -> TextArea<'static> {
    let mut input = TextArea::default();
    input.set_placeholder_text(i18n::text(lang, Key::InputPlaceholder));
    input.set_placeholder_style(theme::subtle());
    input.set_cursor_line_style(Style::default());
    input.set_selection_style(theme::selection());
    input
}

impl App {
    fn new(session: SessionHandle) -> Self {
        Self {
            session,
            btw: None,
            temporary: false,
            extension_ui: extension_ui::View::default(),
            history: input::History::default(),
            menu_selected: 0,
            menu_dismissed: false,
            panel: None,
            login_form: None,
            llm_config: crate::config::LlmConfig::default(),
            graph: Default::default(),
            graph_received: Instant::now(),
            tasks: Vec::new(),
            sessions: Vec::new(),
            tasks_received: Instant::now(),
            model: String::new(),
            models: Vec::new(),
            reasoning_efforts: Vec::new(),
            reasoning_effort: None,
            context_window: None,
            context_used: None,
            token_usage: None,
            directory: String::new(),
            plan_mode: false,
            permission_mode: PermissionMode::Normal,
            pending_permission_mode: None,
            lang: Lang::default(),
            language_path: None,
            theme: Theme::default(),
            theme_path: None,
            background_count: 0,
            transcript: Transcript::default(),
            composer: Default::default(),
            input: new_input(Lang::default()),
            images: attachments::DraftImages::default(),
            pastes: Default::default(),
            clipboard_pending: None,
            clipboard_copy_pending: None,
            clipboard_owner: Default::default(),
            mouse: mouse::State::default(),
            terminal_selection: true,
            permission: None,
            busy: false,
            queue: queue::Queue::default(),
            restarting: false,
            status: String::new(),
            started: None,
            last_elapsed: None,
            hint: None,
            quit: false,
        }
    }

    fn configure_appearance(&mut self, cfg: &Config) {
        self.llm_config = cfg.llm.clone();
        self.theme = cfg.theme;
        self.theme_path = cfg.theme_path.clone();
        self.set_lang(cfg.lang);
        self.language_path = cfg.language_path.clone();
    }

    fn push(&mut self, entry: EntryKind) {
        self.transcript.push(entry);
    }

    fn toggle_details(&mut self) {
        self.transcript.toggle_details();
        self.hint = None;
    }

    fn start(&mut self, status: &str) {
        self.busy = true;
        self.started = Some(Instant::now());
        self.last_elapsed = None;
        self.status = status.into();
        self.hint = None;
    }

    fn finish(&mut self) {
        self.permission = None;
        self.transcript.finish();
        if !self.restarting {
            self.busy = false;
            if let Some(started) = self.started.take() {
                self.last_elapsed = Some(started.elapsed());
            }
            self.status.clear();
        }
    }

    /// Switch the interface language. The transcript cache keys on language;
    /// draft, cursor and scroll stay untouched.
    fn set_lang(&mut self, lang: Lang) {
        if self.lang == lang {
            return;
        }
        self.lang = lang;
        self.input
            .set_placeholder_text(i18n::text(lang, Key::InputPlaceholder));
        self.hint = None;
    }

    fn cancel(&mut self) {
        if self.busy && !self.restarting && !self.queue.cancelling {
            self.queue.cancelling = !self.temporary;
            self.session.send(SessionCommand::Cancel);
            self.status = i18n::text(self.lang, Key::StatusInterrupting).into();
            self.permission = None;
        }
    }
}

pub async fn run(cfg: &Config) -> anyhow::Result<()> {
    let configured;
    let cfg = if crate::setup::needs_setup(cfg) {
        if !setup::run(cfg).await? {
            return Ok(());
        }
        configured = Config::load()?;
        &configured
    } else {
        cfg
    };
    let trusted = crate::project_trust::interactive(cfg)?;
    let (handle, events) = session::spawn_tui(Agent::new(&trusted).await?);
    let mut app = App::new(handle);
    app.configure_appearance(cfg);
    app.model = cfg.llm.model.clone();
    app.directory = std::env::current_dir()?.display().to_string();
    match input::History::load(
        cfg.agent.session_dir.join(".input-history"),
        app.directory.clone(),
    ) {
        Ok(history) => app.history = history,
        Err(e) => app.push(EntryKind::Note(i18n::fill(
            app.lang,
            Key::NoteHistoryLoadFailed,
            &[("e", &e.to_string())],
        ))),
    }
    let mut terminal = ratatui::init();
    let result = match crossterm::execute!(
        std::io::stdout(),
        crossterm::cursor::SetCursorStyle::SteadyBar,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::PushKeyboardEnhancementFlags(
            crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        )
    ) {
        Ok(()) => event_loop(&mut terminal, &mut app, events).await,
        Err(e) => Err(e.into()),
    };
    if !app.terminal_selection {
        let _ = crossterm::execute!(
            terminal.backend_mut(),
            crossterm::event::DisableMouseCapture
        );
    }
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags,
        crossterm::event::DisableBracketedPaste,
        crossterm::cursor::SetCursorStyle::DefaultUserShape
    );
    app.session.send(SessionCommand::Shutdown);
    ratatui::restore();
    result
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    mut events: mpsc::UnboundedReceiver<UiEvent>,
) -> anyhow::Result<()> {
    let mut keys = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        terminal.draw(|f| draw(f, app))?;
        tokio::select! {
            key = keys.next() => match key {
                Some(Ok(event)) => handle_terminal_event(app, event, terminal.backend_mut())?,
                Some(Err(e)) => return Err(e.into()),
                None => app.quit = true,
            },
            result = clipboard::next(&mut app.clipboard_pending) => clipboard::apply(app, result),
            result = clipboard::next_copy(&mut app.clipboard_copy_pending) => clipboard::apply_copy(app, result),
            ev = btw::next_event(&mut app.btw) => {
                if let Some(side) = &mut app.btw {
                    match ev {
                        Some(btw::SideEvent::Agent(ev)) => handle_ui_event(&mut side.app, ev),
                        Some(btw::SideEvent::Clipboard(result)) => clipboard::apply(&mut side.app, result),
                        Some(btw::SideEvent::Copy(result)) => clipboard::apply_copy(&mut side.app, result),
                        None => {
                            side.app.finish();
                            side.app.hint = Some(i18n::text(side.app.lang, Key::BtwClosed).into());
                        }
                    }
                }
            },
            ev = events.recv() => match ev {
                Some(ev) => handle_ui_event(app, ev),
                None => return Ok(()),
            },
            _ = tick.tick(), if app.busy || app.btw.as_ref().is_some_and(|s| s.app.busy) || mouse::autoscrolling(app) || matches!(app.panel, Some(Panel::Tasks { .. } | Panel::Graph(_))) => {
                mouse::tick(app);
                if matches!(app.panel, Some(Panel::Graph(_))) && app.graph_received.elapsed() >= Duration::from_secs(1) {
                    app.graph_received = Instant::now();
                    app.session.send(SessionCommand::ShowGraph);
                }
            }
        }
        if app.quit {
            app.btw.take();
            app.session.send(SessionCommand::Shutdown);
            // Wait for foreground cancellation and process cleanup before exit.
            while events.recv().await.is_some() {}
            return Ok(());
        }
    }
}

fn handle_terminal_event(
    app: &mut App,
    event: Event,
    terminal: &mut impl std::io::Write,
) -> std::io::Result<()> {
    match event {
        Event::Key(key)
            if key.code == KeyCode::F(2)
                && key.modifiers.is_empty()
                && app.login_form.is_none() =>
        {
            if key.kind == KeyEventKind::Press {
                if app.terminal_selection {
                    crossterm::execute!(terminal, crossterm::event::EnableMouseCapture)?;
                } else {
                    crossterm::execute!(terminal, crossterm::event::DisableMouseCapture)?;
                }
                app.terminal_selection = !app.terminal_selection;
                mouse::clear_selections(app);
            }
        }
        Event::Key(key) if matches!(key.code, KeyCode::Modifier(_)) => {}
        Event::Key(key) if key.kind != KeyEventKind::Release => handle_key(app, key),
        Event::Paste(text) => handle_paste(app, &text),
        Event::Mouse(event) if app.login_form.is_none() && !app.terminal_selection => {
            mouse::handle(app, event)
        }
        _ => {}
    }
    Ok(())
}

fn handle_ui_event(app: &mut App, ev: UiEvent) {
    match ev {
        UiEvent::ExtensionUi(snapshot) => app.extension_ui.update(snapshot),
        UiEvent::Graph(graph) => {
            app.graph = graph;
            app.graph_received = Instant::now();
        }
        UiEvent::ContextUsage(tokens) => {
            app.context_used = tokens;
            if tokens.is_none() {
                app.token_usage = None;
            }
        }
        UiEvent::TokenUsage(usage) => app.token_usage = Some(usage),
        UiEvent::Tasks(tasks) => {
            app.tasks = tasks;
            app.tasks_received = Instant::now();
            if let Some(Panel::Tasks { selected, .. }) = &mut app.panel
                && !app.tasks.iter().any(|t| Some(t.id) == *selected)
            {
                *selected = app.tasks.first().map(|t| t.id);
            }
        }
        UiEvent::PermissionMode(mode) => {
            app.permission_mode = mode;
            if app.pending_permission_mode == Some(mode) {
                app.pending_permission_mode = None;
            }
        }
        UiEvent::PlanMode(on) => app.plan_mode = on,
        UiEvent::ModelSettings {
            model,
            models,
            reasoning_efforts,
            reasoning_effort,
            context_window,
        } => {
            if app.model != model {
                app.context_used = None;
                app.token_usage = None;
            }
            app.llm_config.model = model.clone();
            app.model = model;
            app.models = models;
            app.reasoning_efforts = reasoning_efforts;
            app.reasoning_effort = reasoning_effort;
            app.context_window = context_window;
        }
        UiEvent::BackgroundCount(n) => app.background_count = n,
        UiEvent::Status(status) => app.status = status,
        UiEvent::RewindText(n) => app.transcript.rewind_text(n),
        UiEvent::Text(delta) => app.transcript.append_text(delta),
        UiEvent::Todos(items) => app.transcript.set_todos(items),
        UiEvent::ToolStart {
            id,
            name,
            summary,
            arguments,
        } => {
            app.status = i18n::fill(app.lang, Key::StatusRunningTool, &[("name", &name)]);
            app.transcript.start_tool(id, name, summary, arguments);
        }
        UiEvent::ToolEnd {
            id,
            output,
            is_error,
            duration_ms,
        } => {
            app.transcript
                .finish_tool(&id, output, is_error, duration_ms);
            app.status = i18n::text(app.lang, Key::StatusProcessing).into();
        }
        UiEvent::Note(text) => app.push(EntryKind::Note(text)),
        UiEvent::Info(text) => app.push(EntryKind::Info(text)),
        UiEvent::PermissionRequest {
            name,
            arguments,
            respond,
        } => {
            app.status = i18n::text(app.lang, Key::StatusAwaitingApproval).into();
            app.permission = Some(PermissionPrompt::new(name, arguments, respond));
        }
        UiEvent::Done => queue::completed(app),
        UiEvent::Cancelled => {
            app.transcript.stop_tools(
                ToolState::Cancelled,
                i18n::text(app.lang, Key::NoteToolInterrupted),
            );
            app.finish();
            app.push(EntryKind::Note(
                i18n::text(app.lang, Key::InfoCancelled).into(),
            ));
            queue::cancelled(app);
        }
        UiEvent::DraftImages(images) => {
            app.images.restore(&mut app.input, images);
            sync_draft(app);
        }
        UiEvent::Draft(draft) => {
            app.images.clear();
            app.pastes = Default::default();
            app.clipboard_pending = None;
            controls::close_panel(app);
            app.input = input::editor(&draft, app.lang);
            app.menu_dismissed = true;
            app.hint = Some(if app.lang == Lang::Zh { "已切换会话树位置；输入问题继续，其他分支保留。文件更改不会回滚。" } else { "Session tree position changed. Submit to continue; other branches preserved. File changes are not reverted." }.into());
        }
        UiEvent::Sessions(items) => {
            app.sessions = items;
            if let Some(Panel::Sessions { selected, loading }) = &mut app.panel {
                *selected = 0;
                *loading = false;
            }
        }
        UiEvent::SessionRestored { id, records } => {
            app.queue = queue::Queue::default();
            let text = app.images.text(&app.input.lines().join("\n"), &app.pastes);
            app.input = input::editor(&text, app.lang);
            app.images.clear();
            app.pastes = Default::default();
            app.clipboard_pending = None;
            app.graph = Default::default();
            app.transcript.restore(records);
            app.context_used = None;
            app.token_usage = None;
            controls::close_panel(app);
            app.restarting = false;
            app.finish();
            app.last_elapsed = None;
            app.hint = None;
            app.push(EntryKind::Info(i18n::fill(
                app.lang,
                Key::InfoSessionRestored,
                &[("id", &id)],
            )));
        }
        UiEvent::WorkRestored(trace) => {
            use crate::agent::work::Trace;
            app.transcript.reset();
            for item in trace {
                match item {
                    Trace::User(text) => app.push(EntryKind::User(text)),
                    Trace::RewindText(n) => app.transcript.rewind_text(n),
                    Trace::Text(text) => app.transcript.append_text(text),
                    Trace::ToolStart {
                        id,
                        name,
                        summary,
                        arguments,
                    } => app.transcript.start_tool(id, name, summary, arguments),
                    Trace::ToolEnd {
                        id,
                        output,
                        is_error,
                        duration_ms,
                    } => app
                        .transcript
                        .finish_tool(&id, output, is_error, duration_ms),
                    Trace::Todos(items) => app.transcript.set_todos(
                        items
                            .iter()
                            .map(crate::agent::event::TodoView::from)
                            .collect(),
                    ),
                    Trace::Note(text) => app.push(EntryKind::Note(text)),
                }
            }
            app.transcript.stop_tools(
                ToolState::Cancelled,
                i18n::text(app.lang, Key::NoteToolInterrupted),
            );
            app.finish();
        }
        UiEvent::SessionRestoreFailed(error) => {
            app.restarting = false;
            app.finish();
            controls::close_panel(app);
            app.push(EntryKind::Error(error));
        }
        UiEvent::SessionReset => {
            app.queue = queue::Queue::default();
            let text = app.images.text(&app.input.lines().join("\n"), &app.pastes);
            app.input = input::editor(&text, app.lang);
            app.images.clear();
            app.pastes = Default::default();
            app.clipboard_pending = None;
            app.graph = Default::default();
            app.transcript.reset();
            app.context_used = None;
            app.token_usage = None;
            controls::close_panel(app);
            app.restarting = false;
            app.finish();
            app.last_elapsed = None;
            app.hint = None;
            app.push(EntryKind::Info(
                i18n::text(app.lang, Key::InfoNewSession).into(),
            ));
        }
        UiEvent::Error(err) => {
            app.pending_permission_mode = None;
            app.transcript.stop_tools(ToolState::Failed, &err);
            app.permission = None;
            app.push(EntryKind::Error(err));
        }
    }
}

fn sync_draft(app: &mut App) {
    app.pastes.sync(&app.input);
    app.images.sync(&app.input, &app.pastes);
    if let Some(side) = &mut app.btw {
        side.app.pastes.sync(&side.app.input);
        side.app.images.sync(&side.app.input, &side.app.pastes);
    }
}

fn handle_paste(app: &mut App, pasted: &str) {
    handle_paste_inner(app, pasted);
    sync_draft(app);
}

fn handle_paste_inner(app: &mut App, pasted: &str) {
    if let Some(form) = &mut app.login_form {
        form.handle(Event::Paste(pasted.into()));
        return;
    }
    if let Some(side) = &mut app.btw {
        handle_paste(&mut side.app, pasted);
        return;
    }
    if app.permission.is_some() {
        return;
    }
    if app.panel.is_none() && app.extension_ui.active() {
        app.extension_ui.paste(pasted);
        return;
    }
    if app.transcript.detailed() {
        return;
    }
    match &mut app.panel {
        Some(Panel::History { query, selected }) => {
            query.push_str(&text::clean_paste(pasted).replace('\n', " "));
            *selected = 0;
        }
        None => {
            paste_text(app, pasted);
        }
        _ => {}
    }
}

fn paste_text(app: &mut App, text: &str) {
    app.pastes.insert(&mut app.input, text::clean_paste(text));
    app.history.reset_navigation();
    app.menu_dismissed = true;
    app.hint = None;
}

fn handle_key(app: &mut App, key: KeyEvent) {
    sync_draft(app);
    handle_key_inner(app, key);
    sync_draft(app);
}

fn handle_key_inner(app: &mut App, key: KeyEvent) {
    if let Some(form) = &mut app.login_form {
        match form.handle(Event::Key(key)) {
            setup::Action::Continue => {}
            setup::Action::Cancel => {
                app.login_form = None;
            }
            setup::Action::Save => {
                let values = form.values();
                let result = crate::config::koala_dir()
                    .map(|dir| dir.join("config.toml"))
                    .map_err(anyhow::Error::from)
                    .and_then(|path| {
                        crate::setup::save_login(
                            &path, &values[0], &values[1], &values[2], &values[3],
                        )
                    });
                match result {
                    Ok(()) => {
                        let mut llm = app.llm_config.clone();
                        let changed = llm.provider != values[0] || llm.base_url != values[1];
                        llm.provider = values[0].clone();
                        llm.base_url = values[1].clone();
                        llm.api_key = values[2].clone();
                        llm.model = values[3].clone();
                        if changed {
                            llm.models.clear();
                            llm.headers.clear();
                            llm.reasoning_efforts.clear();
                            llm.reasoning_effort = None;
                            llm.context_window = None;
                        }
                        app.llm_config = llm.clone();
                        app.session.send(SessionCommand::ConfigureLlm(llm));
                        app.login_form = None;
                    }
                    Err(_) => {
                        app.hint = Some(i18n::text(app.lang, Key::NoteLoginSaveFailed).into());
                        app.login_form = None;
                    }
                }
            }
        }
        return;
    }
    if mouse::handle_key(app, key) {
        return;
    }
    if let Some(side) = &mut app.btw {
        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('d')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && side.app.input.is_empty()
                && side.app.images.is_empty()
                && side.app.clipboard_pending.is_none())
        {
            app.btw.take();
        } else {
            handle_key(&mut side.app, key);
        }
        return;
    }
    if !app.temporary && key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::ALT)
    {
        btw::open(app, "");
        return;
    }
    let global = key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c' | 'd'));
    if !global && app.permission.is_none() && app.panel.is_none() && app.extension_ui.active() {
        if let Some(action) = app.extension_ui.key(key) {
            app.session.send(SessionCommand::ExtensionUi(action));
        }
        return;
    }
    if global && app.extension_ui.active() && key.code == KeyCode::Char('c') {
        app.extension_ui.close();
        if app.busy {
            app.cancel();
        } else {
            app.session.send(SessionCommand::Cancel);
        }
        return;
    }
    if controls::handle_key(app, key) {
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('o') if app.permission.is_none() => {
                app.toggle_details();
                return;
            }
            KeyCode::Char('c') => {
                if app.busy {
                    app.cancel();
                } else {
                    // UI mount/callback work can exist without an active model turn.
                    app.session.send(SessionCommand::Cancel);
                    app.input = new_input(app.lang);
                    app.images.clear();
                    app.pastes = Default::default();
                    app.clipboard_pending = None;
                    app.history.reset_navigation();
                }
                return;
            }
            KeyCode::Char('d')
                if app.input.is_empty()
                    && app.images.is_empty()
                    && app.clipboard_pending.is_none()
                    && app.permission.is_none() =>
            {
                app.quit = true;
                return;
            }
            _ => {}
        }
    }
    if let Some(prompt) = app.permission.as_mut() {
        let decision = match key.code {
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                prompt.allow = !prompt.allow;
                None
            }
            KeyCode::PageUp => {
                prompt.scroll = prompt.scroll.saturating_sub(prompt.page_step());
                None
            }
            KeyCode::PageDown => {
                prompt.scroll = prompt.scroll.saturating_add(prompt.page_step());
                None
            }
            KeyCode::Enter => Some(prompt.allow),
            KeyCode::Char('y' | 'Y') => Some(true),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(false),
            _ => None,
        };
        if let Some(allow) = decision {
            let prompt = app.permission.take().unwrap();
            let _ = prompt.respond.send(allow);
            app.status = i18n::text(app.lang, Key::StatusContinuing).into();
            app.push(EntryKind::Note(
                i18n::text(
                    app.lang,
                    if allow {
                        Key::InfoAllowedOnce
                    } else {
                        Key::InfoDeniedOnce
                    },
                )
                .into(),
            ));
        }
        return;
    }
    if app.transcript.detailed() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => app.toggle_details(),
            KeyCode::PageUp | KeyCode::Up => app
                .transcript
                .scroll(Scroll::Up(if key.code == KeyCode::Up { 1 } else { 10 })),
            KeyCode::PageDown | KeyCode::Down => app
                .transcript
                .scroll(Scroll::Down(if key.code == KeyCode::Down { 1 } else { 10 })),
            KeyCode::Home => app.transcript.scroll(Scroll::Start),
            KeyCode::End => app.transcript.scroll(Scroll::End),
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            clipboard::start(app)
        }
        KeyCode::Esc => app.cancel(),
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SUPER) => {
            submit_with_priority(app, true);
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.input.insert_newline();
        }
        KeyCode::Enter
            if app.input.lines()[app.input.cursor().0].ends_with('\\')
                && app.input.cursor().1
                    == app.input.lines()[app.input.cursor().0].chars().count() =>
        {
            app.input.delete_char();
            app.input.insert_newline();
        }
        KeyCode::Enter => submit(app),
        KeyCode::PageUp => app.transcript.scroll(Scroll::Up(10)),
        KeyCode::PageDown => app.transcript.scroll(Scroll::Down(10)),
        KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.transcript.scroll(Scroll::End)
        }
        _ => {
            app.hint = None;
            let before = app.input.lines().to_vec();
            if key.modifiers.is_empty() && matches!(key.code, KeyCode::Backspace | KeyCode::Delete)
            {
                app.pastes
                    .select_for_delete(&mut app.input, key.code == KeyCode::Backspace);
                app.images.select_for_delete(
                    &mut app.input,
                    key.code == KeyCode::Backspace,
                    &app.pastes,
                );
            }
            app.input.input(key);
            if app.input.lines() != before {
                app.history.reset_navigation();
                app.menu_selected = 0;
                app.menu_dismissed = false;
            }
        }
    }
}

fn consume_input(app: &mut App, text: &str) -> pastes::Pastes {
    if let Err(e) = app.history.record(&app.images.text(text, &app.pastes)) {
        app.push(EntryKind::Note(i18n::fill(
            app.lang,
            Key::NoteHistorySaveFailed,
            &[("e", &e.to_string())],
        )));
    }
    app.input = new_input(app.lang);
    app.menu_selected = 0;
    app.menu_dismissed = false;
    std::mem::take(&mut app.pastes)
}

fn submit(app: &mut App) {
    submit_with_priority(app, false);
}

fn submit_with_priority(app: &mut App, immediate: bool) {
    app.images.sync(&app.input, &app.pastes);
    let raw = app.input.lines().join("\n");
    let text = raw.trim();
    // A leading slash pasted as part of a folded code block is ordinary content.
    let command = text
        .strip_prefix('/')
        .filter(|_| !app.pastes.contains(raw.len() - raw.trim_start().len()));
    if app.clipboard_pending.is_some() {
        app.hint = Some(i18n::text(app.lang, Key::ClipboardLoading).into());
        return;
    }
    if text.is_empty() && app.images.is_empty() {
        return;
    }
    if !app.temporary
        && !app.restarting
        && command.is_some()
        && text.split_whitespace().next() == Some("/btw")
    {
        let mut pastes = std::mem::take(&mut app.pastes);
        let question = pastes.strip_prefix(&raw, raw.len() - raw.trim_start().len() + "/btw".len());
        app.input = new_input(app.lang);
        app.menu_selected = 0;
        app.menu_dismissed = false;
        let images = std::mem::take(&mut app.images);
        btw::open(app, "");
        if let Some(side) = &mut app.btw {
            side.app.images = images;
            side.app.pastes = pastes;
            if !question.is_empty() || !side.app.images.is_empty() {
                btw::submit(&mut side.app, question);
            }
        }
        return;
    }
    if app.temporary {
        btw::submit(app, raw);
        return;
    }
    if matches!(command, Some("quit" | "q")) {
        consume_input(app, &raw);
        app.quit = true;
        return;
    }
    if command == Some("new") && !app.restarting {
        app.queue = queue::Queue::default();
        consume_input(app, &raw);
        app.restarting = true;
        app.start(i18n::text(app.lang, Key::StatusNewSession));
        app.session.send(SessionCommand::NewSession);
        return;
    }
    // Live settings and panels also work during an active turn.
    if let Some(cmd) = command {
        let live = matches!(
            cmd,
            "help" | "tasks" | "todos" | "tree" | "extensions" | "lang" | "permissions" | "theme"
        ) || ["lang ", "permissions ", "theme "]
            .iter()
            .any(|prefix| cmd.starts_with(prefix));
        if !live && (app.restarting || app.busy) {
            app.hint = Some(i18n::text(app.lang, Key::NoteBusyDraftKept).into());
        } else if handle_command(app, cmd) {
            consume_input(app, &raw);
        }
        return;
    }
    if app.restarting {
        app.hint = Some(i18n::text(app.lang, Key::NoteBusyDraftKept).into());
        return;
    }
    let pastes = consume_input(app, &raw);
    let text = if pastes.is_empty() {
        text.to_owned()
    } else {
        raw
    };
    queue::submit(app, text, pastes, immediate);
}

fn send_draft(
    app: &mut App,
    text: String,
    mut attachments: attachments::DraftImages,
    pastes: &pastes::Pastes,
) {
    let (text, images) = attachments.take_message(&text, pastes);
    app.push(EntryKind::User(
        crate::llm::Message::user_with_images(&text, images.clone()).display_content(),
    ));
    app.start(i18n::text(app.lang, Key::StatusGenerating));
    app.session.send(if images.is_empty() {
        SessionCommand::Submit(text)
    } else {
        SessionCommand::SubmitWithImages { text, images }
    });
}

fn handle_command(app: &mut App, cmd: &str) -> bool {
    let mut words = cmd.split_whitespace();
    let command = words.next();
    if command == Some("login") {
        if words.next().is_some() {
            app.hint = Some(i18n::text(app.lang, Key::UsageLogin).into());
            return false;
        }
        if [
            "KOALA_PROVIDER",
            "KOALA_BASE_URL",
            "KOALA_API_KEY",
            "KOALA_MODEL",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        {
            app.push(EntryKind::Note(
                i18n::text(app.lang, Key::NoteLoginEnv).into(),
            ));
            return true;
        }
        let cfg = Config {
            llm: app.llm_config.clone(),
            lang: app.lang,
            ..Config::default()
        };
        app.panel = None;
        app.login_form = Some(setup::Form::new(&cfg, [false; 4]));
        return true;
    }
    if command == Some("mcp") {
        let args: Vec<_> = words.collect();
        let reconnect = match args.as_slice() {
            [] => None,
            ["reconnect", server] => Some((*server).to_string()),
            _ => {
                app.hint = Some("/mcp [reconnect SERVER]".into());
                return false;
            }
        };
        app.session.send(SessionCommand::Mcp { reconnect });
        return true;
    }
    if command == Some("extensions") {
        let args: Vec<_> = words.collect();
        if let ["enable", name] = args.as_slice() {
            app.session
                .send(SessionCommand::EnableExtension((*name).to_owned()));
            return true;
        }
        if !args.is_empty() {
            app.hint = Some("/extensions [enable NAME]".into());
            return false;
        }
        controls::close_panel(app);
        app.extension_ui.open();
        return true;
    }
    if command == Some("memory") {
        let args: Vec<_> = words.collect();
        let control = match args.as_slice() {
            [] | ["show"] => None,
            ["read", "on"] => Some(crate::agent::event::MemoryControl::Read(true)),
            ["read", "off"] => Some(crate::agent::event::MemoryControl::Read(false)),
            ["write", "on"] => Some(crate::agent::event::MemoryControl::Write(true)),
            ["write", "off"] => Some(crate::agent::event::MemoryControl::Write(false)),
            _ => {
                app.hint = Some(i18n::text(app.lang, Key::UsageMemory).into());
                return false;
            }
        };
        app.session.send(SessionCommand::Memory { control });
        return true;
    }
    if command == Some("theme") {
        let value = words.next();
        if words.next().is_some() || value.is_some_and(|v| Theme::parse(v).is_none()) {
            app.hint = Some(i18n::text(app.lang, Key::UsageTheme).into());
            return false;
        }
        if value.is_none() {
            controls::close_panel(app);
            app.panel = Some(Panel::Theme {
                selected: Theme::ALL
                    .iter()
                    .position(|theme| *theme == app.theme)
                    .unwrap_or(0),
            });
            return true;
        }
        if let Some(value) = value.and_then(Theme::parse) {
            app.theme = value;
            if let Some(path) = &app.theme_path
                && let Err(e) = crate::config::save_theme(path, value)
            {
                app.push(EntryKind::Note(i18n::fill(
                    app.lang,
                    Key::NoteThemeSaveFailed,
                    &[("e", &e.to_string())],
                )));
            }
        }
        app.push(EntryKind::Info(i18n::fill(
            app.lang,
            Key::InfoThemeSet,
            &[("theme", app.theme.code())],
        )));
        return true;
    }
    if command == Some("permissions") {
        let value = words.next();
        if words.next().is_some() || value.is_some_and(|v| PermissionMode::parse(v).is_none()) {
            app.hint = Some(i18n::text(app.lang, Key::UsagePermissions).into());
            return false;
        }
        if let Some(mode) = value.and_then(PermissionMode::parse) {
            app.session.send(SessionCommand::SetPermissionMode(mode));
        } else {
            let selected = PermissionMode::ALL
                .iter()
                .position(|m| *m == app.permission_mode)
                .unwrap_or(0);
            app.panel = Some(Panel::Permissions { selected });
        }
        return true;
    }
    if command == Some("model") {
        let name = words.next();
        if words.next().is_some() {
            app.hint = Some(i18n::text(app.lang, Key::UsageModel).into());
            return false;
        }
        if let Some(name) = name {
            app.session.send(SessionCommand::SelectModel(name.into()));
        } else if app.models.is_empty() {
            app.push(EntryKind::Note(
                i18n::text(app.lang, Key::NoteNoModels).into(),
            ));
        } else {
            if app.llm_config.provider != "openai_compatible" {
                app.session.send(SessionCommand::RefreshModels);
            }
            let selected = app.models.iter().position(|m| m == &app.model).unwrap_or(0);
            app.panel = Some(Panel::Model { selected });
        }
        return true;
    }
    if command == Some("effort") {
        let value = words.next().map(str::to_owned);
        if words.next().is_some() {
            app.hint = Some(i18n::text(app.lang, Key::UsageEffort).into());
            return false;
        }
        if let Some(value) = value {
            app.session.send(SessionCommand::SetReasoningEffort(value));
        } else if app.reasoning_efforts.is_empty() {
            app.push(EntryKind::Note(
                i18n::text(app.lang, Key::NoteNoReasoningEfforts).into(),
            ));
        } else {
            let selected = app
                .reasoning_efforts
                .iter()
                .position(|v| Some(v) == app.reasoning_effort.as_ref())
                .unwrap_or(0);
            app.panel = Some(Panel::Effort { selected });
        }
        return true;
    }
    if command == Some("lang") {
        let value = words.next();
        if words.next().is_some() {
            app.hint = Some(i18n::text(app.lang, Key::UsageLang).into());
            return false;
        }
        let lang = match value {
            None => app.lang.toggled(),
            Some(value) => match Lang::parse(value) {
                Some(lang) => lang,
                None => {
                    app.hint = Some(i18n::text(app.lang, Key::UsageLang).into());
                    return false;
                }
            },
        };
        app.set_lang(lang);
        // The agent renders its system prompt in the same language.
        app.session.send(SessionCommand::SetLang(lang));
        if let Some(path) = &app.language_path
            && let Err(e) = crate::config::save_language(path, lang)
        {
            app.push(EntryKind::Note(i18n::fill(
                lang,
                Key::NoteLanguageSaveFailed,
                &[("e", &e.to_string())],
            )));
        }
        app.push(EntryKind::Info(i18n::fill(
            lang,
            Key::InfoLanguageSet,
            &[("label", lang.label())],
        )));
        return true;
    }
    match cmd {
        "plan" => controls::toggle_mode(app),
        "help" => app.panel = Some(Panel::Help { scroll: 0 }),
        "todos" => app.panel = Some(Panel::Todos { scroll: 0 }),
        "tree" => {
            controls::close_panel(app);
            app.panel = Some(Panel::Graph(Box::default()));
            app.session.send(SessionCommand::ShowGraph);
        }
        "tasks" => controls::open_tasks(app),
        "sessions" => {
            app.sessions.clear();
            app.panel = Some(Panel::Sessions {
                selected: 0,
                loading: true,
            });
            app.session.send(SessionCommand::ShowSessions);
        }
        "skills" => app.session.send(SessionCommand::ShowSkills),
        "compact" => {
            app.start(i18n::text(app.lang, Key::StatusCompacting));
            app.session.send(SessionCommand::Compact);
        }
        _ => {
            app.hint = Some(i18n::fill(
                app.lang,
                Key::NoteUnknownCommand,
                &[("cmd", cmd)],
            ));
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod extension_integration_tests;

#[cfg(test)]
mod image_tests;

#[cfg(test)]
mod image_marker_tests;
