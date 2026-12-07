//! One tool directory for definitions, capabilities and execution ownership.
use super::{
    Tool, ToolContext, ToolResult, background, bash, files, remember, search, skill, task, todo,
};
use crate::agent::permissions::{Permissions, Policy};
use crate::extensions::{Extension, Extensions};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Approval {
    Always,
    Shell,
    WorkspaceEdit,
    WorkspaceRead,
    Ask,
}

struct Entry {
    definition: crate::llm::Tool,
    plan_allowed: bool,
    approval: Approval,
    target: Target,
}

enum Target {
    Builtin(&'static dyn Tool),
    Extension(Arc<dyn Extension>),
}

struct Builtin {
    tool: &'static dyn Tool,
    plan_allowed: bool,
    approval: Approval,
    root_only: bool,
}

// Names, capabilities and visibility come from the same lightweight declarations.
static BUILTINS: &[Builtin] = &[
    Builtin {
        tool: &background::BackgroundTasks,
        plan_allowed: true,
        approval: Approval::Always,
        root_only: false,
    },
    Builtin {
        tool: &files::Read,
        plan_allowed: true,
        approval: Approval::WorkspaceRead,
        root_only: false,
    },
    Builtin {
        tool: &search::Glob,
        plan_allowed: true,
        approval: Approval::WorkspaceRead,
        root_only: false,
    },
    Builtin {
        tool: &search::Grep,
        plan_allowed: true,
        approval: Approval::WorkspaceRead,
        root_only: false,
    },
    Builtin {
        tool: &bash::Bash,
        plan_allowed: false,
        approval: Approval::Shell,
        root_only: false,
    },
    Builtin {
        tool: &files::Edit,
        plan_allowed: false,
        approval: Approval::WorkspaceEdit,
        root_only: false,
    },
    Builtin {
        tool: &files::Write,
        plan_allowed: false,
        approval: Approval::WorkspaceEdit,
        root_only: false,
    },
    Builtin {
        tool: &remember::Recall,
        plan_allowed: true,
        approval: Approval::Always,
        root_only: false,
    },
    Builtin {
        tool: &remember::Remember,
        plan_allowed: false,
        approval: Approval::Always,
        root_only: false,
    },
    Builtin {
        tool: &todo::TodoWrite,
        plan_allowed: true,
        approval: Approval::Always,
        root_only: false,
    },
    Builtin {
        tool: &skill::SkillTool,
        plan_allowed: true,
        approval: Approval::Always,
        root_only: false,
    },
    Builtin {
        tool: &task::TaskTool,
        plan_allowed: true,
        approval: Approval::Always,
        root_only: true,
    },
];

pub(crate) fn builtin_names() -> impl Iterator<Item = &'static str> {
    BUILTINS.iter().map(|builtin| builtin.tool.name())
}

pub struct ToolCatalog {
    entries: Vec<Entry>,
    workspace: Option<std::path::PathBuf>,
}

impl ToolCatalog {
    pub fn build(depth: usize, extensions: &Extensions) -> Self {
        let mut entries: Vec<_> = BUILTINS
            .iter()
            .filter(|builtin| depth == 0 || !builtin.root_only)
            .map(|builtin| Entry {
                definition: crate::llm::Tool::function(
                    builtin.tool.name(),
                    builtin.tool.description(),
                    builtin.tool.schema(),
                ),
                plan_allowed: builtin.plan_allowed,
                approval: builtin.approval,
                target: Target::Builtin(builtin.tool),
            })
            .collect();
        entries.extend(
            extensions
                .tool_entries()
                .into_iter()
                .map(|(definition, extension)| {
                    let read_only = extension.read_only(&definition.function.name);
                    Entry {
                        definition,
                        plan_allowed: read_only,
                        approval: if read_only {
                            Approval::Always
                        } else {
                            Approval::Ask
                        },
                        target: Target::Extension(extension),
                    }
                }),
        );
        Self {
            entries,
            workspace: std::env::current_dir()
                .ok()
                .and_then(|path| path.canonicalize().ok()),
        }
    }

    pub fn with_memory_controls(mut self, memory: &crate::agent::agentmem::AgentMemory) -> Self {
        self.entries
            .retain(|entry| match entry.definition.function.name.as_str() {
                "remember" => memory.write_enabled(),
                "recall" => memory.read_enabled(),
                _ => true,
            });
        self
    }

