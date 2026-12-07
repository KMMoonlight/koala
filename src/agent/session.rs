use super::Agent;
use super::event::{EventSender, SessionCommand, UiEvent};
use crate::i18n::{self, Key, Lang};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

/// Frontends drive the agent exclusively through commands and events.
pub struct SessionHandle {
    tx: mpsc::UnboundedSender<SessionCommand>,
}

impl SessionHandle {
    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.tx.send(cmd);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub fn open_btw(&self) -> (Self, mpsc::UnboundedReceiver<UiEvent>) {
        let (tx, commands) = mpsc::unbounded_channel();
        let (events, rx) = mpsc::unbounded_channel();
        self.send(SessionCommand::OpenBtw { commands, events });
        (Self { tx }, rx)
    }

    #[cfg(test)]
    pub(crate) fn test_channel() -> (Self, mpsc::UnboundedReceiver<SessionCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }
}

/// Only one foreground operation owns the agent. Control commands never wait
/// for its mutex: cancellation first drops and joins the operation. Each new
/// session gets a fresh event channel so old background output cannot leak in.
pub fn spawn(agent: Agent) -> (SessionHandle, mpsc::UnboundedReceiver<UiEvent>) {
    spawn_inner(agent, false)
}
pub fn spawn_tui(agent: Agent) -> (SessionHandle, mpsc::UnboundedReceiver<UiEvent>) {
    spawn_inner(agent, true)
}
fn spawn_inner(agent: Agent, has_ui: bool) -> (SessionHandle, mpsc::UnboundedReceiver<UiEvent>) {
    let ui_session = agent.transcript.id().to_owned();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mut work_tx, mut work_rx) = mpsc::unbounded_channel();
    let background = agent.background.clone();
    let mut current_background = background.clone();
    // Shared language cell, cloned out before the agent goes behind its mutex:
    // /lang neither waits for a running turn nor blocks cancellation.
    let shared = agent.shared.clone();
    let mut background_count = background.subscribe_count();
    for warning in &agent.startup_warnings {
        let _ = ev_tx.send(UiEvent::Note(warning.clone()));
    }
    let _ = ev_tx.send(UiEvent::PlanMode(agent.plan_mode()));
    let _ = ev_tx.send(agent.model_settings());
    let _ = ev_tx.send(UiEvent::PermissionMode(agent.shared.permissions.mode()));
    let _ = ev_tx.send(UiEvent::BackgroundCount(*background_count.borrow()));
    let mut snapshot = agent.history.clone();
    let agent = Arc::new(Mutex::new(agent));
    tokio::spawn(async move {
        let mut ui_host = has_ui.then(|| {
            super::extension_ui::Host::start(
                ui_session,
                shared.extensions.ui_extensions(),
                ev_tx.clone(),
            )
        });
        let mut active: Option<JoinHandle<()>> = None;
        let mut progress = String::new();
        let mut watch_tasks = false;
        let mut asides = tokio::task::JoinSet::new();
        loop {
            for warning in shared.extensions.take_warnings() {
                let _ = ev_tx.send(if warning.suspended {
                    UiEvent::Error(warning.message)
                } else {
                    UiEvent::Note(warning.message)
                });
            }
            tokio::select! {
                // Complete and drain an old operation before accepting another.
                biased;
                result = async { active.as_mut().unwrap().await }, if active.is_some() => {
                    active = None;
                    drain(&mut work_rx, &ev_tx, &mut progress, shared.lang.get());
                    // A failed turn also leaves a pending input. Preserve its
                    // visible progress before another operation can begin.
                    if let Err(e) = agent.lock().await.record_interruption(&progress) {
                        let _ = ev_tx.send(UiEvent::Error(e.to_string()));
                    }
                    if let Err(e) = result {
                        let _ = ev_tx.send(UiEvent::Error(format!("operation failed: {e}")));
                    }
                    let _ = ev_tx.send(UiEvent::Done);
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        stop(&mut active, &agent, &mut work_rx, &ev_tx, &mut progress, shared.lang.get()).await;
                        break;
                    };
                    let (cmd, images) = match cmd {
                        SessionCommand::SubmitWithImages { text, images } => (SessionCommand::Submit(text), images),
                        other => (other, Vec::new()),
                    };
                    match cmd {
                        SessionCommand::ExtensionUi(action) => {
                            if let Some(host) = &ui_host { host.action(action); }
                        }
                        SessionCommand::OpenBtw { commands, events } => {
                            // The foreground task may be scheduled but not yet holding
                            // the mutex. Its saved snapshot already includes its input.
                            let history = if active.is_some() {
                                snapshot.clone()
                            } else {
                                agent.lock().await.history.clone()
                            };
                            asides.spawn(super::btw::run(shared.clone(), history, commands, events));
                        }
                        SessionCommand::SetPermissionMode(mode) => {
                            // Save before applying, without waiting for a running turn's mutex.
                            if let Some(journal) = &current_background.journal
                                && let Err(error) = journal.permission_mode(mode)
                            {
                                let _ = ev_tx.send(UiEvent::Error(error.to_string()));
                                continue;
                            }
                            shared.permissions.set_mode(mode);
                            let lang = shared.lang.get();
                            let _ = ev_tx.send(UiEvent::PermissionMode(mode));
                            let _ = ev_tx.send(UiEvent::Info(i18n::fill(
                                lang,
                                Key::InfoPermissionSwitched,
                                &[
                                    ("mode", mode.label()),
                                    ("description", mode.description(lang)),
                                ],
                            )));
                        }
                        SessionCommand::SetLang(value) => shared.lang.set(value),
                        SessionCommand::Cancel => {
                            if let Some(host) = &ui_host { host.cancel().await; }
                            stop(&mut active, &agent, &mut work_rx, &ev_tx, &mut progress, shared.lang.get()).await;
                            // A completion may win the select before this command.
                            // Always acknowledge so the composer can submit its next turn.
                            let _ = ev_tx.send(UiEvent::Cancelled);
                        }
                        SessionCommand::Shutdown => {
                            stop(&mut active, &agent, &mut work_rx, &ev_tx, &mut progress, shared.lang.get()).await;
                            break;
                        }
                        SessionCommand::NewSession => {
                            stop(&mut active, &agent, &mut work_rx, &ev_tx, &mut progress, shared.lang.get()).await;
                            {
                                let mut guard = agent.lock().await;
                                guard.new_session();
                                current_background = guard.background.clone();
                            }
                            (work_tx, work_rx) = mpsc::unbounded_channel();
                            progress.clear();
                            restart_ui(&mut ui_host, &shared, agent.lock().await.transcript.id().to_owned(), &ev_tx).await;
                            let _ = ev_tx.send(UiEvent::SessionReset);
                            let _ = ev_tx.send(UiEvent::PlanMode(agent.lock().await.plan_mode()));
                        }
                        SessionCommand::Submit(text) if active.is_none() => {
                            snapshot = agent.lock().await.history.clone();
                            snapshot.push(crate::llm::Message::user_with_images(&text, images.clone()));
                            progress.clear();
                            let ui_context = ui_host.as_ref().map(|h| h.context()).unwrap_or_default();
                            let agent = agent.clone();
                            let events = work_tx.clone();
                            active = Some(tokio::spawn(async move {
                                let mut guard = agent.lock().await;
                                if let Err(e) = crate::extensions::ui::scope(ui_context, guard.run_turn_with_images(&text, images, events.clone())).await {
                                    let _ = events.send(UiEvent::Error(e.to_string()));
                                }
                            }));
                        }
                        SessionCommand::Compact if active.is_none() => {
                            snapshot = agent.lock().await.history.clone();
                            progress.clear();
                            let ui_context = ui_host.as_ref().map(|h| h.context()).unwrap_or_default();
                            let agent = agent.clone();
                            let events = work_tx.clone();
                            // Read the language before the closure takes the
                            // shared state by value.
                            let lang = shared.lang.get();
                            active = Some(tokio::spawn(async move {
                                let _ = events.send(UiEvent::Status(
                                    i18n::text(lang, Key::StatusCompacting).into(),
                                ));
                                let ev = match crate::extensions::ui::scope(ui_context, agent.lock().await.compact_now()).await {
                                    Ok(true) => {
                                        let _ = events.send(UiEvent::ContextUsage(None));
                                        UiEvent::Note(i18n::text(lang, Key::InfoContextCompacted).into())
                                    },
                                    Ok(false) => UiEvent::Note(
                                        i18n::text(lang, Key::InfoNothingToCompact).into(),
                                    ),
                                    Err(e) => UiEvent::Error(e.to_string()),
                                };
                                let _ = events.send(ev);
                            }));
                        }
                        SessionCommand::ShowGraph => {
                            let graph = current_background.journal.as_ref().map(|j| j.graph_snapshot()).unwrap_or_default();
                            let _ = ev_tx.send(UiEvent::Graph(graph));
                        }
                        SessionCommand::ShowTasks => {
                            watch_tasks = true;
                            let _ = ev_tx.send(UiEvent::Tasks(background.list()));
                        }
                        SessionCommand::HideTasks => watch_tasks = false,
                        SessionCommand::StopTask(id) => {
                            let stopped = background.stop(id).await;
                            if !stopped {
                                let lang = shared.lang.get();
                                let _ = ev_tx.send(UiEvent::Note(i18n::fill(
                                    lang,
                                    Key::NoteTaskNotStoppable,
                                    &[("id", &id.to_string())],
                                )));
                            }
                            let _ = ev_tx.send(UiEvent::Tasks(background.list()));
                        }
                        SessionCommand::RestoreSession(_) if active.is_some() => {
                            let lang = shared.lang.get();
                            let _ = ev_tx.send(UiEvent::SessionRestoreFailed(
                                i18n::text(lang, Key::NoteBusyInterruptFirst).into(),
                            ));
                        }
                        _ if active.is_some() => {
                            let lang = shared.lang.get();
                            let _ = ev_tx.send(UiEvent::Note(
                                i18n::text(lang, Key::NoteBusyInterruptFirst).into(),
                            ));
                        }
                        cmd @ (SessionCommand::BranchBeforeTurn(_) | SessionCommand::ContinueAfterTurn(_)) => {
                            let (id, after) = match cmd {
                                SessionCommand::BranchBeforeTurn(id) => (id, false),
                                SessionCommand::ContinueAfterTurn(id) => (id, true),
                                _ => unreachable!(),
                            };
                            let mut guard = agent.lock().await;
                            match guard.navigate_turn(&id, after) {
                                Ok(draft) => {
                                    current_background = guard.background.clone();
                                    (work_tx, work_rx) = mpsc::unbounded_channel();
                                    progress.clear();
                                    restart_ui(&mut ui_host, &shared, guard.transcript.id().to_owned(), &ev_tx).await;
                                    let _ = ev_tx.send(UiEvent::SessionReset);
                                    if let Some(journal) = &guard.background.journal
                                        && let Ok(Some(saved)) = journal.load()
                                    {
                                        let _ = ev_tx.send(UiEvent::WorkRestored(saved.trace));
                                    }
                                    let _ = ev_tx.send(UiEvent::Todos(guard.todos.items.iter().map(super::event::TodoView::from).collect()));
                                    let _ = ev_tx.send(UiEvent::Tasks(background.list()));
                                    let images = if after { Vec::new() } else {
                                        guard.background.journal.as_ref().and_then(|j| j.graph_snapshot().get(&id).map(|n| n.data["images"].clone()))
                                            .and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
                                    };
                                    let _ = ev_tx.send(UiEvent::Draft(draft));
                                    let _ = ev_tx.send(UiEvent::DraftImages(images));
                                }
                                Err(error) => { let _ = ev_tx.send(UiEvent::Error(error)); }
                            }
                        }
                        SessionCommand::Memory { control } => {
                            let guard = agent.lock().await;
                            match control {
                                Some(super::event::MemoryControl::Read(enabled)) => guard.agent_memory.set_read_enabled(enabled),
                                Some(super::event::MemoryControl::Write(enabled)) => guard.agent_memory.set_write_enabled(enabled),
                                None => {},
                            }
                            let memory = &guard.agent_memory;
                            let result = memory.content().map(|index| format!("{}\n{}\n{index}",
                                i18n::text(shared.lang.get(), Key::MemoryIndex), memory.status()));
                            let _ = ev_tx.send(match result {
                                Ok(text) => UiEvent::Info(text), Err(e) => UiEvent::Error(e.to_string())
                            });
                        }
                        SessionCommand::ShowSessions => {
                            match agent.lock().await.list_sessions() {
                                Ok(items) => { let _ = ev_tx.send(UiEvent::Sessions(items)); }
                                Err(error) => {
                                    let _ = ev_tx.send(UiEvent::Sessions(Vec::new()));
                                    let _ = ev_tx.send(UiEvent::Note(error));
                                }
                            }
                        }
                        SessionCommand::RestoreSession(id) => {
                            let restored = agent.lock().await.restore_session(&id);
                            match restored {
                                Ok(records) => {
                                    (work_tx, work_rx) = mpsc::unbounded_channel();
                                    progress.clear();
                                    watch_tasks = false;
                                    restart_ui(&mut ui_host, &shared, id.clone(), &ev_tx).await;
                                    let _ = ev_tx.send(UiEvent::SessionRestored { id, records });
                                    let guard = agent.lock().await;
                                    current_background = guard.background.clone();
                                    if let Some(journal) = &guard.background.journal {
                                        match journal.load() {
                                            Ok(Some(saved)) if !saved.trace.is_empty() => { let _ = ev_tx.send(UiEvent::WorkRestored(saved.trace)); }
                                            Ok(Some(_)) => {}
                                            Ok(None) => {}
                                            Err(error) => { let _ = ev_tx.send(UiEvent::Error(error)); }
                                        }
                                    }
                                    for text in current_background.take_notifications() { let _ = ev_tx.send(UiEvent::Note(text)); }
                                    let _ = ev_tx.send(UiEvent::Todos(guard.todos.items.iter().map(super::event::TodoView::from).collect()));
                                    let _ = ev_tx.send(UiEvent::Tasks(background.list()));
                                    let _ = ev_tx.send(UiEvent::BackgroundCount(*background_count.borrow()));
                                    let _ = ev_tx.send(UiEvent::PlanMode(guard.plan_mode()));
                                    let _ = ev_tx.send(UiEvent::PermissionMode(shared.permissions.mode()));
                                }
                                Err(error) => { let _ = ev_tx.send(UiEvent::SessionRestoreFailed(error)); }
                            }
                        }
                        SessionCommand::TogglePlanMode => {
                            match agent.lock().await.toggle_plan_mode() {
                                Ok(on) => { let _ = ev_tx.send(UiEvent::PlanMode(on)); }
                                Err(error) => { let _ = ev_tx.send(UiEvent::Error(error.to_string())); }
                            }
                        }
                        SessionCommand::SelectModel(name) => {
                            let mut agent = agent.lock().await;
                            match agent.select_model(&name) {
                                Ok(()) => {
                                    let _ = ev_tx.send(agent.model_settings());
                                    let lang = agent.lang();
                                    let _ = ev_tx.send(UiEvent::Info(i18n::fill(
                                        lang,
                                        Key::InfoModelSwitched,
                                        &[("name", &name)],
                                    )));
                                }
                                Err(message) => { let _ = ev_tx.send(UiEvent::Note(message)); }
                            }
                        }
                        SessionCommand::RefreshModels => {
                            let mut agent = agent.lock().await;
                            match agent.refresh_models().await {
                                Ok(()) => { let _ = ev_tx.send(agent.model_settings()); }
                                Err(error) => { let lang = agent.lang(); let _ = ev_tx.send(UiEvent::Note(i18n::fill(lang, Key::NoteModelListFailed, &[("error", &error)]))); }
                            }
                        }
                        SessionCommand::ConfigureLlm(cfg) => {
                            let mut agent = agent.lock().await;
                            match agent.configure_llm(&cfg).await {
                                Ok(warning) => {
                                    let _ = ev_tx.send(agent.model_settings());
                                    let lang = agent.lang();
                                    let _ = ev_tx.send(UiEvent::Info(i18n::fill(lang, Key::InfoProviderConfigured, &[("provider", &cfg.provider), ("model", &cfg.model)])));
                                    if let Some(warning) = warning { let _ = ev_tx.send(UiEvent::Note(i18n::fill(lang, Key::NoteModelListFailed, &[("error", &warning)]))); }
                                }
                                Err(error) => { let _ = ev_tx.send(UiEvent::Error(error)); }
                            }
                        }
                        SessionCommand::SetReasoningEffort(value) => {
                            let agent = agent.lock().await;
                            match agent.set_reasoning_effort(&value) {
                                Ok(effort) => {
                                    let _ = ev_tx.send(agent.model_settings());
                                    let lang = agent.lang();
                                    let _ = ev_tx.send(UiEvent::Info(i18n::fill(
                                        lang,
                                        Key::InfoEffortSwitched,
                                        &[("effort", &effort)],
                                    )));
                                }
                                Err(message) => { let _ = ev_tx.send(UiEvent::Note(message)); }
                            }
                        }
                        SessionCommand::EnableExtension(name) => {
                            let result = shared.extensions.enable(&name).map(|_| format!("Enabled {name}"));
                            let _ = ev_tx.send(match result { Ok(s) => UiEvent::Info(s), Err(s) => UiEvent::Error(s) });
                        }
                        SessionCommand::Mcp { reconnect } => {
                            let config = agent.lock().await.mcp.clone();
                            let message = if let Some(name) = reconnect {
                                crate::mcp::reconnect(&config, &shared.extensions, &name).await
                                    .map(|_| format!("MCP {name}: connected"))
                            } else if config.servers.is_empty() { Ok("No configured MCP servers".to_owned()) }
                            else {
                                Ok(config.servers.iter().map(|(n,c)| {
                                    let state = if !c.enabled {"disabled"} else if shared.extensions.connected(&format!("mcp:{n}")) {"connected"} else {"disconnected"};
                                    format!("{n}: {state}")
                                }).collect::<Vec<_>>().join("\n"))
                            };
                            let _ = ev_tx.send(match message { Ok(s) => UiEvent::Info(s), Err(s) => UiEvent::Error(s) });
                        }
                        SessionCommand::ShowSkills => {
                            let text = agent.lock().await.skills().listing();
                            let _ = ev_tx.send(UiEvent::Info(text));
                        }
                        _ => {}
                    }
                }
                Ok(()) = background_count.changed() => {
                    for text in current_background.take_notifications() { let _ = ev_tx.send(UiEvent::Note(text)); }
                    for error in background.take_errors() { let _ = ev_tx.send(UiEvent::Note(error)); }
                    let _ = ev_tx.send(UiEvent::BackgroundCount(*background_count.borrow_and_update()));
                    if watch_tasks { let _ = ev_tx.send(UiEvent::Tasks(background.list())); }
                }
                _ = asides.join_next(), if !asides.is_empty() => {},
                Some(ev) = work_rx.recv() => forward(ev, &ev_tx, &mut progress, shared.lang.get()),
            }
        }
        if let Some(host) = &ui_host {
            host.shutdown().await;
        }
    });
    (SessionHandle { tx: cmd_tx }, ev_rx)
}

