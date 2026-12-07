//! Remember explicit decisions outside the project that supplied the instructions.
use crate::config::Config;
use std::{
    fs,
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

pub(crate) fn root(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
}

fn has_resources(cwd: &Path, root: &Path) -> bool {
    root.join(".koala/skills").is_dir()
        || ["SYSTEM.md", "APPEND_SYSTEM.md"]
            .iter()
            .any(|n| cwd.join(".koala").join(n).is_file())
        || cwd
            .ancestors()
            .take_while(|p| p.starts_with(root))
            .any(|dir| {
                ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"]
                    .iter()
                    .any(|n| dir.join(n).is_file())
            })
}

pub(crate) fn interactive(cfg: &Config) -> anyhow::Result<Config> {
    let mut cfg = cfg.clone();
    let cwd = std::env::current_dir()?.canonicalize()?;
    let project = root(&cwd);
    if cfg
        .agent
        .trusted_projects
        .iter()
        .filter(|p| p.is_absolute())
        .filter_map(|p| p.canonicalize().ok())
        .any(|p| p == project || p == cwd)
        || !has_resources(&cwd, project)
    {
        return Ok(cfg);
    }
    let file = crate::config::koala_dir()?.join("project-trust.jsonl");
    let mut decision = None;
    match fs::File::open(&file) {
        Ok(f) => {
            f.lock_shared()?;
            for line in std::io::BufReader::new(f).lines() {
                let (path, trust): (PathBuf, bool) = serde_json::from_str(&line?)?;
                if path == project {
                    decision = Some(trust);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    if decision.is_none() && std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        let prompt = match cfg.lang {
            crate::i18n::Lang::Zh => "允许此项目提供 Agent 指令和技能？",
            crate::i18n::Lang::En => "Trust this project to supply agent instructions and skills?",
        };
        eprint!("{prompt} {:?} [y/N] ", project);
        std::io::stderr().flush()?;
        let mut input = String::new();
        if std::io::stdin().read_line(&mut input)? > 0 {
            let trust = matches!(
                input.trim().to_ascii_lowercase().as_str(),
                "y" | "yes" | "是"
            );
            let mut options = fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut out = options.open(&file)?;
            out.lock()?;
            writeln!(out, "{}", serde_json::to_string(&(project, trust))?)?;
            out.sync_data()?;
            decision = Some(trust);
        }
    }
    if decision == Some(true) {
        cfg.agent.trusted_projects.push(project.to_owned());
    }
    Ok(cfg)
}
