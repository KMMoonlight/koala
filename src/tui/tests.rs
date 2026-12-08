use super::*;

#[test]
fn login_opens_provider_form_and_escape_closes_it() {
    if [
        "KOALA_PROVIDER",
        "KOALA_BASE_URL",
        "KOALA_API_KEY",
        "KOALA_MODEL",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
    {
        return;
    }
    let mut app = app();
    assert!(handle_command(&mut app, "login"));
    assert!(app.login_form.is_some());
    assert!(render(&mut app, 100, 28).contains("provider"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.login_form.is_none());
}

#[test]
fn native_model_picker_requests_fresh_model_names() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.llm_config.provider = "anthropic".into();
    app.model = "claude-current".into();
    app.models = vec![app.model.clone()];
    assert!(handle_command(&mut app, "model"));
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::RefreshModels
    ));
    assert!(matches!(app.panel, Some(Panel::Model { .. })));
}

#[test]
fn btw_shortcut_preserves_draft_cursor_and_permission_and_never_saves_input() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    let root = std::env::temp_dir().join(format!("koala-btw-ui-{}", uuid::Uuid::new_v4()));
    let path = root.join("history");
    app.history = input::History::load(path.clone(), "test".into()).unwrap();
    app.history.record("existing history").unwrap();
    let saved = std::fs::read(&path).unwrap();
    app.input = input::editor("unfinished main draft", Lang::Zh);
    app.input.move_cursor(tui_textarea::CursorMove::Head);
    let cursor = app.input.cursor();
    let (respond, mut decision) = oneshot::channel();
    handle_ui_event(
        &mut app,
        UiEvent::PermissionRequest {
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            respond,
        },
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT),
    );
    let SessionCommand::OpenBtw {
        mut commands,
        events,
    } = commands.try_recv().unwrap()
    else {
        panic!("open aside")
    };
    handle_paste(&mut app, "private side question");
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(commands.try_recv().unwrap(), SessionCommand::Submit(s) if s == "private side question")
    );
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert!(decision.try_recv().is_err());
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::Shutdown
    ));
    assert!(
        events
            .send(UiEvent::Text("late side answer".into()))
            .is_err()
    );
    assert_eq!(app.input.lines().join("\n"), "unfinished main draft");
    assert_eq!(app.input.cursor(), cursor);
    assert!(app.permission.is_some());
    assert!(decision.try_recv().is_err());
    assert!(!render(&mut app, 100, 24).contains("private side question"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn btw_command_is_not_saved_and_cancel_targets_only_the_side() {
    let (session, mut main_commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input = input::editor("/btw secret", Lang::Zh);
    submit(&mut app);
    assert!(app.history.search("secret").is_empty());
    let SessionCommand::OpenBtw {
        mut commands,
        events: _events,
    } = main_commands.try_recv().unwrap()
    else {
        panic!("open aside")
    };
    assert!(matches!(commands.try_recv().unwrap(), SessionCommand::Submit(s) if s == "secret"));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::Cancel
    ));
    assert!(main_commands.try_recv().is_err());
    assert!(app.btw.is_some());
    for (width, height) in [(1, 1), (20, 8), (100, 24)] {
        render(&mut app, width, height);
    }
}

#[test]
fn btw_opens_while_main_is_busy_and_escape_returns_to_main() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.push(EntryKind::User("main question".into()));
    app.start("main running");
    app.input = input::editor("/btw side question", Lang::Zh);
    submit(&mut app);
    let screen = render(&mut app, 100, 24);
    assert!(screen.contains("side question"), "{screen}");
    assert!(!screen.contains("main question"), "{screen}");
    assert!(
        commands.try_recv().is_ok(),
        "must open a separate conversation"
    );
    handle_ui_event(&mut app, UiEvent::Text("main answer".into()));
    handle_ui_event(&mut app, UiEvent::Done);
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let screen = render(&mut app, 100, 24);
    assert!(
        screen.contains("main question") && screen.contains("main answer"),
        "{screen}"
    );
    assert!(!screen.contains("side question"), "{screen}");
    assert!(!app.busy);
    assert!(
        commands.try_recv().is_err(),
        "closing must not cancel the main turn"
    );
}

#[test]
fn sessions_picker_restores_on_enter_and_preserves_conversation_on_failure() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.push(EntryKind::User("current conversation".into()));
    app.input = input::editor("/sessions", Lang::Zh);
    submit(&mut app);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::ShowSessions
    ));
    assert!(render(&mut app, 100, 24).contains("正在读取会话"));
    handle_ui_event(&mut app, UiEvent::Sessions(Vec::new()));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(commands.try_recv().is_err());
    assert!(render(&mut app, 100, 24).contains("暂无已保存的会话"));
    let items = ["first", "second"]
        .into_iter()
        .map(|id| crate::agent::transcripts::SessionView {
            id: id.into(),
            title: format!("title {id}"),
            updated: "2026-09-18 10:00".into(),
            current: false,
        })
        .collect();
    handle_ui_event(&mut app, UiEvent::Sessions(items));
    assert!(render(&mut app, 100, 24).contains("title first"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    render(&mut app, 20, 8);
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(commands.try_recv().is_err());
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::User(s) if s == "current conversation"))
    );
    app.panel = Some(Panel::Sessions {
        selected: 1,
        loading: false,
    });
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(commands.try_recv().unwrap(), SessionCommand::RestoreSession(id) if id == "second")
    );
    assert!(app.busy);
    handle_ui_event(
        &mut app,
        UiEvent::SessionRestoreFailed("missing file".into()),
    );
    assert!(!app.busy);
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::User(s) if s == "current conversation"))
    );
    handle_ui_event(
        &mut app,
        UiEvent::SessionRestored {
            id: "first".into(),
            records: vec![crate::agent::transcripts::Record {
                ts: "then".into(),
                role: "user".into(),
                images: Vec::new(),
                content: "restored conversation".into(),
            }],
        },
    );
    assert!(!app.busy);
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::User(s) if s == "restored conversation"))
    );
    assert!(
        !app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::User(s) if s == "current conversation"))
    );
    app.busy = true;
    app.input = input::editor("/sessions", Lang::Zh);
    submit(&mut app);
    assert!(commands.try_recv().is_err());
}

#[test]
fn work_restore_replays_full_tool_details_todos_and_marks_unfinished_tools() {
    use crate::agent::plan::{TodoItem, TodoStatus};
    use crate::agent::work::Trace;
    let mut app = app();
    let output = "full result ".repeat(1000);
    handle_ui_event(
        &mut app,
        UiEvent::WorkRestored(vec![
            Trace::User("work".into()),
            Trace::Text("checking".into()),
            Trace::ToolStart {
                id: "done".into(),
                name: "bash".into(),
                summary: "test".into(),
                arguments: r#"{"command":"test"}"#.into(),
            },
            Trace::ToolEnd {
                id: "done".into(),
                output: output.clone(),
                is_error: false,
                duration_ms: 42,
            },
            Trace::Todos(vec![TodoItem {
                content: "continue work".into(),
                status: TodoStatus::InProgress,
            }]),
            Trace::ToolStart {
                id: "pending".into(),
                name: "bash".into(),
                summary: "unfinished".into(),
                arguments: "{}".into(),
            },
        ]),
    );
    let entries = app.transcript.entries();
    assert!(entries.iter().any(|entry| matches!(entry, EntryKind::Tool(tool) if tool.id == "done" && tool.output.as_deref() == Some(&output) && tool.duration_ms == Some(42) && tool.state == ToolState::Succeeded)));
    assert!(entries.iter().any(|entry| matches!(entry, EntryKind::Tool(tool) if tool.id == "pending" && tool.state == ToolState::Cancelled)));
    assert!(entries.iter().any(
        |entry| matches!(entry, EntryKind::Todos(items) if items[0].content == "continue work")
    ));
    assert!(!app.busy);
}

