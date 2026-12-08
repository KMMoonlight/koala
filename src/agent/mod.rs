pub mod agentmem;
pub mod background;
mod btw;
pub mod compact;
mod digest;
pub mod event;
pub mod extension_ui;
mod file_io;
pub mod graph;
pub mod hooks;
pub mod permissions;
pub mod plan;
pub(crate) mod process;
pub mod prompt;
pub mod react;
pub mod retry;
pub mod session;
pub mod skills;
pub mod subagent;
pub mod tools;
pub mod transcripts;
pub mod work;

use crate::config::{Config, HooksConfig, LlmConfig, ModelConfig};
use crate::i18n::{self, Key, Lang, LangCell};
use crate::llm::{ImageAttachment, ListedModel, LlmClient, LlmError, Message};
use agentmem::AgentMemory;
use background::BackgroundManager;
use event::{EventSender, UiEvent};
use permissions::Permissions;
use plan::TodoList;
use skills::Skills;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;
use tools::ToolContext;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error(
        "request context exceeds configured budget ({used} >= {limit} estimated tokens including response reserve); reduce input, images, extension context, or tools, or check model context_window or agent.compact_threshold (percentage)"
    )]
    ContextBudget { used: usize, limit: usize },
    #[error("extension: {0}")]
    Extension(String),
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error("io error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("server requested Retry-After: {value}; automatic retry limit is 60 seconds")]
    RetryAfterTooLong { value: String },
    #[error("llm.model is not configured")]
    MissingModel,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("invalid model settings: {0}")]
    InvalidModelSettings(String),
    #[error("tool round limit reached ({0}); completed operations were not rolled back")]
    ToolRoundLimit(usize),
}

/// Subsystems shared with tools, sub-agents and background tasks.
pub struct SharedState {
    pub trusted_project: Option<PathBuf>,
    pub llm: LlmClient,
    pub permissions: Permissions,
    pub hooks: HooksConfig,
    pub extensions: crate::extensions::Extensions,
    pub max_tool_rounds: Option<usize>,
    pub max_retries: usize,
    pub login_shell: bool,
    pub compact_threshold: usize,
    pub subagent_max_rounds: Option<usize>,
    pub memory_file: PathBuf,
    /// Interface language, shared with sub-agents and background work.
    pub lang: LangCell,
}

pub struct Agent {
    measured_input: Option<(usize, usize)>,
    startup_warnings: Vec<String>,
    mcp: crate::mcp::McpConfig,
    file_versions: Arc<tools::files::FileVersions>,
    models: Vec<crate::config::ModelConfig>,
    reasoning_efforts: Vec<String>,
    context_window: Option<u64>,
    shared: Arc<SharedState>,
    todos: TodoList,
    agent_memory: AgentMemory,
    skills: Arc<Skills>,
    background: BackgroundManager,
    transcript: transcripts::TranscriptStore,
    history: Vec<Message>,
    plan_mode: bool,
    pending_input: Option<String>,
    pending_images: Vec<ImageAttachment>,
    llm_config: LlmConfig,
    catalog: &'static crate::model_catalog::ModelCatalog,
}

fn default_model<'a>(
    cfg: &LlmConfig,
    models: &'a [ModelConfig],
    online: bool,
) -> Result<&'a ModelConfig, String> {
    let preferred = if online {
        cfg.preferred_model.as_deref().unwrap_or(&cfg.model)
    } else {
        &cfg.model
    };
    models
        .iter()
        .find(|m| m.model == preferred)
        .or_else(|| models.iter().find(|m| m.model == cfg.model))
        .or_else(|| models.first())
        .ok_or_else(|| "no selectable models".into())
}

impl Agent {
    pub async fn new(cfg: &Config) -> Result<Self, AgentError> {
        // Headless callers with an explicit compatible model can send the first
        // request directly. Interactive startup supplies its discovery result.
        let names = if std::env::var_os("KOALA_MODEL").is_none()
            && (cfg.llm.provider != "openai_compatible" || cfg.llm.preferred_model.is_some())
        {
            cfg.llm.discover_models().await.ok()
        } else {
            None
        };
        Self::new_with_models(cfg, names.as_deref()).await
    }