    fn find(&self, name: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.definition.function.name == name)
    }

    pub fn definitions(&self) -> Vec<crate::llm::Tool> {
        self.definitions_for_mode(false)
    }

    /// Prompt metadata and API definitions share the same visibility decisions.
    pub fn prompt_sections(
        &self,
        lang: crate::i18n::Lang,
        plan_mode: bool,
    ) -> (String, Vec<String>) {
        let mut tools = Vec::new();
        let mut rules = Vec::new();
        for entry in &self.entries {
            if plan_mode && !entry.plan_allowed {
                continue;
            }
            let (snippet, guidelines) = match &entry.target {
                Target::Builtin(tool) => (tool.prompt_snippet(lang), tool.prompt_guidelines(lang)),
                Target::Extension(_) => (entry.definition.function.description.as_str(), ""),
            };
            tools.push(format!("- {}: {}", entry.definition.function.name, snippet));
            for rule in guidelines.lines().map(str::trim).filter(|s| !s.is_empty()) {
                if !rules.iter().any(|existing| existing == rule) {
                    rules.push(rule.to_owned());
                }
            }
        }
        (tools.join("\n"), rules)
    }

    pub fn definitions_for_mode(&self, plan_mode: bool) -> Vec<crate::llm::Tool> {
        self.entries
            .iter()
            .filter(|entry| !plan_mode || entry.plan_allowed)
            .map(|entry| entry.definition.clone())
            .collect()
    }

    pub fn plan_allowed(&self, name: &str) -> bool {
        self.find(name).is_some_and(|entry| entry.plan_allowed)
    }

    /// Argument-rewriting hooks must run before this check.
    pub fn policy(&self, permissions: &Permissions, name: &str, args: &Value) -> Policy {
        use crate::config::PermissionMode;
        let Some(entry) = self.find(name) else {
            return permissions.check(name, false);
        };
        let mut require_confirmation = false;
        let mode = permissions.mode();
        let automatic = match entry.approval {
            Approval::Always => true,
            Approval::Ask => false,
            Approval::WorkspaceRead | Approval::WorkspaceEdit => {
                let write = matches!(entry.approval, Approval::WorkspaceEdit);
                let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
                let path = files::resolve_path(raw).ok();
                let target = path.as_deref().and_then(resolved_target);
                let protected = path.iter().chain(target.iter()).any(|p| {
                    protected_path(p, write)
                        || (write && permissions.protected_write(self.workspace.as_deref(), p))
                });
                let inside = self
                    .workspace
                    .as_ref()
                    .zip(target.as_ref())
                    .is_some_and(|(root, p)| p.starts_with(root));
                require_confirmation =
                    protected || (!write && !inside && mode != PermissionMode::NeverAsk);
                inside
                    && (!write || (args.get("path").is_some() && mode == PermissionMode::AutoEdit))
            }
            Approval::Shell => {
                let command = args.get("command").and_then(Value::as_str).unwrap_or("");
                let (safe, must_ask) = shell_read_policy(self.workspace.as_deref(), command, mode);
                require_confirmation = must_ask;
                safe
            }
        };
        let policy = permissions.check(name, automatic);
        if require_confirmation && policy == Policy::Allow {
            Policy::Ask
        } else {
            policy
        }
    }

    pub async fn execute(&self, ctx: &mut ToolContext<'_>, name: &str, args: Value) -> ToolResult {
        let Some(entry) = self.find(name) else {
            return ToolResult::err(format!("unknown tool: {name}"));
        };
        match &entry.target {
            Target::Builtin(tool) => tool.execute(ctx, args).await,
            Target::Extension(extension) => match extension.execute(name, &args).await {
                Ok(response) => match response.content {
                    Some(content) => ToolResult {
                        content,
                        is_error: response.is_error,
                        display_content: None,
                    },
                    None => ToolResult::err("extension tool returned no content"),
                },
                Err(reason) => ToolResult::err(reason),
            },
        }
    }
}