#[test]
fn permission_picker_commands_events_cancel_and_busy_guard() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input.insert_str("/permissions");
    submit(&mut app);
    assert!(matches!(
        app.panel,
        Some(Panel::Permissions { selected: 0 })
    ));
    let screen = render(&mut app, 110, 24);
    assert!(screen.contains("Ask When Need"));
    assert!(screen.contains("Never Ask"));
    assert!(screen.contains("Auto Edit"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetPermissionMode(PermissionMode::AskWhenNeed)
    ));
    assert_eq!(app.permission_mode, PermissionMode::Normal);
    handle_ui_event(
        &mut app,
        UiEvent::PermissionMode(PermissionMode::AskWhenNeed),
    );
    assert!(render(&mut app, 110, 24).contains("Ask When Need"));
    assert!(handle_command(&mut app, "permissions"));
    assert!(matches!(
        app.panel,
        Some(Panel::Permissions { selected: 1 })
    ));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(commands.try_recv().is_err());
    assert!(!handle_command(&mut app, "permissions typo"));
    assert!(!handle_command(&mut app, "permissions never_ask extra"));
    assert!(commands.try_recv().is_err());
    assert!(handle_command(&mut app, "permissions auto_edit"));
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetPermissionMode(PermissionMode::AutoEdit)
    ));
    app.input = input::editor("/permissions never_ask", Lang::Zh);
    app.busy = true;
    submit(&mut app);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetPermissionMode(PermissionMode::NeverAsk)
    ));
    handle_ui_event(&mut app, UiEvent::PermissionMode(PermissionMode::NeverAsk));
    assert!(handle_command(&mut app, "permissions"));
    render(&mut app, 20, 8);
}

#[test]
fn permission_picker_reaches_never_ask_while_busy() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.busy = true;
    app.input = input::editor("/permissions", Lang::Zh);
    submit(&mut app);
    assert!(matches!(app.panel, Some(Panel::Permissions { .. })));
    for _ in 0..5 {
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetPermissionMode(PermissionMode::NeverAsk)
    ));
}

#[test]
fn model_picker_confirms_cancels_and_waits_for_authoritative_settings() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "a".into(),
            models: vec!["a".into(), "b".into()],
            reasoning_efforts: vec!["high".into()],
            reasoning_effort: Some("high".into()),
            context_window: Some(128000),
        },
    );
    app.input.insert_str("/model");
    submit(&mut app);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::RefreshModels
    ));
    assert!(render(&mut app, 100, 30).contains("正在获取服务商模型列表"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.panel,
        Some(Panel::Model { loading: true, .. })
    ));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(commands.try_recv().is_err());
    handle_command(&mut app, "model");
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::RefreshModels
    ));
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "a".into(),
            models: vec!["a".into(), "b".into()],
            reasoning_efforts: vec![],
            reasoning_effort: None,
            context_window: None,
        },
    );
    assert!(render(&mut app, 100, 30).contains("a（当前）"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(commands.try_recv().unwrap(), SessionCommand::SelectModel(v) if v == "b"));
    assert!(app.panel.is_none());
    assert_eq!(app.model, "a");
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "b".into(),
            models: vec!["a".into(), "b".into()],
            reasoning_efforts: vec![],
            reasoning_effort: None,
            context_window: None,
        },
    );
    let screen = render(&mut app, 100, 30);
    assert_eq!(app.model, "b");
    assert!(!screen.contains(" · high"));
    assert!(!screen.contains("128000"));
    app.busy = true;
    app.input.insert_str("/model");
    submit(&mut app);
    assert!(app.panel.is_none());
    assert!(commands.try_recv().is_err());
    assert_eq!(app.input.lines()[0], "/model");
}

#[test]
fn effort_picker_selects_current_cancels_and_confirms() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "test".into(),
            models: vec!["test".into()],
            reasoning_efforts: vec!["low".into(), "high".into()],
            reasoning_effort: Some("low".into()),
            context_window: Some(128000),
        },
    );
    app.input.insert_str("/effort");
    submit(&mut app);
    assert!(matches!(app.panel, Some(Panel::Effort { selected: 0 })));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("low（当前）"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert!(commands.try_recv().is_err());
    handle_command(&mut app, "effort");
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(commands.try_recv().unwrap(), SessionCommand::SetReasoningEffort(v) if v == "high")
    );
    assert!(app.panel.is_none());
    // The authoritative session event, not merely focusing a row, updates the bar.
    assert_eq!(app.reasoning_effort.as_deref(), Some("low"));
}

#[test]
fn status_colors_are_not_dimmed_by_the_right_hand_hint() {
    use ratatui::{Terminal, backend::TestBackend, style::Modifier};
    for (mode, color) in [
        (PermissionMode::Normal, theme::TEXT),
        (PermissionMode::AskWhenNeed, theme::WARNING),
        (PermissionMode::AutoEdit, theme::WARNING),
        (PermissionMode::NeverAsk, theme::ERROR),
    ] {
        let mut app = app();
        app.permission_mode = mode;
        app.model = "test-model".into();
        app.reasoning_effort = Some("medium".into());
        app.context_window = Some(100);
        app.context_used = Some(1);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 23)].fg, theme::foreground(app.theme, color));
        let status = format!("{} · test-model · medium · CTX [1%]", mode.label());
        for x in 1..=Line::from(status).width() as u16 {
            assert!(!buffer[(x, 23)].modifier.contains(Modifier::DIM));
        }
        let model_x = 1 + Line::from(format!("{} · ", mode.label())).width() as u16;
        assert_eq!(
            buffer[(model_x, 23)].fg,
            theme::foreground(app.theme, theme::TEXT)
        );
        assert!(buffer[(113, 23)].modifier.contains(Modifier::DIM));
    }
}

#[test]
fn statusbar_shows_input_output_token_counts() {
    let mut app = app();
    for (input, output, expected) in [
        (0, 999, "Token: ↑ 0 ↓ 999"),
        (1_000, 12_345, "Token: ↑ 1K ↓ 12.3K"),
        (999_999, 1_250_000, "Token: ↑ 1M ↓ 1.3M"),
        (2_000_000, 10_000, "Token: ↑ 2M ↓ 10K"),
    ] {
        handle_ui_event(
            &mut app,
            UiEvent::TokenUsage(crate::llm::TokenUsage {
                prompt_tokens: input,
                completion_tokens: output,
            }),
        );
        assert!(render(&mut app, 120, 24).contains(expected), "{expected}");
    }
    handle_ui_event(&mut app, UiEvent::ContextUsage(None));
    assert!(render(&mut app, 120, 24).contains("Token: ↑ -- ↓ --"));
    handle_ui_event(
        &mut app,
        UiEvent::TokenUsage(crate::llm::TokenUsage {
            prompt_tokens: 20_000,
            completion_tokens: 500,
        }),
    );
    handle_ui_event(&mut app, UiEvent::SessionReset);
    assert!(render(&mut app, 120, 24).contains("Token: ↑ -- ↓ --"));
    for (width, height) in [(40, 10), (20, 8), (1, 1)] {
        render(&mut app, width, height);
    }
}

