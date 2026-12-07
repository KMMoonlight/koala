use super::*;

fn paste(app: &mut App, red: u8) {
    let image = crate::images::from_rgba(1, 1, &[red, 0, 0, 255]).unwrap();
    clipboard::apply(app, Ok(clipboard::Paste::Image(image)));
}

#[test]
fn pasted_images_are_editable_markers_and_deleted_images_are_not_sent() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    paste(&mut app, 255);
    paste(&mut app, 0);
    assert_eq!(app.input.lines().join("\n").trim(), "[image 1] [image 2]");
    // Selecting and deleting the first marker keeps image 2's identity.
    app.input.move_cursor(tui_textarea::CursorMove::Head);
    app.input.start_selection();
    app.input.move_cursor(tui_textarea::CursorMove::Jump(0, 9));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert_eq!(app.images.len(), 1);
    submit(&mut app);
    let SessionCommand::SubmitWithImages { text, images } = commands.try_recv().unwrap() else {
        panic!("image send")
    };
    assert!(text.trim().is_empty());
    assert_eq!(
        images,
        vec![crate::images::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap()]
    );
}

#[test]
fn deleting_all_markers_sends_no_images_and_undo_restores_them() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    paste(&mut app, 255);
    app.input.select_all();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert!(app.images.is_empty());
    submit(&mut app);
    assert!(commands.try_recv().is_err());
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert!(app.input.lines().join("\n").contains("[image 1]"));
    submit(&mut app);
    assert!(
        matches!(commands.try_recv(), Ok(SessionCommand::SubmitWithImages { images, .. }) if images.len() == 1)
    );
}

#[test]
fn restored_markers_can_be_deleted_and_do_not_send_the_wrong_image() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    let first = crate::images::from_rgba(1, 1, &[255, 0, 0, 255]).unwrap();
    let second = crate::images::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap();
    handle_ui_event(&mut app, UiEvent::Draft(String::new()));
    handle_ui_event(&mut app, UiEvent::DraftImages(vec![first, second.clone()]));
    assert_eq!(app.input.lines(), ["[image 1] [image 2]"]);
    app.input.move_cursor(tui_textarea::CursorMove::Head);
    handle_key(&mut app, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
    submit(&mut app);
    assert!(
        matches!(commands.try_recv(), Ok(SessionCommand::SubmitWithImages { images, .. }) if images == vec![second])
    );
}

#[test]
fn removing_a_recalled_queue_marker_removes_the_queued_attachment() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.busy = true;
    paste(&mut app, 255);
    submit(&mut app);
    assert!(app.input.is_empty());
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["[image 1]"]);
    app.input.select_all();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    handle_paste(&mut app, "text only now");
    submit(&mut app);
    handle_ui_event(&mut app, UiEvent::Done);
    assert!(
        matches!(commands.try_recv(), Ok(SessionCommand::Submit(text)) if text == "text only now")
    );
    assert!(commands.try_recv().is_err());
}

#[test]
fn ordinary_backspace_at_marker_end_removes_the_whole_image() {
    let (session, _) = SessionHandle::test_channel();
    let mut app = App::new(session);
    paste(&mut app, 255);
    app.input.move_cursor(tui_textarea::CursorMove::Jump(0, 9));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert!(app.images.is_empty());
    assert!(app.input.lines().join("\n").trim().is_empty());
}
