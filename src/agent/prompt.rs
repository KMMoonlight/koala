use super::AgentError;
use super::plan::TodoList;
use super::skills::Skills;
use super::tools::ToolCatalog;
use crate::i18n::{self, Key, Lang};
use std::path::{Path, PathBuf};

/// File-backed instructions are loaded once per agent run. Live memory and todos
/// are rendered again before each model request.
#[derive(Default)]
pub struct PromptResources {
    pub cwd: PathBuf,
    pub custom: Option<String>,
    pub append: Option<String>,
    pub project_context: Vec<(PathBuf, String)>,
}

impl PromptResources {
    pub fn load(cwd: PathBuf, global: Option<&Path>) -> Result<Self, AgentError> {
        Self::load_trusted(cwd, global, None)
    }

    pub fn load_trusted(
        cwd: PathBuf,
        global: Option<&Path>,
        trusted: Option<&Path>,
    ) -> Result<Self, AgentError> {
        let mut resources = Self {
            cwd: cwd.clone(),
            ..Default::default()
        };
        if let Some(global) = global {
            resources.custom = optional_file(&global.join("SYSTEM.md"))?;
            resources.append = optional_file(&global.join("APPEND_SYSTEM.md"))?;
            resources.add_directory(global, global)?;
        }
        if let Some(root) = trusted {
            let cwd = cwd.canonicalize()?;
            let root = root.canonicalize()?;
            if cwd.starts_with(&root) {
                let mut ancestors: Vec<_> = cwd
                    .ancestors()
                    .take_while(|p| p.starts_with(&root))
                    .collect();
                ancestors.reverse();
                for directory in ancestors {
                    resources.add_directory(directory, &root)?;
                }
                for name in ["SYSTEM.md", "APPEND_SYSTEM.md"] {
                    let path = cwd.join(".koala").join(name);
                    if let Some(content) = within_root(&path, &root)? {
                        resources.project_context.push((path, content));
                    }
                }
            }
        }
        Ok(resources)
    }

    fn add_directory(&mut self, dir: &Path, root: &Path) -> Result<(), AgentError> {
        for name in ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"] {
            let path = dir.join(name);
            if let Some(content) = within_root(&path, root)? {
                self.project_context.push((path, content));
                break;
            }
        }
        Ok(())
    }
}

fn within_root(path: &Path, root: &Path) -> Result<Option<String>, AgentError> {
    match path.canonicalize() {
        Ok(actual) if actual.starts_with(root.canonicalize()?) => optional_file(&actual),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn optional_file(path: &Path) -> Result<Option<String>, AgentError> {
    use std::io::Read;
    let read = || -> std::io::Result<String> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(std::io::Error::other("expected a regular instruction file"));
        }
        let file = std::fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.take(65537).read_to_end(&mut bytes)?;
        if bytes.len() > 65536 {
            bytes.truncate(65536);
            let end = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                Err(e) => return Err(std::io::Error::other(e)),
            };
            let mut text =
                String::from_utf8(bytes[..end].to_vec()).map_err(std::io::Error::other)?;
            text.push_str("\n[Koala: instruction file truncated at 64 KiB]");
            return Ok(text);
        }
        String::from_utf8(bytes).map_err(std::io::Error::other)
    };
    match read() {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(AgentError::Io {
            path: path.display().to_string(),
            source,
        }),
    }
}

pub struct PromptOptions<'a> {
    pub resources: &'a PromptResources,
    pub catalog: &'a ToolCatalog,
    pub agent_memory: &'a str,
    pub skills: &'a Skills,
    pub todos: &'a TodoList,
    pub plan_mode: bool,
    pub depth: usize,
    pub lang: Lang,
}