#[test]
fn statusbar_shows_usage_without_explanatory_labels() {
    let mut app = app();
    app.model = "deepseek-v4-flash".into();
    app.reasoning_effort = Some("medium".into());
    app.context_window = Some(1_000_000);
    handle_ui_event(&mut app, UiEvent::ContextUsage(Some(120_000)));
    let screen = render(&mut app, 120, 24);
    assert!(screen.contains("Normal · deepseek-v4-flash · medium · CTX [12%]"));
    for label in ["权限", "思考", "上下文", "tokens", "1000000"] {
        assert!(!screen.contains(label), "unexpected label: {label}");
    }
    handle_ui_event(&mut app, UiEvent::ContextUsage(Some(0)));
    assert!(render(&mut app, 120, 24).contains("CTX [0%]"));
    handle_ui_event(&mut app, UiEvent::ContextUsage(None));
    assert!(render(&mut app, 120, 24).contains("CTX [--%]"));
    handle_ui_event(&mut app, UiEvent::ContextUsage(Some(120_000)));
    handle_ui_event(&mut app, UiEvent::SessionReset);
    assert!(render(&mut app, 120, 24).contains("CTX [--%]"));
    app.context_used = Some(120_000);
    handle_ui_event(
        &mut app,
        UiEvent::SessionRestored {
            id: "saved".into(),
            records: vec![],
        },
    );
    assert!(app.context_used.is_none());
    app.context_used = Some(120_000);
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "other".into(),
            models: vec![],
            reasoning_efforts: vec![],
            reasoning_effort: None,
            context_window: Some(128_000),
        },
    );
    assert!(render(&mut app, 120, 24).contains("CTX [--%]"));
    for (width, height) in [(40, 10), (20, 8), (1, 1)] {
        render(&mut app, width, height);
    }
}

#[test]
fn model_metadata_is_independently_optional_and_effort_requires_support() {
    let mut app = app();
    assert!(!render(&mut app, 100, 30).contains("tokens"));
    handle_command(&mut app, "effort");
    assert!(app.panel.is_none());
    assert!(render(&mut app, 100, 30).contains("未配置思考档位"));
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "test".into(),
            models: vec!["test".into()],
            reasoning_efforts: vec![],
            reasoning_effort: None,
            context_window: Some(128000),
        },
    );
    assert!(render(&mut app, 100, 30).contains("CTX [--%]"));
    handle_ui_event(
        &mut app,
        UiEvent::ModelSettings {
            model: "test".into(),
            models: vec!["test".into()],
            reasoning_efforts: vec!["high".into()],
            reasoning_effort: Some("high".into()),
            context_window: None,
        },
    );
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains(" · high"));
    assert!(!screen.contains("tokens"));
    app.busy = true;
    app.input.insert_str("/effort");
    submit(&mut app);
    assert!(app.panel.is_none());
    assert_eq!(app.input.lines()[0], "/effort");
}

fn app() -> App {
    let (session, _) = SessionHandle::test_channel();
    test_app(session)
}

/// TUI tests assert Chinese labels, so they run in Chinese; English
/// rendering is covered by the `i18n` unit tests and the /lang test.
fn test_app(session: SessionHandle) -> App {
    let mut app = App::new(session);
    app.set_lang(Lang::Zh);
    app
}

#[test]
fn enter_while_busy_consumes_draft() {
    let mut app = app();
    app.busy = true;
    app.input.insert_str("下一步检查测试");
    submit(&mut app);
    assert!(app.input.is_empty());
}

#[test]
fn unrelated_key_does_not_reject_permission() {
    let mut app = app();
    let (tx, mut rx) = oneshot::channel();
    handle_ui_event(
        &mut app,
        UiEvent::PermissionRequest {
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            respond: tx,
        },
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    );
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[test]
fn streaming_does_not_interrupt_reading_history() {
    let mut app = app();
    app.push(EntryKind::Assistant("history\n\n".repeat(40)));
    render(&mut app, 80, 15);
    app.transcript.scroll(Scroll::Start);
    app.transcript.scroll(Scroll::Down(7));
    handle_ui_event(&mut app, UiEvent::Text("new content".into()));
    assert!(!app.transcript.following());
    assert_eq!(app.transcript.scroll_offset(), 7);
}

#[test]
fn theme_selection_survives_restart_and_preserves_language() {
    let root = std::env::temp_dir().join(format!("koala-theme-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let config = root.join("config.toml");
    std::fs::write(&config, "theme = \"dark\"\nlang = \"zh\"\n").unwrap();
    let load = || {
        Config::load_files(
            std::slice::from_ref(&config),
            root.join(".koala/language.toml"),
        )
        .unwrap()
    };
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.configure_appearance(&load());
    assert_eq!(app.theme, Theme::Dark);
    app.busy = true;
    for theme in Theme::ALL.into_iter().skip(1).chain([Theme::Auto]) {
        app.input = input::editor(&format!("/theme {}", theme.code()), app.lang);
        submit(&mut app);
        assert_eq!(app.theme, theme);
        assert_eq!(load().theme, theme);
        assert_eq!(load().lang, Lang::Zh);
        assert!(app.busy);
        assert!(commands.try_recv().is_err());
    }
    app.input = input::editor("/theme invalid", app.lang);
    submit(&mut app);
    assert_eq!(app.theme, Theme::Auto);
    assert_eq!(app.input.lines(), ["/theme invalid"]);
    assert_eq!(load().theme, Theme::Auto);
    assert!(!handle_command(&mut app, "theme dark extra"));
    app.input = input::editor("/theme", app.lang);
    submit(&mut app);
    assert!(matches!(app.panel, Some(Panel::Theme { selected: 0 })));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("选择主题"));
    assert!(screen.contains("auto（当前）"));
    assert!(screen.contains("跟随终端"));
    app.input.insert_str("未发送草稿");
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.theme, Theme::Auto);
    assert_eq!(load().theme, Theme::Auto);
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert_eq!(load().theme, Theme::Auto);
    assert_eq!(app.input.lines(), ["未发送草稿"]);
    handle_command(&mut app, "theme");
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(Panel::Theme { selected: 2 })));
    render(&mut app, 20, 8);
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert_eq!(app.theme, Theme::Dark);
    assert_eq!(load().theme, Theme::Dark);
    assert_eq!(app.input.lines(), ["未发送草稿"]);
    assert!(app.busy);
    assert!(commands.try_recv().is_err());
    handle_command(&mut app, "theme");
    assert!(matches!(app.panel, Some(Panel::Theme { selected: 2 })));
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(Panel::Theme { selected: 0 })));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(load().theme, Theme::Auto);
    let mut cfg = load();
    cfg.apply_env_with(|key| (key == "KOALA_THEME").then(|| "light".into()));
    assert_eq!(cfg.theme, Theme::Light);
    cfg.apply_env_with(|key| (key == "KOALA_THEME").then(|| "invalid".into()));
    assert_eq!(cfg.theme, Theme::Light);
    drop(app);
    let (session, _) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.configure_appearance(&load());
    assert_eq!(app.theme, Theme::Auto);
    app.input = input::editor("/lang en", app.lang);
    submit(&mut app);
    assert_eq!(load().theme, Theme::Auto);
    assert_eq!(load().lang, Lang::En);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn themes_recolor_cached_content_editor_and_modal_without_losing_draft() {
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    let mut app = app();
    app.push(EntryKind::Assistant("Cached answer".into()));
    app.input.insert_str("unsent draft");
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    for theme in Theme::ALL {
        app.theme = theme;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].bg, theme::background(theme));
        for needle in ["Cached answer", "unsent draft"] {
            let cell = buffer
                .content
                .iter()
                .find(|cell| cell.symbol() == &needle[..1])
                .unwrap();
            assert_eq!(cell.fg, theme::foreground(theme, theme::TEXT));
        }
        assert_eq!(app.input.lines(), ["unsent draft"]);
        app.panel = Some(Panel::Help { scroll: 0 });
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        // Cleared modal regions must inherit the selected background too.
        assert_eq!(
            terminal.backend().buffer()[(50, 5)].bg,
            theme::background(theme)
        );
        app.panel = None;
    }
    app.theme = Theme::Auto;
    terminal.draw(|f| draw(f, &mut app)).unwrap();
    assert_eq!(terminal.backend().buffer()[(0, 0)].bg, Color::Reset);
    assert!(
        input::commands(Lang::En)
            .iter()
            .any(|(name, _)| *name == "theme")
    );
}

