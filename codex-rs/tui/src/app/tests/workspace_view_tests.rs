use super::*;
use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
use codex_app_server_protocol::AgentMessageDeltaNotification;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn workspace_parked_projection_keeps_the_foreground_terminal_title() {
    let (mut projection, _sender, _events, _ops) = make_chatwidget_manual_with_sender().await;
    projection.last_terminal_title = Some("foreground title".to_string());
    projection.park_view(crate::backend_id::BackendId::new().thread(ThreadId::new()));

    projection
        .clear_managed_terminal_title()
        .expect("parked projection leaves terminal title alone");
    projection.pre_draw_tick();

    assert_eq!(
        projection.last_terminal_title.as_deref(),
        Some("foreground title")
    );
}

#[tokio::test]
async fn workspace_retained_view_stream_and_history_stay_on_the_background_route() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) =
        Box::pin(super::view_routing_tests::live_app()).await?;
    let main_thread = ThreadId::new();
    let side_thread = ThreadId::new();
    app.bind_task_root(main_thread);
    app.bind_thread_view(Some(main_thread));
    let session = test_thread_session(main_thread, app.config.cwd.to_path_buf());
    app.chat_widget.handle_thread_session(session);

    let mut widget = super::view_routing_tests::widget(&app, &mut tui);
    widget.handle_thread_session(test_thread_session(
        side_thread,
        app.config.cwd.to_path_buf(),
    ));
    app.threads
        .side_threads
        .insert(side_thread, SideThreadState::new(main_thread));
    let key = app.thread_view_key(side_thread);
    app.insert_attached_widget(key, widget, app.task_root);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.transcript_cells = vec![plain_line_cell("foreground transcript")];
    app.thread_views.get_mut(key).unwrap().transcript_cells =
        vec![plain_line_cell("background history")];

    let db = codex_state::StateRuntime::init(app.config.sqlite_config().clone(), "test".into())
        .await
        .unwrap();
    let metadata = codex_state::ThreadMetadataBuilder::new(
        side_thread,
        app.config
            .codex_home
            .join("rollout-side.jsonl")
            .to_path_buf(),
        chrono::Utc::now(),
        codex_protocol::protocol::SessionSource::Cli,
    )
    .build("test");
    db.upsert_thread(&metadata).await.unwrap();
    db.save_generation_speed(
        side_thread,
        "side-turn",
        220,
        10_000_000,
        codex_state::GenerationSpeedCompletion {
            started_at: 10,
            completed_at: 14,
            duration_ms: 4000,
        },
    )
    .await
    .unwrap();
    let foreground_record = db
        .generation_speeds(side_thread)
        .await
        .unwrap()
        .remove("side-turn")
        .unwrap();
    app.chat_widget
        .generation_speeds
        .insert((main_thread, "foreground-turn".into()), foreground_record);
    app.refresh_parked_generation_speeds(side_thread).await;
    assert!(
        app.chat_widget
            .generation_speeds
            .contains_key(&(main_thread, "foreground-turn".into()))
    );
    assert_eq!(
        app.thread_views
            .get(key)
            .unwrap()
            .chat_widget
            .generation_speeds
            .get(&(side_thread, "side-turn".into()))
            .map(codex_state::GenerationSpeedRecord::tokens_per_second),
        Some(22.0)
    );

    // A delta updates the retained widget's source-backed stream while the foreground widget
    // and transcript continue to belong to the main thread.
    app.handle_background_notification(key, turn_started_notification(side_thread, "side-turn"));
    app.handle_background_notification(
        key,
        ServerNotification::ItemStarted(codex_app_server_protocol::ItemStartedNotification::new(
            side_thread.to_string(),
            "side-turn".into(),
            ThreadItemPayload::Reasoning {
                id: "side-reasoning".into(),
                summary: Vec::new(),
                content: Vec::new(),
            },
            0,
        )),
    );
    app.handle_background_notification(
        key,
        ServerNotification::ReasoningSummaryTextDelta(
            codex_app_server_protocol::ReasoningSummaryTextDeltaNotification {
                thread_id: side_thread.to_string(),
                turn_id: "side-turn".into(),
                item_id: "side-reasoning".into(),
                delta: "Inspecting the retained view route".into(),
                summary_index: 0,
            },
        ),
    );
    app.handle_background_notification(
        key,
        ServerNotification::ItemCompleted(
            codex_app_server_protocol::ItemCompletedNotification::new(
                side_thread.to_string(),
                "side-turn".into(),
                ThreadItemPayload::Reasoning {
                    id: "side-reasoning".into(),
                    summary: vec!["Inspecting the retained view route".into()],
                    content: Vec::new(),
                },
                None,
                0,
            ),
        ),
    );
    app.handle_background_notification(
        key,
        ServerNotification::AgentMessageDelta(AgentMessageDeltaNotification {
            thread_id: side_thread.to_string(),
            turn_id: "side-turn".to_string(),
            item_id: "side-answer".to_string(),
            delta: "live background answer".to_string(),
            delta_encoded: None,
        }),
    );
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let stream_text = app
        .thread_views
        .get(key)
        .unwrap()
        .chat_widget
        .active_cell_transcript_lines(/*width*/ 100)
        .unwrap_or_default()
        .iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        stream_text.contains("live background answer"),
        "{stream_text}"
    );
    assert_eq!(app.current_displayed_thread_id(), Some(main_thread));
    assert_eq!(app.transcript_cells.len(), 1);
    let reasoning = app
        .thread_views
        .get(key)
        .unwrap()
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.transcript_lines(120))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        reasoning
            .matches("Inspecting the retained view route")
            .count(),
        1,
        "{reasoning}"
    );

    app.handle_background_notification(
        key,
        ServerNotification::ItemCompleted(
            codex_app_server_protocol::ItemCompletedNotification::new(
                side_thread.to_string(),
                "side-turn".into(),
                ThreadItemPayload::AgentMessage {
                    file_environment: None,
                    id: "side-answer".into(),
                    text: "live background answer\nfinal background answer".into(),
                    intelligent_ui: None,
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                    moderation: None,
                },
                None,
                0,
            ),
        ),
    );
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let text = app
        .thread_views
        .get(key)
        .unwrap()
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.transcript_lines(120))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(text.matches("live background answer").count(), 1, "{text}");
    assert_eq!(text.matches("final background answer").count(), 1, "{text}");
    assert_eq!(app.transcript_cells.len(), 1);
    server.shutdown().await?;
    Ok(())
}
