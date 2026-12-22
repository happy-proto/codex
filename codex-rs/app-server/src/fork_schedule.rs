//! Durable scheduled turns on the managed daemon.
mod calendar;
mod store;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use anyhow::ensure;
use chrono::Utc;
use codex_app_server_protocol::AskForApproval;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ForkScheduleParams;
use codex_app_server_protocol::ForkScheduleResponse;
use codex_app_server_protocol::ForkScheduleStartParams;
use codex_app_server_protocol::ForkScheduleStartResponse;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ScheduleTarget;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadActiveFlag;
use codex_app_server_protocol::ThreadAttachmentAddParams;
use codex_app_server_protocol::ThreadAttachmentAddResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::TurnEnvironmentParams;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_remote_client::AppServerEvent;
use codex_app_server_remote_client::RemoteAppServerClient;
use codex_app_server_remote_client::RemoteAppServerConnectArgs;
use codex_app_server_remote_client::RemoteAppServerEndpoint;
use codex_app_server_remote_client::TypedRequestError;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_worktree::CreateWorktree;
use codex_worktree::WorktreeManager;
use codex_worktree::WorktreeSettings;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::store::Claimed;
use self::store::Outcome;
use self::store::Store;

pub(crate) struct Scheduler {
    store: Store,
    pub(crate) token: String,
    pub(crate) handoff: Mutex<()>,
    endpoint: RemoteAppServerEndpoint,
    home: PathBuf,
}

impl Scheduler {
    #[cfg(unix)]
    pub(crate) async fn open(home: &Path, socket_path: AbsolutePathBuf) -> Result<Self> {
        let store_path = {
            use sha2::Digest;
            let key = sha2::Sha256::digest(home.canonicalize()?.as_os_str().as_encoded_bytes());
            let directory =
                codex_uds::prepare_shared_daemon_data_directory()?.join(format!("{key:x}"));
            std::fs::create_dir_all(&directory)?;
            directory
        };
        Ok(Self {
            store: Store::open(&store_path).await?,
            handoff: Mutex::new(()),
            token: format!("{}{}", Uuid::now_v7(), Uuid::now_v7()),
            endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
            home: home.to_path_buf(),
        })
    }

    #[cfg(not(unix))]
    pub(crate) async fn open(_home: &Path, _socket_path: AbsolutePathBuf) -> Result<Self> {
        anyhow::bail!("scheduled execution requires Unix daemon data isolation");
    }

    pub(crate) async fn request(&self, params: ForkScheduleParams) -> Result<ForkScheduleResponse> {
        let _handoff = if matches!(
            params,
            ForkScheduleParams::List
                | ForkScheduleParams::Pending { .. }
                | ForkScheduleParams::Runs { .. }
        ) {
            None
        } else {
            Some(self.handoff.lock().await)
        };
        let (schedules, runs) = self.store.request(params).await?;
        Ok(ForkScheduleResponse {
            schedules,
            runs,
            execution_host: gethostname::gethostname().to_string_lossy().into_owned(),
        })
    }

    pub(crate) async fn is_current(&self, run_id: &str) -> Result<bool> {
        self.store.still_current(run_id).await
    }

    pub(crate) async fn handoff_target(
        &self,
        run_id: &str,
        thread_id: &str,
        preflight: bool,
    ) -> Result<Option<ScheduleTarget>> {
        self.store
            .handoff_target(run_id, thread_id, preflight)
            .await
    }

    pub(crate) async fn record_submission(
        &self,
        run_id: &str,
        turn_id: Option<&str>,
    ) -> Result<()> {
        self.store.record_submission(run_id, turn_id).await
    }