#[test]
fn theme_save_failure_is_reported() {
    let root = std::env::temp_dir().join(format!("koala-theme-{}", uuid::Uuid::new_v4()));
    std::fs::write(&root, "not a directory").unwrap();
    let mut app = app();
    app.theme_path = Some(root.join("theme.toml"));
    assert!(handle_command(&mut app, "theme light"));
    assert_eq!(app.theme, Theme::Light);
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::Note(s) if s.contains("无法保存主题偏好")))
    );
    std::fs::remove_file(root).unwrap();
}

#[test]
fn lang_command_survives_restart() {
    let root = std::env::temp_dir().join(format!("koala-language-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let config = root.join("config.toml");
    let source = "# Keep this comment and setting\nlang = \"en\"\n[llm]\nmodel = \"test\"\n";
    std::fs::write(&config, source).unwrap();
    let preference = root.join(".koala/language.toml");
    let load = || Config::load_files(std::slice::from_ref(&config), preference.clone()).unwrap();
    let cfg = load();
    assert_eq!(cfg.lang, Lang::En);
    let (session, _) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.configure_appearance(&cfg);
    app.input = input::editor("/lang", cfg.lang);
    submit(&mut app);
    assert_eq!(app.lang, Lang::Zh);
    drop(app);
    let cfg = load();
    let (session, _) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.configure_appearance(&cfg);
    assert_eq!(app.lang, Lang::Zh);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), source);
    app.input = input::editor("/lang en", app.lang);
    submit(&mut app);
    assert_eq!(load().lang, Lang::En);
    app.input = input::editor("/lang invalid", app.lang);
    submit(&mut app);
    assert_eq!(load().lang, Lang::En);
    let mut cfg = load();
    cfg.apply_env_with(|key| (key == "KOALA_LANG").then(|| "zh".into()));
    assert_eq!(cfg.lang, Lang::Zh);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn language_save_failure_is_visible_and_does_not_block_switching() {
    let root = std::env::temp_dir().join(format!("koala-language-{}", uuid::Uuid::new_v4()));
    std::fs::write(&root, "not a directory").unwrap();
    let mut app = app();
    app.language_path = Some(root.join("language.toml"));
    app.input = input::editor("/lang zh", Lang::En);
    submit(&mut app);
    assert_eq!(app.lang, Lang::Zh);
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::Note(s) if s.contains("无法保存语言偏好")))
    );
    std::fs::remove_file(root).unwrap();
}

#[test]
fn lang_command_toggles_labels_and_tells_the_agent() {
    let (session, mut commands) = SessionHandle::test_channel();
    // The default is English, so a fresh app starts in English.
    let mut app = App::new(session);
    app.input = input::editor("/lang", Lang::En);
    submit(&mut app);
    assert_eq!(app.lang, Lang::Zh);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetLang(Lang::Zh)
    ));
    assert!(
        app.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, EntryKind::Info(s) if s == "语言：中文"))
    );
    assert!(render(&mut app, 100, 24).contains("? 帮助"));
    // An explicit code pins the language instead of toggling.
    app.input = input::editor("/lang en", Lang::Zh);
    submit(&mut app);
    assert_eq!(app.lang, Lang::En);
    assert!(render(&mut app, 100, 24).contains("? help"));
    // Unknown codes are refused, and the unparsed argument is kept.
    app.input = input::editor("/lang klingon", Lang::En);
    submit(&mut app);
    assert_eq!(app.lang, Lang::En);
    assert!(app.hint.as_deref().unwrap().contains("Usage: /lang"));
    assert_eq!(app.input.lines(), ["/lang klingon"]);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::SetLang(Lang::En)
    ));
}

#[test]
fn switching_language_rerenders_cached_labels_but_keeps_the_draft() {
    let (session, _) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.input = input::editor("未发送草稿", Lang::En);
    app.push(EntryKind::Tool(ToolEntry {
        id: "1".into(),
        name: "bash".into(),
        summary: String::new(),
        arguments: "{}".into(),
        output: None,
        state: ToolState::Running,
        duration_ms: None,
    }));
    assert!(render(&mut app, 90, 24).contains("running"));
    app.set_lang(Lang::Zh);
    assert!(render(&mut app, 90, 24).contains("进行中"));
    assert_eq!(app.input.lines(), ["未发送草稿"]);
    // The composer placeholder follows the language too.
    app.set_lang(Lang::En);
    assert!(render(&mut app, 90, 24).contains("running"));
}

#[test]
fn memory_commands_route_without_sending_a_model_turn() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.input = input::editor("/memory write off", Lang::En);
    submit(&mut app);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::Memory {
            control: Some(crate::agent::event::MemoryControl::Write(false))
        }
    ));
    app.input = input::editor("/memory", Lang::En);
    submit(&mut app);
    assert!(matches!(
        commands.try_recv().unwrap(),
        SessionCommand::Memory { control: None }
    ));
    app.input = input::editor("/memory read maybe", Lang::En);
    submit(&mut app);
    assert!(commands.try_recv().is_err());
    assert_eq!(app.input.lines(), ["/memory read maybe"]);
}

#[test]
fn language_command_is_listed_in_the_completion_menu_and_help() {
    assert!(
        input::commands(Lang::En)
            .iter()
            .any(|(n, d)| *n == "lang" && *d == "Switch the interface language")
    );
    assert!(
        input::commands(Lang::Zh)
            .iter()
            .any(|(n, d)| *n == "lang" && *d == "切换界面语言")
    );
    let mut app = app();
    app.input = input::editor("/la", Lang::Zh);
    assert!(!input::matches(&app.input).is_empty());
    app.panel = Some(Panel::Help { scroll: 0 });
    let mut found = render(&mut app, 100, 40).contains("/lang");
    for _ in 0..5 {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        found |= render(&mut app, 100, 40).contains("/lang");
    }
    assert!(found);
}

