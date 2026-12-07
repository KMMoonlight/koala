use super::*;

fn image() -> crate::llm::ImageAttachment {
    crate::images::from_rgba(1, 1, &[255, 0, 0, 255]).unwrap()
}

#[test]
fn image_draft_renders_metadata_without_base64_and_loading_blocks_submit() {
    let (session, mut rx) = SessionHandle::test_channel();
    let mut app = App::new(session);
    let attachment = image();
    app.images.insert(&mut app.input, attachment.clone());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
    terminal.draw(|f| draw(f, &mut app)).unwrap();
    let rendered = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(rendered.contains("[image 1]"));
    assert!(!rendered.contains("base64"));
    let (_send, receive) = oneshot::channel();
    app.clipboard_pending = Some(receive);
    submit(&mut app);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.images.len(), 1);
}

#[test]
fn image_only_draft_is_sent_and_cleared() {
    let (session, mut rx) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.images.insert(&mut app.input, image());
    submit(&mut app);
    let SessionCommand::SubmitWithImages { text, images } =
        rx.try_recv().expect("image-only message must send")
    else {
        panic!("image submission")
    };
    assert!(text.is_empty());
    assert_eq!(images.len(), 1);
    assert!(app.images.is_empty());
    assert!(app.busy);
}

#[test]
fn temporary_image_draft_uses_its_own_session() {
    let (session, mut rx) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.temporary = true;
    app.images.insert(&mut app.input, image());
    submit(&mut app);
    assert!(
        matches!(rx.try_recv(), Ok(SessionCommand::SubmitWithImages { images, .. }) if images.len() == 1)
    );
    assert!(app.images.is_empty());
}