    pub(crate) async fn serve(
        self: Arc<Self>,
        shutdown: CancellationToken,
        turn_admission: crate::turn_admission::TurnAdmission,
        active_workers: tokio::sync::watch::Sender<usize>,
    ) {
        const POLL_SECONDS: i64 = 5;
        let mut timer = tokio::time::interval(Duration::from_secs(POLL_SECONDS as u64));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut runs = JoinSet::new();
        let mut last_poll = None;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = runs.join_next(), if !runs.is_empty() => {
                    active_workers.send_replace(runs.len());
                    if let Err(error) = result {
                        tracing::warn!(%error, "scheduled worker task failed");
                    }
                }
                _ = timer.tick() => {
                    let Ok(_permit) = turn_admission.admit() else { continue };
                    let now = Utc::now().timestamp();
                    let online_since = last_poll.filter(|last| (0..=2 * POLL_SECONDS).contains(&(now - last)));
                    if let Err(error) = self.store.capture_due(now, online_since).await {
                        tracing::warn!(%error, "could not enqueue due schedules");
                        continue;
                    }
                    last_poll = Some(now);
                    for _ in runs.len()..4 {
                        let run = match self.store.claim(now).await {
                            Ok(Some(run)) => run,
                            Ok(None) => break,
                            Err(error) => {
                                tracing::warn!(%error, "could not claim scheduled work");
                                break;
                            }
                        };
                        let scheduler = Arc::clone(&self);
                        runs.spawn(async move { scheduler.run(run).await });
                    }
                    active_workers.send_replace(runs.len());
                }
            }
        }
    }

    async fn run(&self, run: Claimed) {
        let outcome = match tokio::time::timeout(Duration::from_secs(7200), self.execute(&run)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => Outcome {
                status: "failed",
                detail: Some(error.to_string()),
                pause: matches!(&run.definition.target, ScheduleTarget::New { worktree: true, .. }),
                stop: false,
            },
            Err(_) => Outcome {
                status: "interrupted",
                detail: Some("Timed out waiting for a result. Inspect the linked session before running again.".to_string()),
                pause: true,
                stop: false,
            },
        };
        while let Err(error) = self.store.finish(&run.id, outcome.clone()).await {
            tracing::warn!(%error, run_id = %run.id, "retrying scheduled run outcome write");
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn execute(&self, run: &Claimed) -> Result<Outcome> {
        let client = RemoteAppServerConnectArgs {
            endpoint: self.endpoint.clone(),
            client_name: "codex-scheduler".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            required_human_approval: false,
            experimental_api: true,
            mcp_server_openai_form_elicitation: false,
            opt_out_notification_methods: Vec::new(),
            channel_capacity: 256,
        };
        let mut app = RemoteAppServerClient::connect(client).await?;
        let handle = app.request_handle();
        // Poll events during setup as well. A fast turn may finish before its start response.
        let submitting_thread = OnceLock::new();
        let submission = self.submit(run, &handle, &submitting_thread);
        tokio::pin!(submission);
        let mut early_events = Vec::new();
        let mut overflowed = false;
        let (thread_id, turn_id) = loop {
            tokio::select! {
                biased;
                result = &mut submission => match result? {
                    Submitted::Started { thread_id, turn_id } => break (thread_id, turn_id),
                    Submitted::Busy => return Ok(outcome("deferred", "The daemon or target session is busy.")),
                    Submitted::Cancelled => return Ok(outcome("cancelled", "The schedule changed before the turn started.")),
                    Submitted::Uncertain(error) => return Ok(Outcome {
                        pause: true,
                        ..outcome("interrupted", &error)
                    }),
                    Submitted::Unavailable => return Ok(Outcome {
                        pause: true,
                        ..outcome("failed", "The target session is missing or archived.")
                    }),
                },
                event = app.next_event() => {
                    let Some(event) = event else {
                        return Ok(uncertain("Scheduler connection closed during setup. Inspect the linked session before resuming."));
                    };
                    if submitting_thread.get().is_some_and(|thread| relevant(&event, thread)) {
                        if early_events.len() < 1024 {
                            early_events.push(event);
                        } else {
                            overflowed = true;
                        }
                    }
                }
            }
        };

        let mut response = None;
        let mut needs_attention = false;
        let mut started = false;
        let mut events = early_events.into_iter();
        loop {
            let event = match events.next() {
                Some(event) => event,
                None if overflowed => {
                    return Ok(uncertain(
                        "The scheduler lost events during turn submission. Inspect the linked session.",
                    ));
                }
                None => app
                    .next_event()
                    .await
                    .unwrap_or(AppServerEvent::Disconnected {
                        message: "Scheduler connection closed. Inspect the linked session."
                            .to_string(),
                    }),
            };
            match event {
                AppServerEvent::ServerNotification(notification) => match *notification {
                    ServerNotification::TurnStarted(event)
                        if event.thread_id == thread_id && event.turn.id == turn_id =>
                    {
                        started = true;
                    }
                    ServerNotification::ThreadStatusChanged(event)
                        if started && event.thread_id == thread_id =>
                    {
                        if let ThreadStatus::Active { active_flags } = event.status {
                            needs_attention |= active_flags.iter().any(|flag| {
                                matches!(
                                    flag,
                                    ThreadActiveFlag::WaitingOnApproval
                                        | ThreadActiveFlag::WaitingOnUserInput
                                )
                            });
                        }
                    }
                    ServerNotification::ItemCompleted(item)
                        if item.thread_id == thread_id && item.turn_id == turn_id =>
                    {
                        if let ThreadItemPayload::AgentMessage { text, .. } = item.item.payload {
                            response = Some(text);
                        }
                    }
                    ServerNotification::TurnCompleted(event)
                        if event.thread_id == thread_id && event.turn.id == turn_id =>
                    {
                        if event.turn.status == TurnStatus::Completed {
                            let final_text = event
                                .turn
                                .item_payloads()
                                .rev()
                                .find_map(|item| match item {
                                    ThreadItemPayload::AgentMessage { text, .. } => {
                                        Some(text.as_str())
                                    }
                                    _ => None,
                                })
                                .or(response.as_deref());
                            let stop = run.definition.stop_when.is_some()
                                && final_text
                                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                                    .and_then(|value| value.get("stop").and_then(Value::as_bool))
                                    == Some(true);
                            return Ok(Outcome {
                                status: if needs_attention {
                                    "needsAttention"
                                } else {
                                    "completed"
                                },
                                detail: if stop {
                                    Some(
                                        "The turn reported that the stop condition was met."
                                            .to_string(),
                                    )
                                } else {
                                    needs_attention.then(|| {
                                        "The turn requested interactive input or approval."
                                            .to_string()
                                    })
                                },
                                pause: needs_attention,
                                stop,
                            });
                        }
                        return Ok(Outcome {
                            status: if event.turn.status == TurnStatus::Interrupted {
                                "interrupted"
                            } else {
                                "failed"
                            },
                            detail: event.turn.error.map(|error| error.message),
                            pause: needs_attention,
                            stop: false,
                        });
                    }
                    _ => {}
                },
                AppServerEvent::ServerRequest(request)
                    if belongs_to(&request, &thread_id, &turn_id) =>
                {
                    if reject_request(&handle, &request).await.is_err() {
                        return Ok(uncertain(
                            "Could not reject a request for interactive input. Inspect the linked session.",
                        ));
                    }
                    needs_attention = true;
                }
                AppServerEvent::Disconnected { message } => {
                    return Ok(uncertain(&message));
                }
                AppServerEvent::Lagged { .. } => {
                    return Ok(uncertain(
                        "The scheduler lost turn events. Inspect the linked session.",
                    ));
                }
                _ => {}
            }
        }
    }

    async fn submit(
        &self,
        run: &Claimed,
        app: &codex_app_server_remote_client::RemoteAppServerRequestHandle,
        submitting_thread: &OnceLock<String>,
    ) -> Result<Submitted> {
        let definition = &run.definition;
        let thread_id = match &definition.target {
            ScheduleTarget::New { cwd, worktree } => {
                // Let management operations linearize either before checkout creation
                // or after the prepared thread and worktree have been recorded.
                let mut preparing = Some(self.handoff.lock().await);
                if !self.is_current(&run.id).await? {
                    return Ok(Submitted::Cancelled);
                }
                let checkout = if *worktree {
                    let source_cwd = PathBuf::from(cwd);
                    let config = codex_core::config::ConfigBuilder::default()
                        .codex_home(self.home.clone())
                        .fallback_cwd(Some(source_cwd.clone()))
                        .build()
                        .await?;
                    ensure!(
                        config.active_project.is_trusted(),
                        "scheduled worktrees require a trusted source project"
                    );
                    let host = codex_core::config::load_config_toml_with_layer_stack(
                        &self.home,
                        None,
                        Vec::new(),
                        codex_config::ConfigLoadOptions::default(),
                    )
                    .await?;
                    let manager = WorktreeManager::new(WorktreeSettings::for_cli(
                        &self.home,
                        host.config_toml.desktop.as_ref(),
                    )?);
                    let create = manager.clone();
                    let existing_path = run.workspace_path.clone();
                    if existing_path.is_none() {
                        self.store.begin_worktree_allocation(&run.id).await?;
                    }
                    Some((
                        manager,
                        tokio::task::spawn_blocking(move || {
                            if let Some(path) = existing_path {
                                return create
                                    .list(&source_cwd)?
                                    .into_iter()
                                    .find(|checkout| {
                                        checkout.cwd.canonicalize().ok().as_ref()
                                            == Some(&PathBuf::from(&path))
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "prepared worktree is no longer available at {path}"
                                        )
                                    });
                            }
                            let base = codex_worktree::default_worktree_base(&source_cwd)?;
                            create.create(&CreateWorktree {
                                source_cwd,
                                base: Some(base),
                            })
                        })
                        .await??,
                    ))
                } else {
                    None
                };
                let requested_cwd = match &checkout {
                    Some((_, checkout)) => {
                        let cwd =
                            AbsolutePathBuf::from_absolute_path(checkout.cwd.canonicalize()?)?;
                        self.store.checkout(&run.id, cwd.as_path()).await?;
                        cwd
                    }
                    None => AbsolutePathBuf::from_absolute_path(cwd)?,
                };
                let cwd = requested_cwd
                    .as_path()
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("working directory is not valid UTF-8"))?
                    .to_string();
                let profile =
                    (!*worktree).then(|| BUILT_IN_PERMISSION_PROFILE_READ_ONLY.to_string());
                let sandbox =
                    worktree.then_some(codex_app_server_protocol::SandboxMode::WorkspaceWrite);
                let config = worktree.then(|| {
                    std::collections::HashMap::from([(
                        "sandbox_workspace_write".to_string(),
                        json!({
                            "writable_roots": [],
                            "exclude_tmpdir_env_var": true,
                            "exclude_slash_tmp": true,
                            "network_access": false,
                        }),
                    )])
                });
                let thread = if let Some(id) = &run.thread_id {
                    // This request takes the thread's RPC serial slot.
                    drop(preparing.take());
                    let resume = app
                        .request_typed::<ThreadResumeResponse>(ClientRequest::ThreadResume {
                            request_id: rpc_id(1),
                            params: ThreadResumeParams {
                                thread_id: id.clone(),
                                exclude_turns: true,
                                cwd: Some(cwd.clone()),
                                permissions: profile.clone(),
                                sandbox,
                                config: config.clone(),
                                runtime_workspace_roots: Some(vec![requested_cwd.clone().into()]),
                                approval_policy: Some(AskForApproval::Never),
                                ..Default::default()
                            },
                        })
                        .await;
                    match resume {
                        Ok(response) => response.thread.id,
                        Err(TypedRequestError::Server { source, .. }) if is_transient(&source) => {
                            return Ok(Submitted::Busy);
                        }
                        Err(error) => {
                            return Ok(Submitted::Uncertain(format!(
                                "Could not restore the prepared scheduled session {id}: {error}"
                            )));
                        }
                    }
                } else {
                    let response = app
                        .request_typed::<ThreadStartResponse>(ClientRequest::ThreadStart {
                            request_id: rpc_id(1),
                            params: ThreadStartParams {
                                cwd: Some(cwd),
                                ephemeral: Some(false),
                                environments: Some(vec![TurnEnvironmentParams {
                                    environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID
                                        .to_owned(),
                                    cwd: requested_cwd.clone().into(),
                                    runtime_workspace_roots: None,
                                }]),
                                permissions: profile.clone(),
                                sandbox,
                                config: config.clone(),
                                runtime_workspace_roots: Some(vec![requested_cwd.clone().into()]),
                                approval_policy: Some(AskForApproval::Never),
                                ..Default::default()
                            },
                        })
                        .await;
                    let response = match response {
                        Ok(response) => response,
                        Err(TypedRequestError::Server { source, .. }) if is_transient(&source) => {
                            return Ok(Submitted::Busy);
                        }
                        Err(error) => return Err(error.into()),
                    };
                    response.thread.id
                };
                self.store.link(&run.id, &thread, None).await?;
                drop(preparing);
                if let Some((manager, checkout)) = checkout {
                    let root = checkout.root.clone();
                    let owner = thread.clone();
                    tokio::task::spawn_blocking(move || manager.bind_thread(&root, &owner))
                        .await??;
                    let _: ThreadAttachmentAddResponse = app.request_typed(ClientRequest::ThreadAttachmentAdd {
                        request_id: rpc_id(2),
                        params: ThreadAttachmentAddParams {
                            thread_id: thread.clone(),
                            attachment_type: "worktree".to_string(),
                            identity_key: checkout.root.to_string_lossy().into_owned(),
                            payload: json!({"root":checkout.root, "workspaceRoot":checkout.cwd, "sourceCwd":checkout.source_cwd}),
                        },
                    }).await?;
                }
                thread
            }
            ScheduleTarget::Thread { id } => {
                self.store.link(&run.id, id, None).await?;
                let preflight = app
                    .request_typed::<ForkScheduleStartResponse>(ClientRequest::ForkScheduleStart {
                        request_id: rpc_id(0),
                        params: ForkScheduleStartParams {
                            token: self.token.clone(),
                            run_id: run.id.clone(),
                            preflight: true,
                            heartbeat: true,
                            thread_id: id.clone(),
                            prompt: String::new(),
                            output_schema: None,
                        },
                    })
                    .await;
                let preflight = match preflight {
                    Ok(response) => response,
                    Err(TypedRequestError::Server { source, .. }) if is_transient(&source) => {
                        return Ok(Submitted::Busy);
                    }
                    Err(error) => return Err(error.into()),
                };
                if preflight.cancelled {
                    return Ok(Submitted::Cancelled);
                }
                if preflight.unavailable {
                    return Ok(Submitted::Unavailable);
                }
                match app
                    .request_typed::<ThreadResumeResponse>(ClientRequest::ThreadResume {
                        request_id: rpc_id(1),
                        params: ThreadResumeParams {
                            thread_id: id.clone(),
                            exclude_turns: true,
                            ..Default::default()
                        },
                    })
                    .await
                {
                    Ok(response) if !response.thread.ephemeral => {}
                    Ok(_) => return Ok(Submitted::Unavailable),
                    Err(TypedRequestError::Server { source, .. }) if is_transient(&source) => {
                        return Ok(Submitted::Busy);
                    }
                    Err(TypedRequestError::Server { source, .. })
                        if source.message == format!("no rollout found for thread id {id}") => {}
                    Err(TypedRequestError::Server { source, .. })
                        if source
                            .message
                            .starts_with(&format!("session {id} is archived.")) =>
                    {
                        return Ok(Submitted::Unavailable);
                    }
                    Err(error) => return Err(error.into()),
                }
                id.clone()
            }
        };
        let heartbeat = matches!(&definition.target, ScheduleTarget::Thread { .. });
        let mut prompt = definition.prompt.clone();
        let output_schema = definition.stop_when.as_ref().map(|condition| {
            prompt.push_str(&format!(
                "\n\nReport the result and whether this schedule's stop condition is now satisfied. Stop condition: {condition}"
            ));
            json!({
                "type": "object",
                "properties": {"summary": {"type": "string"}, "stop": {"type": "boolean"}},
                "required": ["summary", "stop"],
                "additionalProperties": false
            })
        });
        if heartbeat {
            let timestamp = calendar::timestamp(Utc::now().timestamp());
            let name = serde_json::to_string(&definition.name)?;
            prompt = format!(
                "<heartbeat>\n  <automation_id>{}</automation_id>\n  <current_time_iso>{timestamp}</current_time_iso>\n  <instructions>\nScheduled task name: {name}\n\n{prompt}\n  </instructions>\n</heartbeat>\n",
                run.schedule_id,
            );
        }
        let _ = submitting_thread.set(thread_id.clone());
        let response = app
            .request_typed::<ForkScheduleStartResponse>(ClientRequest::ForkScheduleStart {
                request_id: rpc_id(3),
                params: ForkScheduleStartParams {
                    token: self.token.clone(),
                    run_id: run.id.clone(),
                    preflight: false,
                    heartbeat,
                    thread_id: thread_id.clone(),
                    prompt,
                    output_schema,
                },
            })
            .await;
        let response = match response {
            Ok(response) => response,
            Err(TypedRequestError::Server { source, .. }) if is_transient(&source) => {
                return Ok(Submitted::Busy);
            }
            Err(TypedRequestError::Server { source, .. })
                if source
                    .data
                    .as_ref()
                    .and_then(|data| data.get("reason"))
                    .and_then(Value::as_str)
                    == Some("scheduleOutcomeUnknown") =>
            {
                return Ok(Submitted::Uncertain(source.message));
            }
            Err(error @ TypedRequestError::Server { .. }) => return Err(error.into()),
            Err(error) => return Ok(Submitted::Uncertain(error.to_string())),
        };
        if response.cancelled {
            return Ok(Submitted::Cancelled);
        }
        if response.unavailable {
            return Ok(Submitted::Unavailable);
        }
        let Some(turn_id) = response.turn_id else {
            return Ok(Submitted::Busy);
        };
        Ok(Submitted::Started { thread_id, turn_id })
    }
}

