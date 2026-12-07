//! Generic extension host. No Agent or knowledge-base dependencies.
pub use koala_extension_api::*;
pub mod ui;
mod worker;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, PartialEq, Eq)]
pub struct HookWarning {
    pub message: String,
    pub suspended: bool,
}

#[derive(Default)]
pub struct Extensions {
    entries: std::sync::RwLock<Vec<Arc<dyn Extension>>>,
    failures: Arc<std::sync::Mutex<std::collections::HashMap<String, u8>>>,
    required_hooks: HashSet<String>,
    warnings: std::sync::Mutex<Vec<HookWarning>>,
    reserved: HashSet<String>,
}
impl Extensions {
    pub fn new(reserved: impl IntoIterator<Item = String>) -> Self {
        Self {
            reserved: reserved.into_iter().collect(),
            ..Self::default()
        }
    }
    pub fn register(&mut self, extension: Arc<dyn Extension>) -> Result<(), String> {
        self.put(extension, false)
    }

    /// Reconnect a single MCP without invalidating tools captured by in-flight requests.
    pub fn replace_mcp(&self, extension: Arc<dyn Extension>) -> Result<(), String> {
        if !extension.name().starts_with("mcp:") {
            return Err("expected MCP server".into());
        }
        self.put(extension, true)
    }
    fn put(&self, extension: Arc<dyn Extension>, replace: bool) -> Result<(), String> {
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let index = entries.iter().position(|e| e.name() == extension.name());
        if index.is_some() && !replace {
            return Err(format!("duplicate extension: {}", extension.name()));
        }
        let mut names = self.reserved.clone();
        for other in entries.iter().filter(|e| e.name() != extension.name()) {
            names.extend(other.tools().into_iter().map(|t| t.function.name));
        }
        for tool in extension.tools() {
            if tool.function.name.is_empty() || !names.insert(tool.function.name.clone()) {
                return Err(format!("duplicate or empty tool: {}", tool.function.name));
            }
        }
        let hosted: Arc<dyn Extension> = Arc::new(ui::Hosted(extension, self.failures.clone()));
        if let Some(index) = index {
            entries[index] = hosted;
        } else {
            entries.push(hosted);
        }
        Ok(())
    }
    fn active_entries(&self) -> Vec<Arc<dyn Extension>> {
        let entries = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| failures.get(e.name()).copied().unwrap_or(0) < 3)
            .cloned()
            .collect()
    }
    pub fn connected(&self, name: &str) -> bool {
        self.active_entries()
            .iter()
            .any(|entry| entry.name() == name && entry.connected())
    }
    pub fn enable(&self, name: &str) -> Result<(), String> {
        if !self
            .entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e.name() == name)
        {
            return Err(format!("unknown extension {name}"));
        }
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        Ok(())
    }
    pub fn ui_extensions(&self) -> Vec<Arc<dyn Extension>> {
        self.active_entries()
            .into_iter()
            .filter(|e| e.ui_enabled())
            .collect()
    }
    pub fn tool_entries(&self) -> Vec<(Tool, Arc<dyn Extension>)> {
        self.active_entries()
            .into_iter()
            .flat_map(|e| e.tools().into_iter().map(move |t| (t, e.clone())))
            .collect()
    }
    pub fn tools(&self) -> Vec<Tool> {
        self.active_entries()
            .iter()
            .flat_map(|e| e.tools())
            .collect()
    }
    pub fn needs_full_history(&self) -> bool {
        self.active_entries()
            .iter()
            .any(|e| e.subscribes(Stage::BeforeModel) && e.needs_full_history())
    }
    fn hook_entries(&self, stage: Stage) -> Vec<Arc<dyn Extension>> {
        if stage == Stage::PreToolUse {
            // A suspended policy must still prevent execution until explicitly re-enabled.
            self.entries
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            self.active_entries()
        }
    }
    pub fn subscribes(&self, stage: Stage) -> bool {
        self.hook_entries(stage).iter().any(|e| e.subscribes(stage))
    }

    pub fn take_warnings(&self) -> Vec<HookWarning> {
        std::mem::take(&mut *self.warnings.lock().unwrap_or_else(|e| e.into_inner()))
    }
    /// Ordered middleware: later extensions see the current arguments/result.
    pub async fn hook(&self, stage: Stage, mut payload: Value) -> Result<Response, String> {
        let mut combined = Response::default();
        let entries = self.hook_entries(stage);
        let subscribed: Vec<_> = entries.iter().filter(|e| e.subscribes(stage)).collect();
        let observe = matches!(
            stage,
            Stage::AfterModel | Stage::AfterCompact | Stage::TurnEnd
        );
        let mut observations = if observe {
            futures_util::future::join_all(subscribed.iter().map(|e| e.hook(stage, &payload)))
                .await
                .into_iter()
        } else {
            Vec::new().into_iter()
        };
        for e in subscribed {
            let result = match observations.next() {
                Some(result) => result,
                None => e.hook(stage, &payload).await,
            };
            let r = match result {
                Ok(response) => {
                    let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
                    if failures.get(e.name()).is_some_and(|n| *n < 3) {
                        failures.remove(e.name());
                    }
                    response
                }
                Err(err) => {
                    let mut message = format!("{} ({stage:?}): {err}", e.name());
                    if self.required_hooks.contains(e.name()) {
                        return Err(message);
                    }
                    let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
                    let n = failures.entry(e.name().to_owned()).or_default();
                    if *n >= 3 && stage == Stage::PreToolUse {
                        return Err(message);
                    }
                    *n = n.saturating_add(1);
                    let suspended = *n == 3;
                    if suspended {
                        message.push_str(&format!(
                            "; disabled after 3 consecutive failures. Use /extensions enable {}",
                            e.name()
                        ));
                    }
                    let mut warnings = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
                    let warning = HookWarning {
                        message: message.clone(),
                        suspended,
                    };
                    if !warnings.contains(&warning) && (warnings.len() < 16 || suspended) {
                        warnings.push(warning);
                    }
                    if stage == Stage::PreToolUse {
                        return Err(message);
                    }
                    continue;
                }
            };
            if let Some(reason) = r.block {
                return Err(format!("{} blocked: {reason}", e.name()));
            }
            if let Some(context) = r.context {
                combined
                    .context
                    .get_or_insert_default()
                    .push_str(&format!("\n[extension {}]\n{context}\n", e.name()));
            }
            if let Some(args) = r.arguments {
                payload["arguments"] = args.clone();
                combined.arguments = Some(args);
            }
            if let Some(content) = r.content {
                payload["content"] = json!(content);
                payload["is_error"] = json!(r.is_error);
                combined.content = Some(content);
                combined.is_error = r.is_error;
            }
        }
        Ok(combined)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub latest_message_only: bool,
    pub api_version: u32,
    #[serde(default)]
    pub ui: bool,
    pub name: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub hooks: Vec<Stage>,
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default)]
    pub read_only: bool,
}
struct ProcessExtension {
    worker: tokio::sync::Mutex<Option<worker::Worker>>,
    manifest: Manifest,
    directory: PathBuf,
    timeout_secs: u64,
}
async fn bounded_output(pipe: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    const LIMIT: usize = 1024 * 1024;
    let mut bytes = Vec::new();
    pipe.take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > LIMIT {
        return Err(std::io::Error::other("extension output exceeds 1 MiB"));
    }
    Ok(bytes)
}

