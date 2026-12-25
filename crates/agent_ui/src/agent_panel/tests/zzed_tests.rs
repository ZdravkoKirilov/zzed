use super::*;

#[gpui::test]
async fn test_zzed_fork_from_an_earlier_turn_uses_its_cursor(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new().with_supports_load_session(true);
    open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
    let source_session_id = active_session_id(&panel, &cx);
    let reply = |message_id: &'static str, cursor_id: &'static str| {
        vec![
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("done".into()).message_id(message_id),
            ),
            acp::SessionUpdate::CursorUpdate(
                acp::CursorUpdate::new(cursor_id)
                    .capabilities(
                        acp::CursorCapabilities::new().fork(acp::CursorForkCapabilities::new()),
                    )
                    .anchor(acp::CursorAnchor::AgentMessage(
                        acp::CursorMessageAnchor::new(message_id, acp::CursorAnchorPosition::After),
                    )),
            ),
        ]
    };
    connection.set_next_prompt_updates(reply("first", "after-first"));
    send_message(&panel, &mut cx);
    let thread = panel.read_with(&cx, |panel, cx| {
        panel
            .active_conversation_view()
            .and_then(|view| view.read(cx).root_thread(cx))
            .expect("thread")
    });
    let first_turn_end = thread.read_with(&cx, |thread, _| thread.entries().len() - 1);
    connection.set_next_prompt_updates(reply("second", "after-second"));
    send_message(&panel, &mut cx);

    // The fork opens through the workspace's agent panel.
    let workspace = panel.read_with(&cx, |panel, _| panel.workspace.clone());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        })
        .expect("workspace");
    panel.update_in(&mut cx, |panel, window, cx| {
        let agent = panel
            .active_conversation_view()
            .map(|view| view.read(cx).agent_key().clone())
            .expect("conversation view");
        zzed_fork_thread::fork_thread_at(
            &thread,
            first_turn_end,
            agent,
            panel.workspace.clone(),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(
        connection.fork_session_calls(),
        vec![(source_session_id.clone(), Some("after-first".into()))]
    );
    assert_eq!(
        active_session_id(&panel, &cx),
        format!("{source_session_id}-fork").into()
    );
}

#[gpui::test]
async fn test_zzed_tab_toggle_switches_between_kept_and_ephemeral(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let thread_id = active_thread_id(&panel, &cx);
    let workspace = panel.read_with(&cx, |panel, _| panel.workspace.clone());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            zzed_thread_tab::open_active_panel_thread_in_tab(workspace, window, cx);
        })
        .expect("workspace");
    cx.run_until_parked();
    let is_ephemeral =
        |cx: &VisualTestContext| cx.read(|cx| zzed_thread_tab::is_ephemeral(thread_id, cx));
    assert!(!is_ephemeral(&cx), "new tabs are kept");

    let toggle = cx
        .debug_bounds("ICON-CountdownTimer")
        .expect("the selected tab offers the toggle")
        .center();
    let click = |click_count: usize, cx: &mut VisualTestContext| {
        cx.simulate_event(gpui::MouseDownEvent {
            position: toggle,
            modifiers: Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position: toggle,
            modifiers: Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count,
        });
        cx.run_until_parked();
    };

    click(2, &mut cx);
    assert!(
        !is_ephemeral(&cx),
        "the second click of a double-click must not mark the chat for deletion"
    );
    click(1, &mut cx);
    assert!(is_ephemeral(&cx));
    click(1, &mut cx);
    assert!(!is_ephemeral(&cx));
}