    pub(crate) async fn new_with_models(
        cfg: &Config,
        names: Option<&[ListedModel]>,
    ) -> Result<Self, AgentError> {
        if cfg.llm.model.is_empty() {
            return Err(AgentError::MissingModel);
        }
        if !(1..=100).contains(&cfg.agent.compact_threshold) {
            return Err(AgentError::InvalidModelSettings(
                "agent.compact_threshold must be a percentage from 1 to 100 (default 75); legacy byte budgets are no longer supported".into(),
            ));
        }
        let models = cfg
            .llm
            .available_models(names)
            .map_err(AgentError::InvalidModelSettings)?;
        let selected = default_model(&cfg.llm, &models, names.is_some())
            .map_err(AgentError::InvalidModelSettings)?;
        let llm = LlmClient::with_provider(
            &cfg.llm.provider,
            &cfg.llm.base_url,
            &cfg.llm.api_key,
            &selected.model,
            &cfg.llm.headers,
        )?;
        let catalog = crate::model_catalog::catalog().await;
        let context_window = catalog
            .context_window_for_provider(&cfg.llm.provider, &cfg.llm.base_url, &selected.model)
            .or(selected.context_window.map(|v| v.get()));
        let efforts = &selected.reasoning_efforts;
        llm.set_context_window(context_window);
        llm.set_reasoning_effort(selected.reasoning_effort.clone());
        let mut extensions = crate::extensions::load(
            &cfg.extensions,
            tools::catalog::builtin_names().map(str::to_owned),
        )
        .map_err(AgentError::Extension)?;
        let startup_warnings = crate::mcp::load(&cfg.mcp, &mut extensions).await;
        if cfg.agent.session_dir.ends_with(".koala/session") {
            transcripts::protect_project_sessions(&cfg.agent.session_dir)?;
        }
        let transcript = transcripts::TranscriptStore::new(
            std::env::current_dir()?.join(&cfg.agent.session_dir),
        );
        let background = BackgroundManager::default().for_session(
            work::Journal::new(transcript.path().with_extension("work")),
            Vec::new(),
        );
        let cwd = std::env::current_dir()?.canonicalize()?;
        let project = crate::project_trust::root(&cwd);
        let trusted_project = cfg
            .agent
            .trusted_projects
            .iter()
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| dir.canonicalize().ok())
            .find(|dir| dir == project || dir == &cwd);
        let skills = Arc::new(Skills::load_for_project(trusted_project.as_deref()));
        Ok(Self {
            startup_warnings,
            mcp: cfg.mcp.clone(),
            measured_input: None,
            file_versions: Default::default(),
            reasoning_efforts: efforts.clone(),
            context_window,
            models,
            shared: Arc::new(SharedState {
                trusted_project,
                llm,
                permissions: Permissions::new(&cfg.permissions),
                hooks: cfg.hooks.clone(),
                extensions,
                max_tool_rounds: cfg.agent.max_tool_rounds,
                max_retries: cfg.agent.max_retries,
                login_shell: cfg.agent.login_shell,
                compact_threshold: cfg.agent.compact_threshold,
                lang: LangCell::new(cfg.lang),
                subagent_max_rounds: cfg.agent.subagent_max_rounds,
                memory_file: cfg.agent.memory_file.clone(),
            }),
            agent_memory: AgentMemory::new(
                cfg.agent.memory_file.clone(),
                &std::env::current_dir()?,
                transcript.path().display().to_string(),
                cfg.agent.memory_read,
                cfg.agent.memory_write,
                cfg.agent.memory_index_bytes,
            )?,
            skills,
            todos: TodoList::default(),
            background,
            transcript,
            history: Vec::new(),
            plan_mode: false,
            pending_input: None,
            pending_images: Vec::new(),
            llm_config: cfg.llm.clone(),
            catalog,
        })
    }

    pub fn model_settings(&self) -> UiEvent {
        UiEvent::ModelSettings {
            model: self.shared.llm.model(),
            models: self.models.iter().map(|m| m.model.clone()).collect(),
            reasoning_efforts: self.reasoning_efforts.clone(),
            reasoning_effort: self.shared.llm.reasoning_effort(),
            context_window: self.context_window,
        }
    }

    pub fn select_model(&mut self, name: &str) -> Result<(), String> {
        if self.llm_config.provider != "openai_compatible"
            && crate::setup::valid_model(name)
            && !self.models.iter().any(|m| m.model == name)
        {
            let mut model = ModelConfig {
                model: name.into(),
                ..Default::default()
            };
            model.resolve_effort(&self.llm_config.provider, None);
            self.models.push(model);
        }
        let selected = self
            .models
            .iter()
            .find(|m| m.model == name)
            .ok_or_else(|| {
                i18n::fill(self.lang(), Key::ErrModelNotConfigured, &[("name", name)])
            })?;
        self.measured_input = None;
        self.shared
            .llm
            .select_model(selected.model.clone(), selected.reasoning_effort.clone());
        self.reasoning_efforts = selected.reasoning_efforts.clone();
        self.context_window = self
            .catalog
            .context_window_for_provider(
                &self.llm_config.provider,
                &self.llm_config.base_url,
                &selected.model,
            )
            .or(selected.context_window.map(|v| v.get()));
        self.shared.llm.set_context_window(self.context_window);
        Ok(())
    }

    pub async fn configure_llm(
        &mut self,
        cfg: &LlmConfig,
        names: Option<&[ListedModel]>,
    ) -> Result<String, String> {
        let models = cfg.available_models(names)?;
        let selected = default_model(cfg, &models, names.is_some())?.model.clone();
        self.shared
            .llm
            .reconfigure(
                &cfg.provider,
                &cfg.base_url,
                &cfg.api_key,
                &selected,
                &cfg.headers,
            )
            .map_err(|e| e.to_string())?;
        self.llm_config = cfg.clone();
        self.models = models;
        self.select_model(&selected)?;
        Ok(selected)
    }

    pub async fn refresh_models(&mut self) -> Result<(), String> {
        let names = self.llm_config.discover_models().await;
        let discovered = names.as_ref().ok().map(Vec::as_slice);
        self.models = self.llm_config.available_models(discovered)?;
        let active_id = self.shared.llm.model();
        if let Some(active) = self.models.iter().find(|m| m.model == active_id) {
            self.reasoning_efforts.clone_from(&active.reasoning_efforts);
            let current = self.shared.llm.reasoning_effort();
            if !current
                .as_ref()
                .is_some_and(|level| self.reasoning_efforts.contains(level))
            {
                self.shared
                    .llm
                    .set_reasoning_effort(active.reasoning_effort.clone());
            }
        }
        names
            .map(|_| ())
            .map_err(|_| "model list unavailable".into())
    }

    pub fn set_reasoning_effort(&self, requested: &str) -> Result<String, String> {
        if self.reasoning_efforts.is_empty() {
            return Err(i18n::text(self.lang(), Key::NoteNoReasoningEfforts).into());
        }
        let selected = self
            .reasoning_efforts
            .iter()
            .find(|v| v.as_str() == requested)
            .ok_or_else(|| {
                i18n::fill(
                    self.lang(),
                    Key::ErrUnsupportedEffort,
                    &[
                        ("requested", requested),
                        ("available", &self.reasoning_efforts.join(", ")),
                    ],
                )
            })?;
        self.shared.llm.set_reasoning_effort(Some(selected.clone()));
        Ok(selected.clone())
    }

    pub fn session_id(&self) -> &str {
        self.transcript.id()
    }

    /// Interface language used for messages and the system prompt.
    pub fn lang(&self) -> Lang {
        self.shared.lang.get()
    }

    pub fn set_lang(&self, lang: Lang) {
        self.shared.lang.set(lang);
    }

    pub fn list_sessions(&self) -> Result<Vec<transcripts::SessionView>, String> {
        self.transcript.list(self.lang())
    }

    pub fn restore_session(&mut self, id: &str) -> Result<Vec<transcripts::Record>, String> {
        // Validate the entire file before changing any live session state.
        let records = transcripts::read(self.transcript.path().parent().unwrap(), id, self.lang())?;
        let journal =
            work::Journal::new(self.transcript.path().with_file_name(format!("{id}.work")));
        let saved = journal.load()?;
        let plan_mode = saved.as_ref().and_then(|s| s.plan_mode).unwrap_or(false);
        let permission_mode = saved
            .as_ref()
            .and_then(|s| s.permission_mode)
            .unwrap_or(crate::config::PermissionMode::Normal);
        self.transcript.restore(id, self.lang())?;
        self.file_versions = Default::default();
        self.measured_input = None;
        self.agent_memory
            .set_source(self.transcript.path().display().to_string());
        self.history = records
            .iter()
            .map(|r| {
                if r.role == "user" {
                    Message::user_with_images(&r.content, r.images.clone())
                } else {
                    Message::assistant(&r.content)
                }
            })
            .collect();
        self.todos = TodoList::default();
        let tasks = if let Some(saved) = saved {
            // A settings-only journal must not replace a legacy transcript's context.
            if saved.has_conversation {
                self.history = saved.messages;
            }
            self.todos.replace(saved.todos);
            saved.tasks
        } else {
            Vec::new()
        };
        self.background = self.background.for_session(journal, tasks);
        self.pending_input = None;
        self.pending_images.clear();
        self.plan_mode = plan_mode;
        self.shared.permissions.set_mode(permission_mode);
        Ok(records)
    }

    /// Move within a session without deleting or copying its alternate paths.
    pub fn branch_before_turn(&mut self, id: &str) -> Result<String, String> {
        self.navigate_turn(id, false)
    }

    pub fn navigate_turn(&mut self, id: &str, after: bool) -> Result<String, String> {
        let journal = self
            .background
            .journal
            .as_ref()
            .ok_or("No session journal")?;
        let graph = journal.graph_snapshot();
        let node = graph
            .get(id)
            .filter(|n| n.kind == graph::Kind::Turn)
            .ok_or("Select a conversation turn")?;
        let draft = if after {
            String::new()
        } else {
            node.data["input"]
                .as_str()
                .ok_or("Turn has no saved input")?
                .to_owned()
        };
        let state = journal
            .load_at(Some(id), after)?
            .ok_or("No saved context")?;
        let current = if after {
            Some(id.to_owned())
        } else {
            graph.turn_parent(id)
        };
        journal
            .navigate(current, &state)
            .map_err(|e| e.to_string())?;
        self.history = state.messages;
        self.file_versions = Default::default();
        self.measured_input = None;
        self.todos.replace(state.todos);
        self.pending_input = None;
        self.pending_images.clear();
        Ok(draft)
    }

    pub fn new_session(&mut self) {
        self.transcript.reset();
        self.file_versions = Default::default();
        self.measured_input = None;
        self.agent_memory
            .set_source(self.transcript.path().display().to_string());
        self.background = self.background.for_session(
            work::Journal::new(self.transcript.path().with_extension("work")),
            Vec::new(),
        );
        self.history.clear();
        self.todos = TodoList::default();
        self.pending_input = None;
        self.pending_images.clear();
    }

    pub fn toggle_plan_mode(&mut self) -> std::io::Result<bool> {
        let next = !self.plan_mode;
        if let Some(journal) = &self.background.journal {
            journal.plan_mode(next)?;
        }
        self.plan_mode = next;
        Ok(next)
    }

    pub fn plan_mode(&self) -> bool {
        self.plan_mode
    }

    pub fn skills(&self) -> &Skills {
        &self.skills
    }

    fn initialize_work_trace(&self) -> std::io::Result<()> {
        let Some(journal) = &self.background.journal else {
            return Ok(());
        };
        if journal.has_trace()
            || journal
                .load()
                .map_err(std::io::Error::other)?
                .is_some_and(|saved| saved.navigated || !saved.trace.is_empty())
        {
            return Ok(());
        }
        // The display uses original conversation records, even if the saved model
        // context has already been compacted by an earlier version.
        let messages = if self.transcript.path().is_file() {
            transcripts::read(
                self.transcript.path().parent().unwrap(),
                self.transcript.id(),
                self.lang(),
            )
            .map_err(std::io::Error::other)?
            .into_iter()
            .map(|record| {
                if record.role == "user" {
                    Message::user_with_images(record.content, record.images)
                } else {
                    Message::assistant(record.content)
                }
            })
            .collect()
        } else {
            self.history.clone()
        };
        for message in messages {
            let content = message.display_content();
            journal.trace(if message.role == "user" {
                work::Trace::User(content)
            } else {
                work::Trace::Text(content)
            })?;
        }
        Ok(())
    }

    /// Manual /compact. Returns true when history was compacted.
    pub async fn compact_now(&mut self) -> Result<bool, AgentError> {
        let payload =
            serde_json::json!({"session": self.transcript.id(), "messages": self.history});
        self.shared
            .extensions
            .hook(crate::extensions::Stage::BeforeCompact, payload)
            .await
            .map_err(AgentError::Extension)?;
        self.initialize_work_trace()?;
        if let Some(journal) = &self.background.journal {
            journal.initialize_permission_mode(self.shared.permissions.mode())?;
            journal.plan_mode(self.plan_mode)?;
        }
        let mut span = self
            .background
            .journal
            .clone()
            .map(graph::Recorder::new)
            .map(|r| {
                r.start(
                    graph::Kind::Compaction,
                    "Manual compaction",
                    serde_json::json!({"before_count": self.history.len()}),
                    vec![],
                )
            })
            .transpose()?;
        let lang = self.lang();
        let outcome = compact::compact_in_language(
            &self.shared.llm,
            &mut self.history,
            compact::KEEP_RECENT,
            self.shared
                .llm
                .context_budget(self.shared.compact_threshold),
            lang,
        )
        .await;
        if let Some(span) = &mut span {
            span.finish(if outcome.is_ok() { graph::Status::Succeeded } else { graph::Status::Failed },
                serde_json::json!({"after_count": self.history.len(), "changed": outcome.as_ref().ok(), "error": outcome.as_ref().err().map(ToString::to_string)}))?;
        }
        let changed = outcome?;
        if changed {
            self.measured_input = None;
        }
        self.shared.extensions.hook(crate::extensions::Stage::AfterCompact, serde_json::json!({"session": self.transcript.id(), "messages": self.history, "changed": changed})).await.map_err(AgentError::Extension)?;
        if let Some(journal) = &self.background.journal {
            journal.context(&self.history, &self.todos.items)?;
        }
        Ok(changed)
    }

    pub async fn run_turn(
        &mut self,
        input: &str,
        events: EventSender,
    ) -> Result<String, AgentError> {
        self.run_turn_with_images(input, Vec::new(), events).await
    }

    pub async fn run_turn_with_images(
        &mut self,
        input: &str,
        images: Vec<ImageAttachment>,
        events: EventSender,
    ) -> Result<String, AgentError> {
        crate::images::validate(&images).map_err(AgentError::InvalidInput)?;
        self.initialize_work_trace()?;
        if let Some(journal) = &self.background.journal {
            journal.initialize_permission_mode(self.shared.permissions.mode())?;
            journal.plan_mode(self.plan_mode)?;
        }
        let mut span = self
            .background
            .journal
            .clone()
            .map(graph::Recorder::new)
            .map(|r| {
                r.start(
                    graph::Kind::Turn,
                    input.lines().next().unwrap_or("Turn"),
                    serde_json::json!({"input": input, "images": images, "conversation_parent": self.background.journal.as_ref().and_then(|j| j.graph_snapshot().current_turn)}),
                    vec![],
                )
            })
            .transpose()?;
        let recorder = span.as_ref().map(graph::Span::recorder);
        let result = self
            .run_turn_recorded(input, &images, events, recorder)
            .await;
        if let Some(span) = &mut span {
            span.finish(
                if result.is_ok() {
                    graph::Status::Succeeded
                } else {
                    graph::Status::Failed
                },
                match &result {
                    Ok(text) => serde_json::json!({"output": text}),
                    Err(e) => serde_json::json!({"error": e.to_string()}),
                },
            )?;
        }
        result
    }

    async fn run_turn_recorded(
        &mut self,
        input: &str,
        images: &[ImageAttachment],
        events: EventSender,
        graph: Option<graph::Recorder>,
    ) -> Result<String, AgentError> {
        self.initialize_work_trace()?;
        if let Some(journal) = &self.background.journal {
            journal.trace(work::Trace::User(
                Message::user_with_images(input, images.to_vec()).display_content(),
            ))?;
            let mut messages = self.history.clone();
            messages.push(Message::user_with_images(input, images.to_vec()));
            journal.context(&messages, &self.todos.items)?;
        }
        self.pending_input = Some(input.to_owned());
        self.pending_images = images.to_vec();
        if let hooks::HookOutcome::Failed(reason) = hooks::run_all(
            &self.shared.hooks.turn_start,
            &serde_json::json!({"hook": "turn_start", "session": self.transcript.id()}),
        )
        .await
        {
            let _ = events.send(UiEvent::Note(format!("hook: {reason}")));
        }

        let extension = self.shared.extensions.hook(crate::extensions::Stage::TurnStart,
            serde_json::json!({"session": self.transcript.id(), "input": input, "plan_mode": self.plan_mode, "depth": 0})).await.map_err(AgentError::Extension)?;
        let mut messages = Vec::with_capacity(self.history.len() + 2);
        messages.extend(self.history.iter().cloned());
        messages.push(Message::user_with_images(input, images.to_vec()));

        let reply = {
            let mut ctx = ToolContext {
                file_versions: self.file_versions.clone(),
                graph,
                todos: &mut self.todos,
                agent_memory: &self.agent_memory,
                background: self.background.clone(),
                skills: &self.skills,
                events: &events,
                shared: &self.shared,
                depth: 0,
                plan_mode: self.plan_mode,
            };
            match react::run_with_usage(
                &mut ctx,
                &mut messages,
                self.shared.max_tool_rounds,
                extension.context.as_deref(),
                &mut self.measured_input,
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    if let Err(reason) = self.shared.extensions.hook(crate::extensions::Stage::TurnEnd,
                        serde_json::json!({"session": self.transcript.id(), "input": input, "error": error.to_string(), "depth": 0, "plan_mode": self.plan_mode})).await {
                        let _ = events.send(UiEvent::Note(format!("extension: {reason}")));
                    }
                    return Err(error);
                }
            }
        };

        self.history = messages
            .into_iter()
            .filter(|m| m.role != "system")
            .collect();
        self.pending_input = None;
        self.pending_images.clear();
        self.transcript
            .append_turn_with_images(input, images, &reply)?;

        if let hooks::HookOutcome::Failed(reason) = hooks::run_all(
            &self.shared.hooks.turn_end,
            &serde_json::json!({"hook": "turn_end", "session": self.transcript.id()}),
        )
        .await
        {
            let _ = events.send(UiEvent::Note(format!("hook: {reason}")));
        }
        if let Err(reason) = self.shared.extensions.hook(crate::extensions::Stage::TurnEnd,
            serde_json::json!({"session": self.transcript.id(), "input": input, "reply": reply, "session_path": self.transcript.path(), "plan_mode": self.plan_mode, "depth": 0})).await {
            let _ = events.send(UiEvent::Note(format!("extension: {reason}")));
        }
        Ok(reply)
    }

    /// Preserve visible progress when a foreground future is dropped. This is
    /// plain conversation text, not an unfinished tool-call protocol exchange.
    pub(super) fn record_interruption(&mut self, progress: &str) -> Result<(), AgentError> {
        if let Some(input) = self.pending_input.take() {
            let images = std::mem::take(&mut self.pending_images);
            let reply = format!(
                "{}\n{}",
                progress,
                i18n::text(self.lang(), Key::InterruptNotice)
            );
            if let Some(journal) = &self.background.journal {
                let saved = journal.load();
                if let Ok(Some(saved)) = &saved {
                    self.history = saved.messages.clone();
                } else {
                    self.history
                        .push(Message::user_with_images(&input, images.clone()));
                }
                self.history.push(Message::assistant(&reply));
                saved.map_err(std::io::Error::other)?;
                journal.trace(work::Trace::Note(
                    i18n::text(self.lang(), Key::InterruptNotice).into(),
                ))?;
                journal.context(&self.history, &self.todos.items)?;
                self.transcript
                    .append_turn_with_images(&input, &images, &reply)?;
            } else {
                self.record_turn(&input, &images, &reply)?;
            }
        }
        Ok(())
    }

    fn record_turn(
        &mut self,
        input: &str,
        images: &[ImageAttachment],
        reply: &str,
    ) -> Result<(), AgentError> {
        // A completed reply stays in memory even if persistence fails. Clear
        // pending first so session completion cannot save it again as interrupted.
        self.history
            .push(Message::user_with_images(input, images.to_vec()));
        self.history.push(Message::assistant(reply));
        self.pending_input = None;
        self.pending_images.clear();
        self.transcript
            .append_turn_with_images(input, images, reply)
    }
}

#[cfg(test)]
mod tests;