impl ProcessExtension {
    async fn request(&self, mut request: Value) -> Result<Response, String> {
        request["api_version"] = json!(self.manifest.api_version);
        if self.manifest.api_version == 2 {
            let ctx = ui::current_context();
            request["session_id"] = json!(ctx.session_id);
            request["capabilities"] = json!({"ui": ctx.ui && self.manifest.ui});
        }
        let mut command = tokio::process::Command::new(&self.manifest.command[0]);
        command
            .args(&self.manifest.command[1..])
            .current_dir(&self.directory)
            .env(
                "KOALA_EXTENSION_CWD",
                std::env::current_dir().map_err(|e| e.to_string())?,
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let data = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        if self.manifest.persistent {
            return tokio::time::timeout(
                std::time::Duration::from_secs(self.timeout_secs),
                async {
                    let mut slot = self.worker.lock().await;
                    // The in-flight future owns the process. On timeout/cancellation the
                    // old response can never be consumed by the next request.
                    let mut worker = match slot.take() {
                        Some(mut worker) => {
                            if worker.exited()? {
                                worker::Worker::start(command)?
                            } else {
                                worker
                            }
                        }
                        None => worker::Worker::start(command)?,
                    };
                    let response = worker.request(&data).await?;
                    *slot = Some(worker);
                    Ok::<_, std::io::Error>(response)
                },
            )
            .await
            .map_err(|_| "extension timed out".to_string())?
            .map_err(|e| e.to_string());
        }
        let (mut child, mut group) = koala_process::spawn(command).map_err(|e| e.to_string())?;
        let mut stdin = child.stdin().take().ok_or("missing extension stdin")?;
        tokio::time::timeout(
            std::time::Duration::from_secs(self.timeout_secs),
            async move {
                let writer = async move {
                    stdin.write_all(&data).await?;
                    stdin.shutdown().await
                };
                let stdout = child.stdout().take().ok_or("missing extension stdout")?;
                let stderr = child.stderr().take().ok_or("missing extension stderr")?;
                let (_, stdout, stderr, status) = tokio::try_join!(
                    writer,
                    bounded_output(stdout),
                    bounded_output(stderr),
                    child.wait()
                )
                .map_err(|e| e.to_string())?;
                group.completed();
                if !status.success() {
                    return Err(format!("{status}: {}", String::from_utf8_lossy(&stderr)));
                }
                serde_json::from_slice(&stdout)
                    .map_err(|e| format!("invalid extension response: {e}"))
            },
        )
        .await
        .map_err(|_| "extension timed out".to_string())?
    }
}
impl Extension for ProcessExtension {
    fn needs_full_history(&self) -> bool {
        !self.manifest.latest_message_only
    }
    fn subscribes(&self, stage: Stage) -> bool {
        self.manifest.hooks.contains(&stage)
    }
    fn name(&self) -> &str {
        &self.manifest.name
    }
    fn ui_enabled(&self) -> bool {
        self.manifest.api_version == 2 && self.manifest.ui
    }
    fn ui_event<'a>(&'a self, event: &'a UiInputEvent) -> ExtensionFuture<'a> {
        Box::pin(async move {
            self.request(json!({"kind": "ui_event", "event": event}))
                .await
        })
    }
    fn tools(&self) -> Vec<Tool> {
        self.manifest
            .tools
            .iter()
            .map(|t| Tool::function(&t.name, &t.description, t.parameters.clone()))
            .collect()
    }
    fn read_only(&self, name: &str) -> bool {
        self.manifest
            .tools
            .iter()
            .any(|t| t.name == name && t.read_only)
    }
    fn hook<'a>(&'a self, stage: Stage, payload: &'a Value) -> ExtensionFuture<'a> {
        Box::pin(async move {
            if !self.manifest.hooks.contains(&stage) {
                return Ok(Response::default());
            }
            let trimmed;
            let payload = if stage == Stage::BeforeModel
                && self.manifest.latest_message_only
                && payload
                    .get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|list| list.len() > 1)
            {
                let mut view = serde_json::Map::new();
                for (key, value) in payload.as_object().into_iter().flatten() {
                    if key == "messages" {
                        view.insert(
                            key.clone(),
                            json!([value.as_array().and_then(|list| list.last())]),
                        );
                    } else {
                        view.insert(key.clone(), value.clone());
                    }
                }
                trimmed = Value::Object(view);
                &trimmed
            } else {
                payload
            };
            self.request(
                json!({"api_version": 1, "kind": "hook", "stage": stage, "payload": payload}),
            )
            .await
        })
    }
    fn execute<'a>(&'a self, name: &'a str, args: &'a Value) -> ExtensionFuture<'a> {
        Box::pin(async move {
            self.request(json!({"api_version": 1, "kind": "tool", "name": name, "arguments": args}))
                .await
        })
    }
}