async fn restart_ui(
    host: &mut Option<super::extension_ui::Host>,
    shared: &Arc<super::SharedState>,
    session: String,
    events: &EventSender,
) {
    if let Some(old) = host.take() {
        old.shutdown().await;
        let _ = events.send(UiEvent::ExtensionUi(Default::default()));
        *host = Some(super::extension_ui::Host::start(
            session,
            shared.extensions.ui_extensions(),
            events.clone(),
        ));
    }
}

/// `progress` becomes the visible record of an interrupted turn, so it is
/// written in the frontend's language too.
fn forward(ev: UiEvent, events: &EventSender, progress: &mut String, lang: Lang) {
    match &ev {
        UiEvent::Text(text) => progress.push_str(text),
        UiEvent::RewindText(n) => progress.truncate(progress.len().saturating_sub(*n)),
        UiEvent::ToolStart { name, summary, .. } => progress.push_str(&i18n::fill(
            lang,
            Key::ProgressToolCall,
            &[("name", name), ("summary", summary)],
        )),
        UiEvent::ToolEnd { output, .. } => progress.push_str(&i18n::fill(
            lang,
            Key::ProgressToolResult,
            &[("output", &super::tools::result_preview(output))],
        )),
        _ => {}
    }
    let _ = events.send(ev);
}

fn drain(
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    events: &EventSender,
    progress: &mut String,
    lang: Lang,
) {
    while let Ok(ev) = rx.try_recv() {
        forward(ev, events, progress, lang);
    }
}

async fn stop(
    active: &mut Option<JoinHandle<()>>,
    agent: &Arc<Mutex<Agent>>,
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    events: &EventSender,
    progress: &mut String,
    lang: Lang,
) -> bool {
    let Some(task) = active.take() else {
        return false;
    };
    task.abort();
    let _ = task.await;
    drain(rx, events, progress, lang);
    if let Err(e) = agent.lock().await.record_interruption(progress) {
        let _ = events.send(UiEvent::Error(e.to_string()));
    }
    true
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ui_tests;
