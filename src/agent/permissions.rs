use crate::config::{PermissionMode, PermissionsConfig};
use std::collections::HashSet;
use std::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug)]
pub struct Permissions {
    pub(super) prompt: tokio::sync::Mutex<()>,
    mode: RwLock<PermissionMode>,
    allow: HashSet<String>,
    deny: HashSet<String>,
    protected_paths: Vec<std::path::PathBuf>,
}

impl Permissions {
    pub fn new(cfg: &PermissionsConfig) -> Self {
        Self {
            prompt: Default::default(),
            mode: RwLock::new(cfg.mode),
            allow: cfg.allow.iter().cloned().collect(),
            deny: cfg.deny.iter().cloned().collect(),
            protected_paths: cfg.protected_paths.clone(),
        }
    }

    pub fn protected_write(&self, root: Option<&std::path::Path>, path: &std::path::Path) -> bool {
        self.protected_paths.iter().any(|rule| {
            let target = if rule.is_absolute() {
                rule.clone()
            } else if let Some(root) = root {
                root.join(rule)
            } else {
                return true;
            };
            path.starts_with(&target)
                || super::tools::catalog::resolved_target(&target)
                    .is_some_and(|p| path.starts_with(p))
        })
    }

    pub fn mode(&self) -> PermissionMode {
        *self.mode.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_mode(&self, mode: PermissionMode) {
        *self.mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// Called after argument-rewriting hooks. Unknown tools require approval.
    pub fn check(&self, tool: &str, automatically_allowed: bool) -> Policy {
        let mode = self.mode();
        // A mode controls prompting, never overrides an explicit prohibition.
        if self.deny.contains(tool) {
            return Policy::Deny;
        }
        if mode == PermissionMode::NeverAsk {
            return Policy::Allow;
        }
        if mode == PermissionMode::Normal {
            return Policy::Ask;
        }
        if self.allow.contains(tool) || automatically_allowed {
            Policy::Allow
        } else {
            Policy::Ask
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_apply_to_safe_and_unknown_tools() {
        let p = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::Normal,
            ..Default::default()
        });
        for safe in [true, false] {
            assert_eq!(p.check("tool", safe), Policy::Ask);
        }
        p.set_mode(PermissionMode::AskWhenNeed);
        assert_eq!(p.check("tool", true), Policy::Allow);
        assert_eq!(p.check("tool", false), Policy::Ask);
        p.set_mode(PermissionMode::NeverAsk);
        assert_eq!(p.check("unknown", false), Policy::Allow);
        p.set_mode(PermissionMode::Normal);
        assert_eq!(p.check("tool", true), Policy::Ask);
    }

    #[test]
    fn explicit_deny_wins_in_every_mode_and_normal_still_requires_approval() {
        let p = Permissions::new(&PermissionsConfig {
            allow: vec!["bash".into()],
            deny: vec!["bash".into()],
            ..Default::default()
        });
        assert_eq!(p.check("bash", false), Policy::Deny);
        p.set_mode(PermissionMode::AskWhenNeed);
        assert_eq!(p.check("bash", false), Policy::Deny);
        for mode in PermissionMode::ALL {
            p.set_mode(mode);
            assert_eq!(p.check("bash", false), Policy::Deny, "{mode:?}");
            assert_eq!(p.check("bash", true), Policy::Deny, "{mode:?}");
        }
        let trusted = Permissions::new(&PermissionsConfig {
            mode: PermissionMode::Normal,
            allow: vec!["bash".into()],
            ..Default::default()
        });
        assert_eq!(trusted.check("bash", false), Policy::Ask);
        trusted.set_mode(PermissionMode::AskWhenNeed);
        assert_eq!(trusted.check("bash", false), Policy::Allow);
    }
}