#[gpui::test]
async fn test_zzed_continue_in_new_chat_dialog(cx: &mut TestAppContext) {
    use zzed_thread_tab::zzed_continue_thread::zzed_continue_dialog::{
        ContextTransfer, ContinueDialog,
    };

    let (panel, mut cx) = setup_panel(cx).await;
    cx.update(|_, cx| install_custom_agent("my-agent", cx));
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let (source_thread_id, source_agent) = panel.read_with(&cx, |panel, cx| {
        let view = panel
            .active_conversation_view()
            .expect("conversation view")
            .read(cx);
        (view.thread_id, view.agent_key().clone())
    });
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
        zzed_thread_tab::zzed_continue_thread::continue_panel_thread(
            workspace,
            &zzed_thread_tab::ContinueInNewThread::default(),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let dialog = workspace
        .update(&mut cx, |workspace, cx| {
            workspace.active_modal::<ContinueDialog>(cx)
        })
        .expect("the dialog opens");
    dialog.read_with(&cx, |dialog, _| {
        assert_eq!(dialog.agent, source_agent);
        assert_eq!(dialog.transfer, ContextTransfer::Transcript);
    });
    assert_eq!(
        active_thread_id(&panel, &cx),
        source_thread_id,
        "nothing starts until the dialog is confirmed"
    );

    let chosen_agent = Agent::from(project::AgentId::new("my-agent"));
    dialog.update(&mut cx, |dialog, cx| {
        dialog.agent = chosen_agent.clone();
        cx.notify();
    });
    cx.dispatch_action(menu::Confirm);
    cx.run_until_parked();
    panel.read_with(&cx, |panel, cx| {
        let view = panel
            .active_conversation_view()
            .expect("conversation view")
            .read(cx);
        assert_ne!(view.thread_id, source_thread_id);
        assert_eq!(*view.agent_key(), chosen_agent);
    });
}

#[gpui::test]
async fn test_zzed_current_thread_title_follows_the_last_focused_thread(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    let current_title = |cx: &VisualTestContext| {
        cx.read(|cx| zzed_thread_tab::current_thread_title(&workspace, cx))
    };
    let set_panel_title = |title: &'static str, cx: &mut VisualTestContext| {
        let thread = panel.read_with(cx, |panel, cx| {
            let view = panel.active_conversation_view().expect("conversation view");
            let thread_view = view.read(cx).active_thread().expect("loaded thread");
            thread_view.read(cx).thread.clone()
        });
        thread
            .update(cx, |thread, cx| thread.set_title(title.into(), cx))
            .detach();
        cx.run_until_parked();
    };

    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    assert_eq!(current_title(&cx), None, "an untitled thread has no name");

    set_panel_title("# Fix the\n`parser`", &mut cx);
    assert_eq!(current_title(&cx).as_deref(), Some("Fix the parser"));

    workspace.update_in(&mut cx, |workspace, window, cx| {
        zzed_thread_tab::open_active_panel_thread_in_tab(workspace, window, cx);
    });
    cx.run_until_parked();
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    set_panel_title("Panel thread", &mut cx);

    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.active_item(cx).expect("thread tab");
        workspace.activate_item(tab.as_ref(), true, true, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(current_title(&cx).as_deref(), Some("Fix the parser"));

    cx.update(|_, cx| zzed_thread_tab::note_panel_thread_focused(cx));
    assert_eq!(current_title(&cx).as_deref(), Some("Panel thread"));
}

#[gpui::test]
async fn test_zzed_review_prompts_go_to_the_chosen_thread(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    let composer_text = |view: &Entity<ConversationView>, cx: &VisualTestContext| {
        cx.read(|cx| {
            let thread_view = view.read(cx).active_thread().expect("loaded thread");
            thread_view.read(cx).message_editor.read(cx).text(cx)
        })
    };
    let ask = |prompt: &str, thread: Option<String>, cx: &mut VisualTestContext| {
        let action = git_ui::zzed_review_view::ZzedAskAgent {
            prompt: prompt.to_string(),
            thread,
        };
        workspace.update_in(cx, |workspace, window, cx| {
            zzed_thread_tab::ask_agent(workspace, &action, window, cx)
        });
        cx.run_until_parked();
    };

    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let tab_view = panel.read_with(&cx, |panel, _| {
        panel.active_conversation_view().expect("view").clone()
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        zzed_thread_tab::open_active_panel_thread_in_tab(workspace, window, cx);
    });
    cx.run_until_parked();
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let panel_view = panel.read_with(&cx, |panel, _| {
        panel.active_conversation_view().expect("view").clone()
    });
    workspace.update_in(&mut cx, |workspace, window, cx| {
        let tab = workspace.active_item(cx).expect("thread tab");
        workspace.activate_item(tab.as_ref(), true, true, window, cx);
    });
    cx.run_until_parked();

    let threads = cx.read(|cx| zzed_thread_tab::agent_threads(&workspace, cx));
    assert_eq!(threads.len(), 2);
    let current = threads
        .iter()
        .find(|thread| thread.is_current)
        .expect("a current thread");
    assert_ne!(current.key.as_ref(), "panel", "the focused tab is current");

    ask("Build chapters", None, &mut cx);
    assert_eq!(composer_text(&tab_view, &cx), "Build chapters");
    assert_eq!(composer_text(&panel_view, &cx), "");

    ask("Next chapter", Some("panel".to_string()), &mut cx);
    assert_eq!(composer_text(&panel_view, &cx), "Next chapter");
    assert_eq!(composer_text(&tab_view, &cx), "Build chapters");
}

#[gpui::test]
async fn test_zzed_discuss_a_pattern(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    workspace.update_in(&mut cx, |workspace, window, cx| {
        workspace.add_panel(panel.clone(), window, cx);
    });
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let style = cx.read(editor::zzed_explain::last_explain_style);
    let discuss = |thread: Option<&str>, cx: &mut VisualTestContext| {
        workspace.update_in(cx, |workspace, window, cx| {
            let thread = thread.map(str::to_string);
            crate::zzed_pattern_journal::discuss_pattern(workspace, "Saga", thread, window, cx)
        });
        cx.run_until_parked();
    };

    discuss(Some("panel"), &mut cx);
    let text = panel.read_with(&cx, |panel, cx| {
        let view = panel.active_conversation_view().expect("view").read(cx);
        let thread = view.active_thread().expect("loaded thread").read(cx);
        thread.message_editor.read(cx).text(cx)
    });
    assert!(
        text.starts_with("I'm learning the design pattern \"Saga\""),
        "{text}"
    );

    let count_tabs = |cx: &VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| workspace.items(cx).count())
    };
    let tabs = count_tabs(&cx);
    discuss(None, &mut cx);
    assert_eq!(count_tabs(&cx), tabs + 1);
    assert_eq!(
        cx.read(editor::zzed_explain::last_explain_style),
        style,
        "discussing doesn't change the style for explanations"
    );
}