/// Resolve symlinks in the nearest existing ancestor before allowing new files
/// or directories. Broken links, traversal through missing parents and errors ask.
pub(crate) fn resolved_target(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut path = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                let mut target = path.canonicalize().ok()?;
                target.extend(missing.iter().rev());
                return Some(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(path.file_name()?.to_owned());
                if !path.pop() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

pub(super) fn protected_path(path: &std::path::Path, write: bool) -> bool {
    path.ancestors()
        .any(|part| protected_directory(part, write))
        || (protected_filename(path, write) && !path.is_dir())
}

pub(super) fn protected_directory(path: &std::path::Path, write: bool) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy().to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".ssh" | ".aws" | ".gnupg" | ".kube" | ".koala" | ".git"
    ) || (write && matches!(name.as_str(), ".vscode" | ".github" | ".husky"))
}

pub(super) fn protected_filename(path: &std::path::Path, write: bool) -> bool {
    let Some(filename) = path.file_name() else {
        return false;
    };
    let name = filename.to_string_lossy().to_ascii_lowercase();
    let parent = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|p| p.to_str());
    matches!(
        name.as_str(),
        ".netrc"
            | ".npmrc"
            | ".git-credentials"
            | "credentials.json"
            | "id_rsa"
            | "id_dsa"
            | "id_ed25519"
            | "id_ecdsa"
            | ".env"
            | ".envrc"
    ) || (name == "hosts.yml" && parent.is_some_and(|p| p.eq_ignore_ascii_case("gh")))
        || (name.starts_with(".env.")
            && !matches!(
                name.as_str(),
                ".env.example" | ".env.sample" | ".env.template"
            ))
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || (write
            && ((name.starts_with("agents") && name.ends_with(".md"))
                || (matches!(name.as_str(), "config" | "config.toml")
                    && parent.is_some_and(|p| p.eq_ignore_ascii_case(".cargo")))
                || matches!(
                    name.as_str(),
                    "claude.md"
                        | "build.rs"
                        | "cargo.toml"
                        | "makefile"
                        | "package.json"
                        | "conftest.py"
                        | ".pre-commit-config.yaml"
                        | "justfile"
                        | "taskfile.yml"
                        | "taskfile.yaml"
                        | ".bashrc"
                        | ".bash_profile"
                        | ".bash_login"
                        | ".zshrc"
                        | ".zshenv"
                        | ".zprofile"
                        | ".profile"
                )))
}

fn shell_read_policy(
    root: Option<&std::path::Path>,
    command: &str,
    mode: crate::config::PermissionMode,
) -> (bool, bool) {
    let Some(words) = read_command_words(command) else {
        return (false, false);
    };
    let mut options = true;
    let mut safe = root.is_some();
    let mut must_ask = false;
    for word in words.iter().skip(1) {
        if options && word == "--" {
            options = false;
            continue;
        }
        if options && word.starts_with('-') {
            safe &= matches!(
                word.as_str(),
                "-l" | "-a"
                    | "-la"
                    | "-al"
                    | "-h"
                    | "-n"
                    | "-c"
                    | "-w"
                    | "-s"
                    | "-sh"
                    | "-lh"
                    | "-lhA"
            );
            continue;
        }
        // A named user's home is expanded by bash, but cannot be resolved by the file tools.
        if word.starts_with('~') && word != "~" && !word.starts_with("~/") {
            return (false, true);
        }
        let path = files::resolve_path(word).ok();
        let target = path.as_deref().and_then(resolved_target);
        let protected = path
            .iter()
            .chain(target.iter())
            .any(|p| protected_path(p, false));
        let inside = root
            .zip(target.as_deref())
            .is_some_and(|(root, p)| p.starts_with(root));
        // Quoting changes tilde expansion in bash. Always ask before treating
        // such a command as an automatically approved workspace read.
        safe &= inside && !protected && !word.starts_with('~');
        must_ask |= protected || (!inside && mode != crate::config::PermissionMode::NeverAsk);
    }
    (safe, must_ask)
}

