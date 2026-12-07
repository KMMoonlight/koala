use super::super::extension_ui::{Snapshot, UiAction};
use super::*;
use crate::{config::Config, extensions::*};
use tokio::time::{Duration, timeout};
async fn ui(
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    check: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(UiEvent::ExtensionUi(s)) = rx.recv().await
                && check(&s)
            {
                return s;
            }
        }
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn ui_callbacks_work_while_agent_busy_and_remount_on_new_session() {
    let root = std::env::temp_dir().join(format!("koala-session-ui-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let marker = root.join("started");
    let mut cfg = Config::default();
    cfg.llm.model = "test".into();
    cfg.agent.session_dir = root.join("sessions");
    cfg.agent.memory_file = root.join("memory.md");
    cfg.hooks.turn_start = vec![format!("touch '{}'; sleep 30", marker.display())];
    cfg.extensions.manifests = vec![
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/extensions/interactive/extension.toml"),
    ];
    let (handle, mut events) = spawn_tui(Agent::new(&cfg).await.unwrap());
    let mounted = ui(&mut events, |s| !s.surfaces.is_empty()).await;
    let surface = &mounted.surfaces[0];
    let old = UiAction {
        extension: surface.extension.clone(),
        event: UiInputEvent {
            kind: UiEventType::Select,
            event_id: String::new(),
            surface: Some(surface.kind),
            surface_id: Some(surface.id.clone()),
            revision: surface.revision,
            control_id: Some("document".into()),
            value: serde_json::json!("develop"),
        },
    };
    handle.send(SessionCommand::Submit("hold the agent mutex".into()));
    timeout(Duration::from_secs(3), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    handle.send(SessionCommand::ExtensionUi(old.clone()));
    ui(&mut events, |s| {
        s.surfaces.iter().any(|s| {
            s.blocks
                .iter()
                .any(|b| matches!(b, UiBlock::Markdown { text } if text.contains("JSON")))
        })
    })
    .await;
    handle.send(SessionCommand::NewSession);
    timeout(Duration::from_secs(3), async {
        while !matches!(events.recv().await, Some(UiEvent::SessionReset)) {}
    })
    .await
    .unwrap();
    let fresh = ui(&mut events, |s| !s.surfaces.is_empty()).await;
    assert_ne!(fresh.surfaces[0].revision, old.event.revision);
    handle.send(SessionCommand::ExtensionUi(old));
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(UiEvent::Note(note)) = events.recv().await
                && note.contains("stale")
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    handle.send(SessionCommand::Shutdown);
    timeout(Duration::from_secs(3), async {
        while events.recv().await.is_some() {}
    })
    .await
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