enum Submitted {
    Started { thread_id: String, turn_id: String },
    Busy,
    Unavailable,
    Cancelled,
    Uncertain(String),
}

fn rpc_id(id: i64) -> RequestId {
    RequestId::Integer(id)
}

fn outcome(status: &'static str, detail: &str) -> Outcome {
    Outcome {
        status,
        detail: Some(detail.to_string()),
        pause: false,
        stop: false,
    }
}

fn relevant(event: &AppServerEvent, thread_id: &str) -> bool {
    match event {
        AppServerEvent::ServerNotification(notification) => match notification.as_ref() {
            ServerNotification::ItemCompleted(event) => {
                event.thread_id == thread_id
                    && matches!(event.item.payload, ThreadItemPayload::AgentMessage { .. })
            }
            ServerNotification::TurnCompleted(event) => event.thread_id == thread_id,
            ServerNotification::TurnStarted(event) => event.thread_id == thread_id,
            ServerNotification::ThreadStatusChanged(event) => event.thread_id == thread_id,
            _ => false,
        },
        AppServerEvent::ServerRequest(request) => {
            interactive_request_target(request).is_some_and(|(thread, _)| thread == thread_id)
        }
        AppServerEvent::Lagged { .. } | AppServerEvent::Disconnected { .. } => true,
        _ => false,
    }
}