#[test]
fn escape_does_not_exit() {
    let mut app = app();
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.quit);
}
#[test]
fn graph_retry_sends_branch_command_and_restores_editable_draft() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.graph.apply(serde_json::from_value(serde_json::json!({"id":"turn","session_id":"s","run_id":"turn","parent_id":null,"inputs":[],"kind":"turn","label":"question","started_at":"now","finished_at":null,"duration_ms":null,"status":"failed","data":{"input":"question"}})).unwrap());
    handle_command(&mut app, "tree");
    commands.try_recv().unwrap();
    render(&mut app, 100, 20);
    app.busy = true;
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
    );
    assert!(commands.try_recv().is_err());
    app.busy = false;
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
    );
    assert!(
        matches!(commands.try_recv().unwrap(), SessionCommand::BranchBeforeTurn(id) if id == "turn")
    );
    handle_ui_event(&mut app, UiEvent::SessionReset);
    handle_ui_event(&mut app, UiEvent::Draft("question".into()));
    assert_eq!(app.input.lines(), &["question"]);
    assert!(app.panel.is_none());
    assert!(commands.try_recv().is_err());
}

#[test]
fn tree_command_opens_while_busy_without_submitting_to_model() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = App::new(session);
    app.busy = true;
    app.input = input::editor("/tree", Lang::En);
    submit(&mut app);
    assert!(matches!(app.panel, Some(Panel::Graph(_))));
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::ShowGraph)));
    assert!(commands.try_recv().is_err());
    assert!(app.busy);
    assert!(render(&mut app, 100, 30).contains("Session Tree"));
    controls::handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert!(app.busy);
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| draw(f, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for row in buffer.content.chunks(width as usize) {
        let mut col = 0;
        while col < row.len() {
            let symbol = row[col].symbol();
            text.push_str(symbol);
            col += Line::from(symbol).width().max(1);
        }
        text.push('\n');
    }
    text
}

#[test]
fn long_pastes_count_graphemes_and_send_originals_in_order() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    let first = "👩‍💻".repeat(1000);
    let second = "中".repeat(1000);
    handle_paste(&mut app, "[text 1000 chars] ");
    handle_terminal_event(&mut app, Event::Paste(first.clone()));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('|'), KeyModifiers::NONE),
    );
    clipboard::apply(&mut app, Ok(clipboard::Paste::Text(second.clone())));
    let frame = render(&mut app, 100, 24);
    assert!(frame.contains("[text 1000 chars] [text 1000 chars]|[text 1000 chars]"));
    assert!(!frame.contains("👩‍💻"));
    assert!(commands.try_recv().is_err());
    let expected = format!("[text 1000 chars] {first}|{second}");
    submit(&mut app);
    assert_eq!(app.history.entries, std::slice::from_ref(&expected));
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::Submit(s)) if s == expected));
}

#[test]
fn multiline_paste_keeps_code_whitespace_and_literal_image_markers() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    let code = "// code\n\t[image 1]\n\t中\n\nend\n";
    handle_paste(&mut app, &code.replace('\n', "\r\n"));
    let image = crate::images::from_rgba(1, 1, &[12, 34, 56, 255]).unwrap();
    clipboard::apply(&mut app, Ok(clipboard::Paste::Image(image.clone())));
    let count = code.chars().count();
    assert!(render(&mut app, 80, 24).contains(&format!("[text {count} chars]")));
    submit(&mut app);
    assert!(
        matches!(commands.try_recv(), Ok(SessionCommand::SubmitWithImages { text, images }) if text == code && images == [image])
    );
}

#[test]
fn temporary_question_preserves_pasted_whitespace_and_stays_out_of_history() {
    let (session, mut main_rx) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input.insert_str("/btw ");
    let code = "\tstart\n\n中文\n\nend\n";
    handle_paste(&mut app, code);
    submit(&mut app);
    let SessionCommand::OpenBtw { mut commands, .. } = main_rx.try_recv().unwrap() else {
        panic!("expected a side conversation");
    };
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::Submit(s)) if s == code));
    assert!(app.history.entries.is_empty());
}

#[test]
fn pasted_literal_marker_does_not_keep_a_deleted_image_alive() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    let image = crate::images::from_rgba(1, 1, &[12, 34, 56, 255]).unwrap();
    clipboard::apply(&mut app, Ok(clipboard::Paste::Image(image)));
    let code = "// code\n\t[image 1]\n\t中\n\nend\n";
    handle_paste(&mut app, code);
    app.input.move_cursor(tui_textarea::CursorMove::Top);
    app.input.move_cursor(tui_textarea::CursorMove::Head);
    handle_key(&mut app, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
    submit(&mut app);
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::Submit(s)) if s == code));
}