/// Parse literal arguments, but leave shell evaluation and extensible commands
/// to explicit approval. Reject expansion/operators even inside quotes so this
/// classifier does not need to emulate shell evaluation.
fn read_command_words(command: &str) -> Option<Vec<String>> {
    if !command
        .chars()
        .all(|c| c.is_alphanumeric() || " ~/._-\t\"'\\:@%,+=".contains(c))
    {
        return None;
    }
    let words = shlex::split(command)?;
    matches!(
        words.first().map(String::as_str),
        Some(
            "pwd" | "ls" | "cat" | "head" | "tail" | "wc" | "du" | "stat" | "basename" | "dirname"
        )
    )
    .then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PermissionMode, PermissionsConfig};
    use serde_json::json;

    struct Echo;
    impl Extension for Echo {
        fn name(&self) -> &str {
            "catalog-test"
        }
        fn tools(&self) -> Vec<crate::llm::Tool> {
            ["echo", "save"]
                .into_iter()
                .map(|name| crate::llm::Tool::function(name, "test tool", json!({"type":"object"})))
                .collect()
        }
        fn read_only(&self, name: &str) -> bool {
            name == "echo"
        }
        fn hook<'a>(
            &'a self,
            _: crate::extensions::Stage,
            _: &'a Value,
        ) -> crate::extensions::ExtensionFuture<'a> {
            Box::pin(async { Ok(crate::extensions::Response::default()) })
        }
        fn execute<'a>(
            &'a self,
            name: &'a str,
            args: &'a Value,
        ) -> crate::extensions::ExtensionFuture<'a> {
            Box::pin(async move {
                Ok(crate::extensions::Response {
                    content: Some(format!("{name}: {}", args["text"].as_str().unwrap())),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn one_catalog_routes_both_tool_sources_and_hidden_tools_cannot_execute() {
        let mut cfg = crate::config::Config::default();
        cfg.llm.model = "test".into();

        let mut agent = crate::agent::Agent::new(&cfg).await.unwrap();
        Arc::get_mut(&mut agent.shared)
            .unwrap()
            .extensions
            .register(Arc::new(Echo))
            .unwrap();
        let catalog = ToolCatalog::build(1, &agent.shared.extensions);
        let names: Vec<_> = catalog
            .definitions()
            .into_iter()
            .map(|tool| tool.function.name)
            .collect();
        assert!(names.iter().any(|name| name == "echo"));
        assert!(names.iter().any(|name| name == "todo_write"));
        assert!(!names.iter().any(|name| name == "task"));
        let events = crate::agent::event::null_events();
        let mut ctx = ToolContext {
            file_versions: Default::default(),
            graph: None,
            todos: &mut agent.todos,
            agent_memory: &agent.agent_memory,
            background: agent.background.clone(),
            skills: &agent.skills,
            events: &events,
            shared: &agent.shared,
            depth: 1,
            plan_mode: false,
        };
        let result = catalog
            .execute(&mut ctx, "echo", json!({"text":"hello"}))
            .await;
        assert!(!result.is_error);
        assert_eq!(result.content, "echo: hello");
        let result = catalog
            .execute(
                &mut ctx,
                "todo_write",
                json!({"todos":[{"content":"from catalog","status":"pending"}]}),
            )
            .await;
        assert!(!result.is_error);
        assert!(ctx.todos.render_prompt().contains("from catalog"));
        let result = catalog
            .execute(
                &mut ctx,
                "task",
                json!({"prompt":"must not start", "description":"hidden task"}),
            )
            .await;
        assert!(result.is_error);
        assert_eq!(result.content, "unknown tool: task");
    }

    #[test]
    fn capabilities_keep_approval_distinct_from_plan_mode() {
        let mut extensions = Extensions::default();
        extensions.register(Arc::new(Echo)).unwrap();
        let catalog = ToolCatalog::build(0, &extensions);
        let permissions = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::AskWhenNeed,
            ..Default::default()
        });
        for (name, args, policy, plan) in [
            ("read", json!({}), Policy::Allow, true),
            ("glob", json!({}), Policy::Allow, true),
            ("grep", json!({}), Policy::Allow, true),
            ("edit", json!({}), Policy::Ask, false),
            ("write", json!({}), Policy::Ask, false),
            ("remember", json!({}), Policy::Allow, false),
            ("todo_write", json!({}), Policy::Allow, true),
            ("skill", json!({}), Policy::Allow, true),
            ("task", json!({}), Policy::Allow, true),
            ("bash", json!({"command":"ls"}), Policy::Allow, false),
            (
                "bash",
                json!({"command":"ls; touch marker"}),
                Policy::Ask,
                false,
            ),
            ("echo", json!({}), Policy::Allow, true),
            ("save", json!({}), Policy::Ask, false),
            ("unknown", json!({}), Policy::Ask, false),
        ] {
            assert_eq!(catalog.policy(&permissions, name, &args), policy, "{name}");
            assert_eq!(catalog.plan_allowed(name), plan, "{name}");
        }
        let child = ToolCatalog::build(1, &extensions);
        assert!(
            !child
                .definitions()
                .iter()
                .any(|tool| tool.function.name == "task")
        );
        assert!(!child.plan_allowed("task"));
        assert_eq!(child.policy(&permissions, "task", &json!({})), Policy::Ask);
    }

    #[test]
    fn sensitive_and_external_paths_request_approval() {
        let catalog = ToolCatalog::build(0, &Extensions::default());
        let root = catalog.workspace.as_ref().unwrap();
        for mode in [
            PermissionMode::AskWhenNeed,
            PermissionMode::AutoEdit,
            PermissionMode::NeverAsk,
        ] {
            let permissions = Permissions::new(&PermissionsConfig {
                mode,
                allow: vec!["read".into(), "write".into()],
                ..Default::default()
            });
            assert_eq!(
                catalog.policy(
                    &permissions,
                    "bash",
                    &json!({"command":"cat ~/.koala/config.toml"})
                ),
                Policy::Ask
            );
            for name in ["read", "glob", "grep", "write"] {
                assert_eq!(
                    catalog.policy(&permissions, name, &json!({"path": root.join(".env")})),
                    Policy::Ask
                );
            }
            assert_eq!(
                catalog.policy(
                    &permissions,
                    "edit",
                    &json!({"path":root.join(".vscode/settings.json")})
                ),
                Policy::Ask
            );
            if mode != PermissionMode::NeverAsk {
                assert_eq!(
                    catalog.policy(
                        &permissions,
                        "read",
                        &json!({"path":root.parent().unwrap().join("other.txt")})
                    ),
                    Policy::Ask
                );
                assert_eq!(
                    catalog.policy(
                        &permissions,
                        "bash",
                        &json!({"command":"tail -f README.md"})
                    ),
                    Policy::Ask
                );
            }
        }
    }

    #[test]
    fn sensitive_filenames_and_executable_configuration_are_scoped() {
        use std::path::Path;
        for path in [
            "src/id_allocator.rs",
            "pkg/id_gen/lib.rs",
            "src/credentials/mod.rs",
            ".env.example",
            ".env.sample",
            ".env.template",
            "src/hosts.yml",
        ] {
            assert!(!protected_path(Path::new(path), false), "{path}");
        }
        for path in [
            ".aws/credentials",
            ".config/gh/hosts.yml",
            "id_ed25519",
            ".env.local",
            "client.key",
        ] {
            assert!(protected_path(Path::new(path), false), "{path}");
        }
        for path in [
            ".cargo/config",
            ".cargo/config.toml",
            "Cargo.toml",
            "conftest.py",
            ".pre-commit-config.yaml",
            "justfile",
            "Taskfile.yml",
            "/home/example/.zshrc",
        ] {
            assert!(protected_path(Path::new(path), true), "{path}");
            assert!(!protected_path(Path::new(path), false), "{path}");
        }
    }

    #[test]
    fn configured_protected_directories_require_confirmation_even_with_tool_grant() {
        let catalog = ToolCatalog::build(0, &Extensions::default());
        let permissions = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::AutoEdit,
            allow: vec!["write".into()],
            protected_paths: vec!["deploy".into()],
            ..Default::default()
        });
        assert_eq!(
            catalog.policy(&permissions, "write", &json!({"path":"deploy/release.yml"})),
            Policy::Ask
        );
        assert_eq!(
            catalog.policy(&permissions, "write", &json!({"path":"deploy-notes.txt"})),
            Policy::Allow
        );
    }

    #[test]
    fn auto_edit_limits_mutations_to_resolved_workspace_paths() {
        let root = std::env::temp_dir().join(format!("koala-permissions-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        let outside = root.join("workspace-other");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(workspace.join("existing"), "original").unwrap();
        std::fs::write(outside.join("existing"), "original").unwrap();
        let mut extensions = Extensions::default();
        extensions.register(Arc::new(Echo)).unwrap();
        let mut catalog = ToolCatalog::build(0, &extensions);
        catalog.workspace = Some(workspace.canonicalize().unwrap());
        let permissions = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::AutoEdit,
            ..Default::default()
        });
        let policy = |name: &str, path: std::path::PathBuf| {
            catalog.policy(&permissions, name, &json!({"path": path}))
        };
        for name in ["edit", "write"] {
            assert_eq!(policy(name, workspace.join("existing")), Policy::Allow);
            assert_eq!(policy(name, workspace.join("new")), Policy::Allow);
            assert_eq!(policy(name, outside.join("new")), Policy::Ask);
            assert_eq!(
                policy(name, workspace.join("../workspace-other/existing")),
                Policy::Ask
            );
            assert_eq!(policy(name, workspace.join("missing/new")), Policy::Allow);
            assert_eq!(catalog.policy(&permissions, name, &json!({})), Policy::Ask);
            assert_eq!(
                catalog.policy(&permissions, name, &json!({"path":""})),
                Policy::Ask
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, workspace.join("linked-dir")).unwrap();
            std::os::unix::fs::symlink(outside.join("existing"), workspace.join("linked-file"))
                .unwrap();
            std::os::unix::fs::symlink(outside.join("missing"), workspace.join("dangling"))
                .unwrap();
            std::os::unix::fs::symlink(workspace.join("existing"), workspace.join("internal"))
                .unwrap();
            for path in ["linked-dir/new", "linked-file", "dangling"] {
                assert_eq!(policy("write", workspace.join(path)), Policy::Ask, "{path}");
            }
            assert_eq!(policy("edit", workspace.join("internal")), Policy::Allow);
        }
        for (name, args, expected) in [
            ("bash", json!({"command":"ls"}), Policy::Allow),
            ("bash", json!({"command":"cargo test"}), Policy::Ask),
            ("bash", json!({"command":"rm file"}), Policy::Ask),
            ("echo", json!({}), Policy::Allow),
            ("save", json!({}), Policy::Ask),
            ("unknown", json!({}), Policy::Ask),
        ] {
            assert_eq!(catalog.policy(&permissions, name, &args), expected);
        }
        permissions.set_mode(PermissionMode::AskWhenNeed);
        assert_eq!(policy("edit", workspace.join("existing")), Policy::Ask);
        let denied = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::AutoEdit,
            deny: vec!["write".into()],
            ..Default::default()
        });
        assert_eq!(
            catalog.policy(&denied, "write", &json!({"path":workspace.join("new")})),
            Policy::Deny
        );
        catalog.workspace = None;
        permissions.set_mode(PermissionMode::AutoEdit);
        assert_eq!(
            catalog.policy(
                &permissions,
                "write",
                &json!({"path":workspace.join("new")})
            ),
            Policy::Ask
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_read_only_commands_support_literal_quoted_and_unicode_paths() {
        for command in [
            "ls -la '我的 文档'",
            "cat \"path with spaces.txt\"",
            "head -n 20 中文.txt",
            r"cat path\ with\ spaces.txt",
            "du -sh 'my directory'",
            "stat README.md",
            "basename '/tmp/my file.txt'",
            "dirname /tmp/file",
        ] {
            assert!(read_command_words(command).is_some(), "{command:?}");
        }
        for command in [
            "cat 'unfinished",
            "cat \"$(touch pwned)\"",
            "ls /tmp; touch marker",
            "file -C",
            "sort -o output input",
            "rg --pre sh pattern",
            "git diff",
            "cat foo\nls",
        ] {
            assert!(read_command_words(command).is_none(), "{command:?}");
        }
    }

    #[test]
    fn shell_approval_cannot_be_bypassed_with_composition_or_expansion() {
        for command in [
            "ls; rm x",
            "ls\nrm x",
            "cat $(touch x)",
            "ls `touch x`",
            "ls > x",
            "cat a | sh",
            "ls && rm x",
            "ls || rm x",
            "ls &",
            "ls${IFS}x",
            "env ls",
            "bash -c ls",
            "python script.py",
            "curl example.com",
            "sudo ls",
            "",
        ] {
            assert!(read_command_words(command).is_none(), "{command:?}");
        }
        for command in [
            "pwd",
            "ls -la",
            "cat src/main.rs",
            "head -n 10 README.md",
            "wc -l README.md",
        ] {
            assert!(read_command_words(command).is_some(), "{command}");
        }
    }
}