fn uncertain(detail: &str) -> Outcome {
    Outcome {
        pause: true,
        ..outcome("interrupted", detail)
    }
}

fn is_transient(error: &JSONRPCErrorError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(Value::as_str)
        == Some("serverShuttingDown")
        || error.message == "Workspace change in progress; retry when it completes"
        || (error.code == -32600
            && error
                .message
                .ends_with("is closing; retry thread/resume after the thread is closed"))
}

fn belongs_to(
    request: &codex_app_server_protocol::ServerRequest,
    thread_id: &str,
    turn_id: &str,
) -> bool {
    interactive_request_target(request)
        .is_some_and(|(thread, turn)| thread == thread_id && turn == Some(turn_id))
}

fn interactive_request_target(
    request: &codex_app_server_protocol::ServerRequest,
) -> Option<(&str, Option<&str>)> {
    use codex_app_server_protocol::ServerRequest;
    let (thread, turn) = match request {
        ServerRequest::CommandExecutionRequestApproval { params, .. } => {
            (&params.thread_id, Some(&params.turn_id))
        }
        ServerRequest::FileChangeRequestApproval { params, .. } => {
            (&params.thread_id, Some(&params.turn_id))
        }
        ServerRequest::ToolRequestUserInput { params, .. } => {
            (&params.thread_id, Some(&params.turn_id))
        }
        ServerRequest::PermissionsRequestApproval { params, .. } => {
            (&params.thread_id, Some(&params.turn_id))
        }
        ServerRequest::McpServerElicitationRequest { params, .. } => {
            (&params.thread_id, params.turn_id.as_ref())
        }
        _ => return None,
    };
    Some((thread, turn.map(String::as_str)))
}

