use super::*;
use crate::agent::extension_ui::{Snapshot, Surface};
use crate::extensions::{Dialog, Placement, SurfaceKind};
#[test]
fn cancel_reaches_extension_host_even_without_focused_ui_or_model_turn() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::Cancel)));
}
#[test]
fn extension_dialog_keeps_chat_draft_and_yields_to_permissions() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.set_lang(Lang::Zh);
    app.input.insert_str("keep my draft");
    handle_ui_event(
        &mut app,
        UiEvent::ExtensionUi(Snapshot {
            statuses: vec![],
            surfaces: vec![Surface {
                extension: "demo".into(),
                id: "confirm".into(),
                kind: SurfaceKind::Dialog,
                revision: 7,
                content_revision: 7,
                pending: false,
                placement: Placement::AboveEditor,
                blocks: vec![],
                dialog: Some(Dialog::Confirm {
                    title: "demo confirmation".into(),
                    text: "Confirm?".into(),
                }),
            }],
        }),
    );
    let (tx, mut answer) = oneshot::channel();
    handle_ui_event(
        &mut app,
        UiEvent::PermissionRequest {
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            respond: tx,
        },
    );
    handle_paste(&mut app, "must not enter anything");
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!answer.try_recv().unwrap());
    assert!(commands.try_recv().is_err());
    assert_eq!(app.input.lines()[0], "keep my draft");
    for (w, h) in [(100, 30), (20, 8), (1, 1)] {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        if w == 100 {
            let content = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect::<String>();
            assert!(content.contains("demo confirmation"));
        }
    }
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let SessionCommand::ExtensionUi(action) = commands.try_recv().unwrap() else {
        panic!("UI event expected")
    };
    assert_eq!(
        action.event.value, false,
        "confirmation must default to cancel"
    );
    assert_eq!(app.input.lines()[0], "keep my draft");
}