#[gpui::test]
async fn test_zzed_explain_adds_a_chip_to_the_confirmed_chat(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_visible_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    let set_panel_title = |title: &'static str, cx: &mut VisualTestContext| {
        let thread = panel.read_with(cx, |panel, cx| {
            let view = panel.active_conversation_view().expect("view");
            let thread_view = view.read(cx).active_thread().expect("loaded thread");
            thread_view.read(cx).thread.clone()
        });
        thread
            .update(cx, |thread, cx| thread.set_title(title.into(), cx))
            .detach();
        cx.run_until_parked();
    };
    let panel_view = |cx: &VisualTestContext| {
        panel.read_with(cx, |panel, _| {
            panel.active_conversation_view().expect("view").clone()
        })
    };
    let composer_text = |view: &Entity<ConversationView>, cx: &VisualTestContext| {
        cx.read(|cx| {
            let thread_view = view.read(cx).active_thread().expect("loaded thread");
            thread_view.read(cx).message_editor.read(cx).text(cx)
        })
    };
    set_panel_title("Tab chat", &mut cx);
    let tab_view = panel_view(&cx);
    workspace.update_in(&mut cx, |workspace, window, cx| {
        zzed_thread_tab::open_active_panel_thread_in_tab(workspace, window, cx);
    });
    cx.run_until_parked();
    open_thread_with_custom_connection(&panel, StubAgentConnection::new(), &mut cx);
    set_panel_title("Panel chat", &mut cx);
    let panel_view = panel_view(&cx);
    cx.update(|_, cx| zzed_thread_tab::note_panel_thread_focused(cx));

    let action = editor::zzed_explain::ExplainCode {
        scope: Some(editor::zzed_explain::ExplainScope {
            prompt: "Explain the staged changes in this file:\n- a.rs".into(),
            label: "a.rs".into(),
        }),
        ..Default::default()
    };
    workspace.update_in(&mut cx, |workspace, window, cx| {
        zzed_thread_tab::zzed_explain::explain_code(workspace, &action, window, cx)
    });
    cx.run_until_parked();

    let click = |selector: &'static str, cx: &mut VisualTestContext| {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    };
    click("MENU_ITEM-Caveman", &mut cx);
    click("MENU_ITEM-Tab chat", &mut cx);
    assert_eq!(
        composer_text(&tab_view, &cx),
        "",
        "nothing before confirming"
    );
    click("zzed-ask-confirm", &mut cx);

    let text = composer_text(&tab_view, &cx);
    assert!(
        text.starts_with(
            "Explain the staged changes in this file:\n- a.rs\n\nExplain it caveman style"
        ),
        "{text}"
    );
    assert_eq!(composer_text(&panel_view, &cx), "");
    assert_eq!(cx.read(editor::zzed_explain::last_explain_style), "Caveman");
    assert!(
        cx.debug_bounds("zzed-ask-confirm").is_none(),
        "the menu closes"
    );
    let message_box = cx.read(|cx| {
        let thread_view = tab_view.read(cx).active_thread().expect("loaded thread");
        thread_view.read(cx).message_editor.focus_handle(cx)
    });
    assert!(
        cx.update(|window, cx| message_box.contains_focused(window, cx)),
        "the chat's message box is ready to send from"
    );
}