#[test]
fn queued_paste_reopens_folded_and_remains_editable() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.busy = true;
    let code = "  abc\n".repeat(6);
    handle_paste(&mut app, &code);
    submit(&mut app);
    assert!(render(&mut app, 100, 24).contains("[text 36 chars]"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert!(render(&mut app, 100, 24).contains("[text 36 chars]"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert!(render(&mut app, 100, 24).contains("abc"));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
    );
    submit(&mut app);
    handle_ui_event(&mut app, UiEvent::Done);
    assert!(
        matches!(commands.try_recv(), Ok(SessionCommand::Submit(s)) if s == format!("{}!\n", code.trim_end()))
    );
}

#[test]
fn fold_threshold_and_atomic_deletion_apply_to_individual_pastes() {
    let mut app = app();
    let short = "x".repeat(999);
    handle_paste(&mut app, &short);
    handle_paste(&mut app, "a\nb\nc\nd\ne");
    assert!(app.pastes.is_empty());
    let long = "a\nb\nc\nd\ne\nf";
    handle_paste(&mut app, long);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert_eq!(
        app.input.lines().join("\n"),
        format!("{short}a\nb\nc\nd\ne")
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert!(app.input.lines().join("\n").ends_with(long));
}

#[test]
fn replacement_paste_replaces_an_equal_fold_without_overlapping_ranges() {
    let mut app = app();
    let body = "x".repeat(1000);
    handle_paste(&mut app, &body);
    handle_paste(&mut app, &body);
    app.input.select_all();
    handle_paste(&mut app, &body);
    assert_eq!(
        render(&mut app, 80, 24)
            .matches("[text 1000 chars]")
            .count(),
        1
    );
    assert_eq!(app.input.lines(), [body]);
}

#[test]
fn long_draft_wraps_and_follows_the_cursor_when_typing_and_resizing() {
    let mut app = app();
    let text = "第一行中文。第二行中文。abcdefghijkl尾巴";
    for ch in text.chars() {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    let frame = render(&mut app, 18, 24); // 12 display cells inside the composer
    let rows: Vec<_> = frame.lines().collect();
    let start = rows
        .iter()
        .position(|line| line.contains("第一行中文。"))
        .unwrap();
    assert!(rows[start + 1].contains("第二行中文。"));
    assert!(rows[start + 2].contains("abcdefghijkl"));
    assert!(rows[start + 3].contains("尾巴"));
    handle_paste(&mut app, &"后续".repeat(24));
    handle_paste(&mut app, "END");
    assert!(render(&mut app, 18, 24).contains("END"));
    app.input.move_cursor(tui_textarea::CursorMove::Head);
    assert!(render(&mut app, 18, 24).contains("第一行中文。"));
    app.input.move_cursor(tui_textarea::CursorMove::End);
    assert!(render(&mut app, 40, 24).contains("END"));
    assert_eq!(
        app.input.lines(),
        [format!("{text}{}END", "后续".repeat(24))]
    );
}

#[test]
fn page_up_starts_at_visible_bottom_and_new_output_stays_unread() {
    let mut app = app();
    app.push(EntryKind::Assistant(
        (0..100).map(|i| format!("line {i}\n\n")).collect(),
    ));
    render(&mut app, 80, 24);
    let bottom = app.transcript.scroll_offset();
    assert!(bottom > 10);
    handle_key(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(app.transcript.scroll_offset(), bottom - 10);
    handle_ui_event(&mut app, UiEvent::Note("background finished".into()));
    let screen = render(&mut app, 80, 24);
    assert_eq!(app.transcript.scroll_offset(), bottom - 10);
    assert!(screen.contains("新内容"));
    for _ in 0..20 {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
    }
    assert!(app.transcript.following());
    assert!(!app.transcript.unread());
}

#[test]
fn permission_selection_requires_confirmation_and_escape_declines() {
    for allow in [true, false] {
        let mut app = app();
        let (tx, mut rx) = oneshot::channel();
        handle_ui_event(
            &mut app,
            UiEvent::PermissionRequest {
                name: "bash".into(),
                arguments: serde_json::json!({"command": "ls"}),
                respond: tx,
            },
        );
        if allow {
            handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            assert!(matches!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
        let key = if allow { KeyCode::Enter } else { KeyCode::Esc };
        handle_key(&mut app, KeyEvent::new(key, KeyModifiers::NONE));
        assert_eq!(rx.try_recv().unwrap(), allow);
        assert!(!app.quit);
    }
}

#[test]
fn reset_waits_for_backend_and_clears_old_view_state() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.push(EntryKind::Assistant("old session".into()));
    app.busy = true;
    app.input.insert_str("/new");
    submit(&mut app);
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::NewSession)
    ));
    assert!(app.restarting);
    handle_ui_event(&mut app, UiEvent::Done);
    assert!(app.busy);
    handle_ui_event(&mut app, UiEvent::SessionReset);
    let screen = render(&mut app, 80, 24);
    assert!(!screen.contains("old session"));
    assert!(screen.contains("新会话已开始"));
    assert!(!app.busy);
    assert!(app.transcript.following());
}

#[test]
fn cancel_keeps_draft_and_sends_command_instead_of_quitting() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.start("正在生成");
    app.input.insert_str("draft");
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::Cancel)));
    handle_ui_event(&mut app, UiEvent::Cancelled);
    assert_eq!(app.input.lines().join("\n"), "draft");
    assert!(!app.quit);
    assert!(!app.busy);
}

#[test]
fn modal_band_hides_transcript_fragments_and_restores_on_close() {
    let mut app = app();
    app.push(EntryKind::Assistant(
        (0..60).map(|_| "Z".repeat(110) + "\n\n").collect(),
    ));
    app.input.insert_str("draft");
    let before = render(&mut app, 120, 32);
    app.panel = Some(Panel::Permissions { selected: 0 });
    let screen = render(&mut app, 120, 32);
    let lines: Vec<_> = screen.lines().collect();
    let top = lines
        .iter()
        .position(|line| line.contains("权限等级"))
        .unwrap();
    let bottom = lines
        .iter()
        .position(|line| line.contains("Enter 确认"))
        .unwrap();
    for line in &lines[top.saturating_sub(1)..=(bottom + 1)] {
        assert!(!line.contains('Z'), "transcript leaks beside modal: {line}");
    }
    assert!(screen.contains("Never Ask"));
    assert!(screen.contains("Auto Edit"));
    assert!(screen.contains("draft"));
    assert!(
        lines[..top.saturating_sub(1)]
            .iter()
            .any(|line| line.contains('Z'))
    );
    controls::close_panel(&mut app);
    assert_eq!(render(&mut app, 120, 32), before);
    let (tx, _rx) = oneshot::channel();
    handle_ui_event(
        &mut app,
        UiEvent::PermissionRequest {
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            respond: tx,
        },
    );
    let screen = render(&mut app, 120, 32);
    let lines: Vec<_> = screen.lines().collect();
    let top = lines
        .iter()
        .position(|line| line.contains("权限确认"))
        .unwrap();
    let hint = lines
        .iter()
        .position(|line| line.contains("←→ 选择"))
        .unwrap();
    assert_eq!(screen.matches("\"ls\"").count(), 1);
    assert!(screen.contains("允许一次") && screen.contains("› 拒绝"));
    assert!(!screen.contains("PgUp/PgDn"));
    for line in &lines[top.saturating_sub(1)..=(hint + 1)] {
        assert!(
            !line.contains('Z'),
            "transcript leaks beside permission: {line}"
        );
    }
    for (width, height) in [(40, 12), (20, 8), (1, 1)] {
        render(&mut app, width, height);
    }
}