pub fn load(
    cfg: &ExtensionsConfig,
    reserved: impl IntoIterator<Item = String>,
) -> Result<Extensions, String> {
    let mut extensions = Extensions::new(reserved);
    extensions.required_hooks.clone_from(&cfg.required_hooks);
    for path in &cfg.manifests {
        let path = path
            .canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let mut manifest: Manifest =
            toml::from_str(&std::fs::read_to_string(&path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if !matches!(manifest.api_version, 1 | 2)
            || (manifest.ui && manifest.api_version != 2)
            || manifest.name.is_empty()
            || manifest.command.is_empty()
            || manifest.command[0].is_empty()
            || cfg.timeout_secs == 0
        {
            return Err(format!("invalid extension manifest: {}", path.display()));
        }
        // A manifest can describe its tools. Authority to skip approval comes
        // from the user's configuration for this particular extension.
        for tool in &mut manifest.tools {
            tool.read_only = cfg
                .read_only_tools
                .get(&manifest.name)
                .is_some_and(|names| names.contains(&tool.name));
        }
        extensions.register(Arc::new(ProcessExtension {
            worker: Default::default(),
            manifest,
            directory: path.parent().unwrap().to_path_buf(),
            timeout_secs: cfg.timeout_secs,
        }))?;
    }
    Ok(extensions)
}

/// Install a self-contained extension directory. Never overwrite an installation
/// or follow source symlinks. Loading remains explicit via the printed config.
pub fn install(source: &std::path::Path, destination: &std::path::Path) -> Result<PathBuf, String> {
    let source = source.canonicalize().map_err(|e| e.to_string())?;
    let manifest: Manifest = toml::from_str(
        &std::fs::read_to_string(source.join("extension.toml")).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if manifest.name.is_empty()
        || !manifest
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("extension name must contain only letters, digits, - or _".into());
    }
    let cfg = ExtensionsConfig {
        manifests: vec![source.join("extension.toml")],
        ..Default::default()
    };
    load(&cfg, Vec::new())?;
    std::fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    let destination = destination.canonicalize().map_err(|e| e.to_string())?;
    if destination.starts_with(&source) {
        return Err("installation directory cannot be inside the source".into());
    }
    let target = destination.join(manifest.name);
    std::fs::create_dir(&target).map_err(|e| e.to_string())?;
    fn copy(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let dest = target.join(entry.file_name());
            if kind.is_dir() {
                std::fs::create_dir(&dest)?;
                copy(&entry.path(), &dest)?;
            } else if kind.is_file() {
                std::fs::copy(entry.path(), dest)?;
            } else {
                return Err(std::io::Error::other(
                    "extension source contains a symlink or special file",
                ));
            }
        }
        Ok(())
    }
    if let Err(e) = copy(&source, &target) {
        let _ = std::fs::remove_dir_all(&target);
        return Err(e.to_string());
    }
    Ok(target.join("extension.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn temporary() -> PathBuf {
        let path = std::env::temp_dir().join(format!("koala-extension-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    #[tokio::test]
    async fn optional_failures_suspend_and_manual_enable_restores_hooks() {
        struct Failing;
        impl Extension for Failing {
            fn name(&self) -> &str {
                "failing"
            }
            fn hook<'a>(&'a self, _: Stage, _: &'a Value) -> ExtensionFuture<'a> {
                Box::pin(async { Err("offline".into()) })
            }
        }
        let mut host = Extensions::default();
        host.register(Arc::new(Failing)).unwrap();
        for _ in 0..3 {
            host.hook(Stage::AfterModel, json!({})).await.unwrap();
        }
        assert!(!host.subscribes(Stage::AfterModel));
        assert!(host.subscribes(Stage::PreToolUse));
        assert!(
            host.hook(Stage::PreToolUse, json!({}))
                .await
                .unwrap_err()
                .contains("disabled")
        );
        assert!(
            host.take_warnings()
                .iter()
                .any(|w| w.suspended && w.message.contains("/extensions enable failing"))
        );
        host.enable("failing").unwrap();
        assert!(host.subscribes(Stage::PreToolUse));
        assert!(
            host.hook(Stage::PreToolUse, json!({}))
                .await
                .unwrap_err()
                .contains("offline")
        );
        host.required_hooks.insert("failing".into());
        assert!(host.hook(Stage::PreToolUse, json!({})).await.is_err());
    }

    #[tokio::test]
    async fn process_protocol_and_ordered_argument_rewrite() {
        let first = ProcessExtension {
            worker: Default::default(),
            manifest: Manifest {
                persistent: false,
                latest_message_only: false,
                ui: false,
                api_version: 1,
                name: "first".into(),
                command: vec![
                    "bash".into(),
                    "-c".into(),
                    "cat >/dev/null; printf '%s' '{\"arguments\":{\"command\":\"changed\"}}'"
                        .into(),
                ],
                hooks: vec![Stage::PreToolUse],
                tools: vec![],
            },
            directory: std::env::temp_dir(),
            timeout_secs: 2,
        };
        let second = ProcessExtension {
            worker: Default::default(),
            manifest: Manifest {
                persistent: false,
                latest_message_only: false,
                ui: false,
                api_version: 1,
                name: "second".into(),
                command: vec![
                    "bash".into(),
                    "-c".into(),
                    "grep -q changed || exit 2; printf '%s' '{\"block\":\"veto\"}'".into(),
                ],
                hooks: vec![Stage::PreToolUse],
                tools: vec![],
            },
            directory: std::env::temp_dir(),
            timeout_secs: 2,
        };
        let mut extensions = Extensions::default();
        extensions.register(Arc::new(first)).unwrap();
        let response = extensions
            .hook(
                Stage::PreToolUse,
                json!({"arguments": {"command": "original"}}),
            )
            .await
            .unwrap();
        assert_eq!(response.arguments.unwrap()["command"], "changed");
        extensions.register(Arc::new(second)).unwrap();
        assert!(
            extensions
                .hook(
                    Stage::PreToolUse,
                    json!({"arguments": {"command": "original"}})
                )
                .await
                .unwrap_err()
                .contains("second blocked: veto")
        );
        assert!(extensions.hook(Stage::TurnEnd, json!({})).await.is_ok());
    }
    #[tokio::test]
    async fn process_failures_and_timeout_are_errors() {
        for command in [
            "cat >/dev/null; echo invalid",
            "cat >/dev/null; exit 3",
            "sleep 5",
        ] {
            let extension = ProcessExtension {
                worker: Default::default(),
                manifest: Manifest {
                    persistent: false,
                    latest_message_only: false,
                    ui: false,
                    api_version: 1,
                    name: "test".into(),
                    command: vec!["bash".into(), "-c".into(), command.into()],
                    hooks: vec![Stage::TurnStart],
                    tools: vec![],
                },
                directory: std::env::temp_dir(),
                timeout_secs: 1,
            };
            assert!(extension.hook(Stage::TurnStart, &json!({})).await.is_err());
        }
    }
    #[test]
    fn installation_is_loadable_and_does_not_overwrite() {
        let dir = temporary();
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("extension.toml"), "api_version = 1\nname = 'test'\ncommand = ['bash', 'hook.sh']\nhooks = ['turn_start']\n").unwrap();
        std::fs::write(source.join("hook.sh"), "cat >/dev/null; echo '{}'").unwrap();
        let installed = install(&source, &dir.join("installed")).unwrap();
        assert!(installed.parent().unwrap().join("hook.sh").exists());
        assert!(install(&source, &dir.join("installed")).is_err());
        let cfg = ExtensionsConfig {
            manifests: vec![installed],
            ..Default::default()
        };
        assert!(load(&cfg, Vec::new()).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn duplicate_names_and_core_tools_are_rejected() {
        let mut extensions = Extensions::new(["bash".to_string()]);
        let conflict = ProcessExtension {
            worker: Default::default(),
            manifest: Manifest {
                persistent: false,
                latest_message_only: false,
                ui: false,
                api_version: 1,
                name: "conflict".into(),
                command: vec!["true".into()],
                hooks: vec![],
                tools: vec![ToolSpec {
                    name: "bash".into(),
                    description: "x".into(),
                    parameters: json!({}),
                    read_only: true,
                }],
            },
            directory: std::env::temp_dir(),
            timeout_secs: 1,
        };
        assert!(extensions.register(Arc::new(conflict)).is_err());
    }
}

/// Extensions are trusted local code. Explicit manifest paths determine order.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ExtensionsConfig {
    pub manifests: Vec<PathBuf>,
    pub required_hooks: HashSet<String>,
    pub read_only_tools: std::collections::BTreeMap<String, Vec<String>>,
    pub timeout_secs: u64,
}
impl Default for ExtensionsConfig {
    fn default() -> Self {
        Self {
            manifests: Vec::new(),
            required_hooks: Default::default(),
            read_only_tools: Default::default(),
            timeout_secs: 30,
        }
    }
}