async fn reject_request(
    app: &codex_app_server_remote_client::RemoteAppServerRequestHandle,
    request: &codex_app_server_protocol::ServerRequest,
) -> Result<()> {
    app.reject_server_request(
        request.id().clone(),
        JSONRPCErrorError {
            code: -32600,
            message: "Scheduled execution does not collect human input.".to_string(),
            data: None,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outgoing_message::OutgoingEnvelope;
    use crate::outgoing_message::OutgoingMessageSender;
    use crate::transport::ConnectionId;
    use codex_app_server_protocol::DynamicToolCallParams;
    use codex_app_server_protocol::ServerRequestPayload;

    #[tokio::test]
    async fn scheduler_observers_do_not_serve_dynamic_tools() -> Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let outgoing =
            OutgoingMessageSender::new(tx, codex_analytics::AnalyticsEventsClient::disabled());
        let scheduler = ConnectionId(1);
        let frontend = ConnectionId(2);
        outgoing.register_scheduler_observer(scheduler).await;
        let request = || {
            ServerRequestPayload::DynamicToolCall(DynamicToolCallParams {
                supported_result_format: None,
                thread_id: Uuid::now_v7().to_string(),
                turn_id: Uuid::now_v7().to_string(),
                call_id: "call".to_string(),
                namespace: None,
                tool: "test".to_string(),
                arguments: json!({}),
            })
        };
        let (_, response) = outgoing
            .send_request_to_connections(Some(&[scheduler]), request(), None)
            .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), response)
                .await?
                .is_err()
        );
        assert!(rx.try_recv().is_err());

        let (_, _response) = outgoing
            .send_request_to_connections(Some(&[scheduler, frontend]), request(), None)
            .await;
        assert!(matches!(
            rx.try_recv()?,
            OutgoingEnvelope::ToConnection { connection_id, .. } if connection_id == frontend
        ));
        assert!(rx.try_recv().is_err());
        Ok(())
    }
}