#[test]
fn status_permission_and_small_terminal_render() {
    let mut app = app();
    app.start("正在执行 write");
    let (tx, _rx) = oneshot::channel();
    handle_ui_event(
        &mut app,
        UiEvent::PermissionRequest {
            name: "write".into(),
            arguments: serde_json::json!({
                "path": "notes.md",
                "content": "复核参数\n".repeat(20) + "最终一行",
            }),
            respond: tx,
        },
    );
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("权限确认"));
    assert!(screen.contains("等待权限确认"));
    assert!(screen.contains("Enter 确认"));
    assert!(screen.contains("notes.md") && screen.contains("PgUp/PgDn"));
    assert!(!screen.contains("最终一行"));
    for _ in 0..5 {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
    }
    let screen = render(&mut app, 80, 24);
    assert!(screen.contains("最终一行") && screen.contains("› 拒绝"));
    app.set_lang(Lang::En);
    let narrow = render(&mut app, 20, 8);
    assert!(narrow.contains("Allow once") && narrow.contains("› Deny"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert!(render(&mut app, 20, 8).contains("› Allow once"));
    for (width, height) in [(20, 8), (5, 3), (1, 1)] {
        render(&mut app, width, height);
    }
}
#[test]
fn tool_results_match_ids_and_details_preserve_draft_and_viewport() {
    let mut app = app();
    for id in ["one", "two"] {
        handle_ui_event(
            &mut app,
            UiEvent::ToolStart {
                id: id.into(),
                name: "bash".into(),
                summary: "cargo test".into(),
                arguments: "{\"command\":\"cargo test\"}".into(),
            },
        );
    }
    handle_ui_event(&mut app, UiEvent::Note("background finished".into()));
    handle_ui_event(
        &mut app,
        UiEvent::ToolEnd {
            id: "one".into(),
            output: (0..10).map(|i| format!("result line {i}\n")).collect(),
            is_error: true,
            duration_ms: 1200,
        },
    );
    let EntryKind::Tool(first) = &app.transcript.entries()[0] else {
        panic!("missing first tool")
    };
    assert!(first.state == ToolState::Failed);
    let EntryKind::Tool(second) = &app.transcript.entries()[1] else {
        panic!("missing second tool")
    };
    assert!(second.state == ToolState::Running);
    let compact = render(&mut app, 100, 40);
    assert!(compact.contains("失败 · 1.2s"));
    assert!(compact.contains("Ctrl+O 展开"));
    assert!(!compact.contains("result line 8"));
    render(&mut app, 100, 10);
    app.transcript.scroll(Scroll::Start);
    app.transcript.scroll(Scroll::Down(2));
    app.input.insert_str("keep this draft");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    let details = render(&mut app, 100, 40);
    assert!(details.contains("result line 8"));
    assert!(details.contains("command"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input.lines().join("\n"), "keep this draft");
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.transcript.detailed());
    assert!(!app.transcript.following());
    assert_eq!(app.transcript.scroll_offset(), 2);
    assert!(!app.quit);
}

#[test]
fn startup_metadata_and_resizing_show_real_state() {
    let mut app = app();
    app.model = "local-model".into();
    app.directory = "/workspace/koala".into();
    handle_ui_event(&mut app, UiEvent::PlanMode(true));
    handle_ui_event(&mut app, UiEvent::BackgroundCount(2));
    let screen = render(&mut app, 100, 28);
    assert!(screen.contains("koala"));
    assert!(screen.contains("local-model"));
    assert!(screen.contains("/workspace/koala"));
    assert!(screen.contains("Plan · 后台 2"));
    assert!(screen.contains("输入消息"));
    assert!(screen.contains("╭"));
    handle_ui_event(
        &mut app,
        UiEvent::Text(
            "## 进展\n\n中文内容很长，用于验证窄屏换行。\n\n```rust\nlet x = 42;\n```".into(),
        ),
    );
    for (width, height) in [(40, 20), (20, 8), (5, 3), (1, 1)] {
        render(&mut app, width, height);
    }
    handle_ui_event(&mut app, UiEvent::BackgroundCount(0));
    assert!(!render(&mut app, 100, 28).contains("后台 0"));
}
#[test]
fn layout_fixture() {
    let mut app = app();
    app.model = "local-model".into();
    app.directory = "/workspace/koala".into();
    app.push(EntryKind::User("检查任务执行情况，并列出下一步。".into()));
    app.push(EntryKind::Assistant("## 检查结果\n\n已确认 **核心交互** 正常，接下来检查：\n\n- 工具输出与错误状态\n- 中文换行和窄窗口显示\n\n```rust\nlet ready = true;\n```".into()));
    handle_ui_event(
        &mut app,
        UiEvent::ToolStart {
            id: "fixture".into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            arguments: "{\"command\":\"cargo test\"}".into(),
        },
    );
    handle_ui_event(
        &mut app,
        UiEvent::ToolEnd {
            id: "fixture".into(),
            output: (1..9).map(|i| format!("test case_{i} ... ok\n")).collect(),
            is_error: false,
            duration_ms: 840,
        },
    );
    handle_ui_event(&mut app, UiEvent::BackgroundCount(1));
    let screen = render(&mut app, 94, 34);
    println!("{screen}");
    assert!(screen.contains("检查结果"));
    assert!(screen.contains("成功 · 0.8s"));
    assert!(screen.contains("后台 1 · local-model"));
}
#[test]
fn command_menu_filters_completes_and_does_not_send_on_tab() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input.insert_str("/ta");
    assert!(render(&mut app, 90, 24).contains("/tasks"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["/tasks"]);
    assert!(commands.try_recv().is_err());
    app.busy = true;
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(Panel::Tasks { .. })));
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::ShowTasks)));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::HideTasks)));
    app.input = input::editor("/does-not-exist", Lang::Zh);
    app.busy = false;
    submit(&mut app);
    assert!(app.hint.as_deref().unwrap().contains("未知命令"));
    assert_eq!(app.input.lines(), ["/does-not-exist"]);
}

#[test]
fn paste_and_multiline_shortcuts_never_submit() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    handle_paste(&mut app, "第一行\r\n第二行\n/quit");
    assert_eq!(app.input.lines(), ["第一行", "第二行", "/quit"]);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
    );
    assert_eq!(app.input.lines().len(), 4);
    app.input.insert_str("continued\\");
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input.lines()[3], "continued");
    assert_eq!(app.input.lines().len(), 5);
    assert!(!app.quit);
    assert!(commands.try_recv().is_err());
}

#[test]
fn history_search_accepts_without_sending_and_cancel_keeps_draft() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.history.record("检查代码\n运行测试").unwrap();
    app.history.record("另一个任务").unwrap();
    app.input.insert_str("当前草稿");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
    );
    handle_paste(&mut app, "测试");
    assert!(render(&mut app, 80, 24).contains("检查代码 ↵ 运行测试"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["当前草稿"]);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
    );
    handle_paste(&mut app, "测试");
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["检查代码", "运行测试"]);
    assert!(commands.try_recv().is_err());
}

fn wheel(app: &mut App, kind: crossterm::event::MouseEventKind) {
    handle_terminal_event(
        app,
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }),
    );
}

#[test]
fn mouse_wheel_scrolls_content_without_recalling_history() {
    use crossterm::event::MouseEventKind;
    for detailed in [false, true] {
        let mut app = app();
        app.history.record("old input").unwrap();
        app.input = input::editor("unsent draft", Lang::Zh);
        let cursor = app.input.cursor();
        app.push(EntryKind::Assistant(
            (0..40).map(|n| format!("message-{n:02}\n\n")).collect(),
        ));
        if detailed {
            app.toggle_details();
        }
        render(&mut app, 80, 36);
        let bottom = app.transcript.scroll_offset();
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert!(app.transcript.scroll_offset() < bottom);
        assert!(!app.transcript.following());
        assert_eq!(app.input.lines(), ["unsent draft"]);
        assert_eq!(app.input.cursor(), cursor);
        // Continue past the oldest row: the chat stays at the start and the
        // next downward gesture immediately moves within the same transcript.
        for _ in 0..40 {
            wheel(&mut app, MouseEventKind::ScrollUp);
        }
        assert_eq!(app.transcript.scroll_offset(), 0);
        assert!(render(&mut app, 80, 36).contains("message-00"));
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert!(app.transcript.scroll_offset() > 0);
        for _ in 0..40 {
            wheel(&mut app, MouseEventKind::ScrollDown);
        }
        assert_eq!(app.transcript.scroll_offset(), bottom);
        assert!(app.transcript.following());
        assert_eq!(app.input.lines(), ["unsent draft"]);
    }
}

#[test]
fn mouse_wheel_scrolls_modal_without_changing_permission() {
    use crossterm::event::MouseEventKind;
    let mut app = app();
    app.panel = Some(Panel::Help { scroll: 0 });
    wheel(&mut app, MouseEventKind::ScrollDown);
    assert!(matches!(app.panel, Some(Panel::Help { scroll }) if scroll > 0));
    let (respond, mut rx) = oneshot::channel();
    app.permission = Some(PermissionPrompt::new(
        "bash".into(),
        serde_json::json!({"command": "ls"}),
        respond,
    ));
    wheel(&mut app, MouseEventKind::ScrollDown);
    let prompt = app.permission.as_ref().unwrap();
    assert!(prompt.scroll > 0);
    assert!(!prompt.allow);
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    wheel(&mut app, MouseEventKind::ScrollUp);
    assert_eq!(app.permission.as_ref().unwrap().scroll, 0);
}