/// Default instructions describe only available tools. Custom instructions replace
/// that prefix, while project instructions, live state and mode constraints remain.
pub fn build_system(options: PromptOptions<'_>) -> String {
    let PromptOptions {
        resources,
        catalog,
        agent_memory,
        skills,
        todos,
        plan_mode,
        depth,
        lang,
    } = options;
    let custom = resources.custom.as_deref().filter(|s| !s.trim().is_empty());
    let mut prompt = custom
        .unwrap_or(i18n::text(lang, Key::SystemBase))
        .to_owned();
    if custom.is_none() {
        let (tools, mut rules) = catalog.prompt_sections(lang, plan_mode);
        append_section(&mut prompt, "tools", &tools);
        for rule in i18n::text(lang, Key::SystemRules).lines() {
            if !rules.iter().any(|existing| existing == rule) {
                rules.push(rule.to_owned());
            }
        }
        append_section(
            &mut prompt,
            "rules",
            &rules
                .iter()
                .map(|s| format!("- {s}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if let Some(append) = &resources.append {
        append_section(&mut prompt, "addendum", append);
    }
    let context = resources
        .project_context
        .iter()
        .map(|(path, text)| {
            format!(
                "<project_instructions path=\"{}\">\n{text}\n</project_instructions>",
                escape_xml(&path.to_string_lossy())
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    append_section(&mut prompt, "project_context", &context);
    if !skills.list.is_empty() {
        append_section(
            &mut prompt,
            "skills",
            &i18n::fill(
                lang,
                Key::SkillsSection,
                &[("listing", &skills.prompt_listing())],
            ),
        );
    }
    append_section(&mut prompt, "agent_memory", agent_memory);
    if !todos.is_empty() {
        append_section(&mut prompt, "todos", &todos.render_prompt());
    }
    if depth > 0 {
        append_section(
            &mut prompt,
            "subagent",
            i18n::text(lang, Key::SubagentSystem),
        );
    }
    if plan_mode {
        append_section(&mut prompt, "plan_mode", i18n::text(lang, Key::SystemPlan));
    }
    append_section(
        &mut prompt,
        "cwd",
        &escape_xml(&resources.cwd.to_string_lossy()),
    );
    prompt
}

pub fn append_section(prompt: &mut String, name: &str, content: &str) {
    if !content.trim().is_empty() {
        prompt.push_str(&format!("\n\n<{name}>\n{}\n</{name}>", content.trim()));
    }
}

pub(crate) fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::skills::Skill;

    #[test]
    fn tools_and_rules_follow_plan_mode_and_subagent_visibility() {
        let extensions = crate::extensions::Extensions::default();
        let skills = Skills::default();
        let todos = TodoList::default();
        let resources = PromptResources {
            cwd: "/workspace".into(),
            ..Default::default()
        };
        for lang in Lang::ALL {
            for (depth, plan_mode) in [(0, false), (0, true), (1, false), (1, true)] {
                let catalog = ToolCatalog::build(depth, &extensions);
                let prompt = build_system(PromptOptions {
                    resources: &resources,
                    catalog: &catalog,
                    agent_memory: "",
                    skills: &skills,
                    todos: &todos,
                    plan_mode,
                    depth,
                    lang,
                });
                let advertised = catalog.definitions_for_mode(plan_mode);
                for tool in catalog.definitions() {
                    let name = &tool.function.name;
                    assert_eq!(
                        prompt.contains(&format!("- {name}: ")),
                        advertised.iter().any(|tool| &tool.function.name == name)
                    );
                }
                assert_eq!(prompt.contains("- task: "), depth == 0);
                assert_eq!(
                    prompt.contains(i18n::text(lang, Key::ToolTaskRules)),
                    depth == 0
                );
                assert_eq!(
                    prompt.contains(i18n::text(lang, Key::ToolEditRules).lines().next().unwrap()),
                    !plan_mode
                );
                assert_eq!(prompt.contains("<plan_mode>"), plan_mode);
                assert_eq!(prompt.contains("<subagent>"), depth > 0);
                assert!(!prompt.contains("<agent_memory>"));
                assert!(!prompt.contains("<todos>"));
            }
        }
    }

    #[test]
    fn custom_prefix_preserves_context_and_skills_are_metadata_only() {
        let catalog = ToolCatalog::build(0, &crate::extensions::Extensions::default());
        let skills = Skills {
            list: vec![Skill {
                name: "review".into(),
                description: "A & B".into(),
                path: "/skills/review/SKILL.md".into(),
                body: "SECRET_SKILL_BODY".into(),
            }],
        };
        let resources = PromptResources {
            cwd: "/workspace".into(),
            custom: Some("Custom role".into()),
            append: Some("Extra rules".into()),
            project_context: vec![("/workspace/AGENTS.md".into(), "Project rules".into())],
        };
        let prompt = build_system(PromptOptions {
            resources: &resources,
            catalog: &catalog,
            agent_memory: "Private note",
            skills: &skills,
            todos: &TodoList::default(),
            plan_mode: true,
            depth: 1,
            lang: Lang::En,
        });
        assert!(prompt.starts_with("Custom role\n"));
        assert!(!prompt.contains("<tools>"));
        assert!(!prompt.contains("<rules>"));
        for text in [
            "<addendum>",
            "Extra rules",
            "Project rules",
            "<agent_memory>",
            "Private note",
            "<skills>",
            "A &amp; B",
            "<location>/skills/review/SKILL.md</location>",
            "<plan_mode>",
            "<subagent>",
            "<cwd>",
        ] {
            assert!(prompt.contains(text), "{text}");
        }
        assert!(!prompt.contains("SECRET_SKILL_BODY"));
    }

    #[test]
    fn resource_files_use_project_precedence_and_order_ancestor_instructions() {
        let root = std::env::temp_dir().join(format!("koala-prompt-{}", uuid::Uuid::new_v4()));
        let cwd = root.join("project/child");
        let global = root.join("global");
        std::fs::create_dir_all(cwd.join(".koala")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        for (path, content) in [
            (global.join("SYSTEM.md"), "global role"),
            (global.join("APPEND_SYSTEM.md"), "global extra"),
            (global.join("AGENTS.md"), "global rules"),
            (root.join("project/AGENTS.md"), "parent rules"),
            (cwd.join("AGENTS.override.md"), "child override"),
            (cwd.join("AGENTS.md"), "ignored"),
            (cwd.join(".koala/SYSTEM.md"), "project role"),
            (cwd.join(".koala/APPEND_SYSTEM.md"), "project extra"),
        ] {
            std::fs::write(path, content).unwrap();
        }
        let resources =
            PromptResources::load_trusted(cwd.clone(), Some(&global), Some(&root.join("project")))
                .unwrap();
        assert_eq!(resources.custom.as_deref(), Some("global role"));
        assert_eq!(resources.append.as_deref(), Some("global extra"));
        let contexts: Vec<_> = resources
            .project_context
            .iter()
            .map(|(_, content)| content.as_str())
            .collect();
        assert_eq!(
            contexts,
            [
                "global rules",
                "parent rules",
                "child override",
                "project role",
                "project extra"
            ]
        );
        let untrusted = PromptResources::load(cwd.clone(), Some(&global)).unwrap();
        assert_eq!(untrusted.project_context.len(), 1);
        assert_eq!(untrusted.project_context[0].1, "global rules");
        std::fs::remove_file(cwd.join(".koala/SYSTEM.md")).unwrap();
        std::fs::remove_file(cwd.join(".koala/APPEND_SYSTEM.md")).unwrap();
        let resources =
            PromptResources::load_trusted(cwd.clone(), Some(&global), Some(&root.join("project")))
                .unwrap();
        assert_eq!(resources.custom.as_deref(), Some("global role"));
        assert_eq!(resources.append.as_deref(), Some("global extra"));
        std::fs::write(cwd.join(".koala/SYSTEM.md"), [0xff]).unwrap();
        assert!(
            PromptResources::load_trusted(cwd.clone(), Some(&global), Some(&root.join("project")))
                .is_err()
        );
        std::fs::write(cwd.join(".koala/SYSTEM.md"), "中".repeat(22000)).unwrap();
        assert!(
            PromptResources::load_trusted(cwd, Some(&global), Some(&root.join("project")))
                .unwrap()
                .project_context
                .iter()
                .any(|(_, text)| text.ends_with("[Koala: instruction file truncated at 64 KiB]"))
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