#[gpui::test]
async fn test_zzed_explain_text_selected_in_a_chat(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_visible_panel(cx).await;
    cx.update(|_, cx| zzed_thread_tab::init(cx));
    let workspace = panel
        .read_with(&cx, |panel, _| panel.workspace.upgrade())
        .expect("workspace");
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new("idempotent retries".into()),
    )]);
    open_thread_with_custom_connection(&panel, connection, &mut cx);
    send_message(&panel, &mut cx);
    cx.run_until_parked();
    let view = panel.read_with(&cx, |panel, _| {
        panel.active_conversation_view().expect("view").clone()
    });

    let count_tabs = |cx: &VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| workspace.items(cx).count())
    };
    let composer_text = |cx: &VisualTestContext| {
        cx.read(|cx| {
            let thread_view = view.read(cx).active_thread().expect("loaded thread");
            thread_view.read(cx).message_editor.read(cx).text(cx)
        })
    };
    let tabs = count_tabs(&cx);

    let bounds = cx
        .debug_bounds("message-content-1-0-0")
        .expect("agent reply");
    let position = bounds.origin + gpui::point(px(12.), bounds.size.height / 2.);
    cx.simulate_event(gpui::MouseDownEvent {
        position,
        button: gpui::MouseButton::Left,
        modifiers: gpui::Modifiers::default(),
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_up(
        position,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    let explain = cx.debug_bounds("explain-selection").expect("Explain");
    cx.simulate_click(explain.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    assert_eq!(composer_text(&cx), "", "nothing before picking a style");

    let style = cx.debug_bounds("MENU_ITEM-Simpler").expect("style picker");
    cx.simulate_click(style.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    let text = composer_text(&cx);
    assert!(
        text.starts_with("Explain this part of this chat:\n\n> idempotent\n\nExplain it simply"),
        "{text}"
    );
    assert!(
        cx.debug_bounds("MENU_ITEM-Simpler").is_none(),
        "the picker closes"
    );
    assert_eq!(count_tabs(&cx), tabs, "it stays in the same chat");
}