#[test]
fn arrows_move_within_multiline_before_recalling_history() {
    let mut app = app();
    app.history.record("old input").unwrap();
    app.input = input::editor("first\nsecond", Lang::Zh);
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["first", "second"]);
    handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["first", "second"]);
    handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["first", "second"]);
}

#[test]
fn permission_shortcut_cycles_while_busy_and_preserves_draft() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input.insert_str("draft");
    app.busy = true;
    for expected in [
        PermissionMode::AskWhenNeed,
        PermissionMode::AutoEdit,
        PermissionMode::NeverAsk,
        PermissionMode::Normal,
    ] {
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        assert!(
            matches!(commands.try_recv(), Ok(SessionCommand::SetPermissionMode(mode)) if mode == expected)
        );
        handle_ui_event(&mut app, UiEvent::PermissionMode(expected));
    }
    assert!(!app.plan_mode);
    assert_eq!(app.input.lines(), ["draft"]);
}

#[test]
fn rapid_permission_shortcuts_do_not_repeat_the_same_mode() {
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    for expected in [
        PermissionMode::AskWhenNeed,
        PermissionMode::AutoEdit,
        PermissionMode::NeverAsk,
    ] {
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert!(
            matches!(commands.try_recv(), Ok(SessionCommand::SetPermissionMode(mode)) if mode == expected)
        );
    }
    assert_eq!(app.permission_mode, PermissionMode::Normal);
}

#[test]
fn completed_turn_keeps_elapsed_time_visible() {
    let mut app = app();
    app.start("a very long running tool status that must not hide the timer");
    app.started = Some(Instant::now() - Duration::from_secs(65));
    assert!(render(&mut app, 22, 12).contains("1m 05s"));
    assert!(render(&mut app, 90, 24).contains("1m 05s"));
    app.finish();
    assert!(render(&mut app, 90, 24).contains("1m 05s"));
    app.start("next");
    assert!(!render(&mut app, 90, 24).contains("1m 05s"));
}

#[test]
fn file_completion_preserves_surrounding_text_and_does_not_submit() {
    let root = std::env::temp_dir().join(format!("koala-mention-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("测试 file.rs"), "hello").unwrap();
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.directory = root.display().to_string();
    app.input = input::editor("look @测试 please", app.lang);
    app.input.move_cursor(tui_textarea::CursorMove::Jump(0, 8));
    handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["look @\"测试 file.rs\"  please"]);
    assert!(commands.try_recv().is_err());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn todo_shortcut_shows_full_list_without_opening_tool_details() {
    use crate::agent::event::{TodoState, TodoView};
    let mut app = app();
    app.input.insert_str("keep draft");
    handle_ui_event(
        &mut app,
        UiEvent::Todos(
            (0..30)
                .map(|i| TodoView {
                    content: format!("todo item {i:02}"),
                    status: TodoState::Pending,
                })
                .collect(),
        ),
    );
    let compact = render(&mut app, 90, 24);
    assert!(
        compact.contains("Ctrl+T"),
        "Todo overflow must advertise its own shortcut"
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    );
    assert!(!app.transcript.detailed());
    for (width, height) in [(40, 12), (20, 8), (1, 1)] {
        render(&mut app, width, height);
    }
    let mut visible = String::new();
    for _ in 0..40 {
        visible.push_str(&render(&mut app, 90, 24));
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    for i in 0..30 {
        assert!(
            visible.contains(&format!("todo item {i:02}")),
            "missing todo {i}"
        );
    }
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    );
    assert!(app.panel.is_none());
    assert_eq!(app.input.lines(), ["keep draft"]);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    assert!(app.transcript.detailed());
}

#[test]
fn completed_todos_release_the_pinned_rows_after_updates_and_restore() {
    use crate::agent::event::{TodoState, TodoView};
    use crate::agent::plan::{TodoItem, TodoStatus};
    use crate::agent::work::Trace;

    let mut app = app();
    let history = "conversation line\n".repeat(30);
    app.push(EntryKind::User(history.clone()));
    let without_todos = render(&mut app, 80, 24);
    let todo = |status| TodoView {
        content: "review changes".into(),
        status,
    };

    handle_ui_event(&mut app, UiEvent::Todos(vec![todo(TodoState::InProgress)]));
    assert!(render(&mut app, 80, 24).contains("▾ 0/1"));
    handle_ui_event(&mut app, UiEvent::Todos(vec![todo(TodoState::Done)]));
    assert_eq!(render(&mut app, 80, 24), without_todos);

    handle_ui_event(
        &mut app,
        UiEvent::WorkRestored(vec![
            Trace::User(history),
            Trace::Todos(vec![TodoItem {
                content: "review changes".into(),
                status: TodoStatus::Done,
            }]),
        ]),
    );
    assert_eq!(render(&mut app, 80, 24), without_todos);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    );
    assert!(render(&mut app, 80, 24).contains("✓ review changes"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    handle_ui_event(&mut app, UiEvent::Todos(vec![todo(TodoState::Pending)]));
    assert!(render(&mut app, 80, 24).contains("▾ 0/1"));
}

#[test]
fn todo_panel_highlights_active_and_closes_without_losing_data() {
    use crate::agent::event::{TodoState, TodoView};
    let mut app = app();
    handle_ui_event(
        &mut app,
        UiEvent::Todos(vec![
            TodoView {
                content: "已完成项目".into(),
                status: TodoState::Done,
            },
            TodoView {
                content: "当前正在处理".into(),
                status: TodoState::InProgress,
            },
        ]),
    );
    let screen = render(&mut app, 90, 24);
    assert!(screen.contains("▾ 1/2"));
    assert!(screen.contains("◐ 当前正在处理"));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    );
    assert!(matches!(app.panel, Some(Panel::Todos { .. })));
    assert!(render(&mut app, 90, 24).contains("◐ 当前正在处理"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert!(render(&mut app, 90, 24).contains("▾ 1/2"));
    assert_eq!(panels::todos(&app).len(), 2);
}

#[test]
fn task_output_stop_and_panels_preserve_drafts_and_render_narrow() {
    use crate::agent::event::TaskState;
    let (session, mut commands) = SessionHandle::test_channel();
    let mut app = test_app(session);
    app.input.insert_str("keep me");
    controls::open_tasks(&mut app);
    assert!(matches!(commands.try_recv(), Ok(SessionCommand::ShowTasks)));
    handle_ui_event(
        &mut app,
        UiEvent::Tasks(vec![TaskView {
            id: 7,
            kind: "bash".into(),
            description: "sleep 30".into(),
            status: TaskState::Running,
            output: "full output".into(),
            elapsed_ms: 2000,
        }]),
    );
    assert!(render(&mut app, 90, 24).contains("#7 [bash] 进行中"));
    handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(render(&mut app, 90, 24).contains("full output"));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    );
    assert!(matches!(
        commands.try_recv(),
        Ok(SessionCommand::StopTask(7))
    ));
    for (width, height) in [(20, 8), (5, 3), (1, 1)] {
        render(&mut app, width, height);
    }
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.input.lines(), ["keep me"]);
    app.input = new_input(Lang::Zh);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE),
    );
    assert!(matches!(app.panel, Some(Panel::Help { .. })));
    for (width, height) in [(90, 24), (20, 8), (1, 1)] {
        render(&mut app, width, height);
    }
}
