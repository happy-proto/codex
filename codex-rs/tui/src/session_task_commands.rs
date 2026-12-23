use crate::app_server_session::inherit_thread_start_settings;
use crate::app_server_session::request_thread_start_with_history_fallback;
use crate::dynamic_tools::BackgroundConfig;
use crate::dynamic_tools::BackgroundModel;
use crate::dynamic_tools::background_turn_program;
use crate::dynamic_tools::prepare_delegated_prompt;
use crate::dynamic_tools::resume_delegation_target;
use crate::dynamic_tools::same_thread_id;
use crate::managed_worktree_tools::ManagedWorktreeTools;
use crate::worktree_startup::WorktreeSourceConfig;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::RemoteAppServerClient;
use codex_app_server_client::RemoteAppServerConnectArgs;
use codex_app_server_client::RemoteAppServerEndpoint;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::JSONRPCRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SandboxPolicy;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::TurnEnvironmentParams;
use codex_features::Features;
use codex_utils_home_dir::find_codex_home;
use codex_utils_path_uri::LegacyAppPathString;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::eyre;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

#[derive(Debug, clap::Subcommand)]
pub enum SessionTaskCommand {
    /// List recent sessions on the shared app-server.
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        archived: bool,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Read session status and one page of recent turns.
    Read {
        thread_id: String,
        #[arg(long, default_value_t = 5)]
        limit: u32,
        #[arg(long)]
        cursor: Option<String>,
        /// Use the same bounded turn summaries as the TUI task tool.
        #[arg(long)]
        summary: bool,
        #[arg(long, requires = "summary")]
        include_outputs: bool,
        #[arg(long, requires = "include_outputs")]
        max_output_chars_per_item: Option<usize>,
    },
    /// Send a delegated prompt and return its accepted turn.
    Send {
        thread_id: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Create a session using the calling session's settings and start a turn.
    Create {
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Start the new session in a managed worktree on the local daemon.
        #[arg(long)]
        worktree: bool,
        /// Base Git revision. Defaults to the repository's remote default branch.
        #[arg(long = "ref", requires = "worktree")]
        revision: Option<String>,
    },
    /// Fork a session without starting a turn.
    Fork { thread_id: Option<String> },
    /// Set a session's title.
    Rename {
        title: String,
        #[arg(long)]
        thread_id: Option<String>,
        #[arg(long)]
        only_if_unnamed: bool,
    },
    /// Archive a session.
    Archive { thread_id: String },
    /// Restore an archived session.
    Unarchive { thread_id: Option<String> },
    /// Wait until one of the sessions becomes idle or needs attention.
    Wait {
        #[arg(required = true, num_args = 1..=8)]
        thread_ids: Vec<String>,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(0..=300))]
        timeout_seconds: u64,
        /// Wait for a change since a previously returned poll cursor (THREAD_ID=CURSOR).
        #[arg(long, value_name = "THREAD_ID=CURSOR")]
        after: Vec<String>,
    },
    /// Create and attach a managed Git worktree to the current session.
    WorktreeCreate {
        /// Base Git revision. Defaults to the repository's remote default branch.
        #[arg(long = "ref")]
        revision: Option<String>,
    },
    /// List the current session's managed worktree attachments.
    WorktreeList {
        #[arg(long)]
        cursor: Option<String>,
    },
}

pub async fn run_session_task_command(
    command: SessionTaskCommand,
    endpoint: Option<RemoteAppServerEndpoint>,
) -> Result<Value> {
    let implicit = endpoint.is_none();
    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        None => {
            let home = find_codex_home()?;
            let socket_path =
                codex_app_server_client::app_server_control_socket_path(home.as_path())?;
            RemoteAppServerEndpoint::UnixSocket { socket_path }
        }
    };
    #[cfg(unix)]
    if implicit {
        let targets = route_targets(&command);
        if !targets.is_empty() || matches!(command, SessionTaskCommand::Create { .. }) {
            let sockets = crate::profile_server::sockets(find_codex_home()?.as_path())?;
            if !sockets.is_empty() {
                return run_routed(command, endpoint, sockets).await;
            }
        }
    }
    let app = connect(endpoint, implicit).await?;
    let mut client = TaskClient::new(&app, implicit);
    let result = client.execute(command).await;
    let _ = app.shutdown().await;
    result
}

async fn connect(
    endpoint: RemoteAppServerEndpoint,
    implicit: bool,
) -> Result<RemoteAppServerClient> {
    let args = RemoteAppServerConnectArgs {
        endpoint,
        client_name: "codex-task".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        required_human_approval: false,
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: crate::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };
    #[cfg(windows)]
    let connection = if implicit {
        RemoteAppServerClient::connect_local_daemon(args).await
    } else {
        RemoteAppServerClient::connect(args).await
    };
    #[cfg(not(windows))]
    let connection = RemoteAppServerClient::connect(args).await;
    connection.wrap_err_with(|| {
        if implicit {
            "could not reach the shared app-server; start the daemon or specify --remote"
        } else {
            "could not reach the selected app-server"
        }
    })
}

#[cfg(unix)]
fn route_targets(command: &SessionTaskCommand) -> &[String] {
    match command {
        SessionTaskCommand::Read { thread_id, .. } | SessionTaskCommand::Send { thread_id, .. } => {
            std::slice::from_ref(thread_id)
        }
        SessionTaskCommand::Wait { thread_ids, .. } => thread_ids.as_slice(),
        _ => &[],
    }
}

#[cfg(unix)]
async fn loaded(app: &RemoteAppServerClient) -> Result<Vec<String>> {
    let mut client = TaskClient::new(app, true);
    let mut cursor = None;
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    loop {
        let page: codex_app_server_protocol::ThreadLoadedListResponse = serde_json::from_value(
            client
                .rpc("thread/loaded/list", json!({"cursor": cursor}))
                .await?,
        )?;
        ids.extend(page.data);
        let Some(next) = page.next_cursor else {
            return Ok(ids);
        };
        if !seen.insert(next.clone()) {
            return Err(eyre!("repeated thread/loaded/list cursor"));
        }
        cursor = Some(next);
    }
}

#[cfg(unix)]
fn owner(pages: &[Vec<String>], target: &str) -> Result<Option<usize>> {
    let mut matches = pages.iter().enumerate().filter_map(|(i, page)| {
        page.iter()
            .any(|id| id == target || same_thread_id(id, target))
            .then_some(i)
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err(eyre!(
            "thread {target} is loaded on multiple local servers; specify --remote"
        ));
    }
    Ok(first)
}

// Only discovery is retriable. Keep each probed connection through turn/start:
// reconnecting by path after a lost reply could deliver the same message twice.
#[cfg(unix)]
async fn run_routed(
    command: SessionTaskCommand,
    default: RemoteAppServerEndpoint,
    sockets: Vec<codex_utils_absolute_path::AbsolutePathBuf>,
) -> Result<Value> {
    let home = find_codex_home()?.as_path().canonicalize()?;
    let RemoteAppServerEndpoint::UnixSocket { socket_path } = default else {
        return Err(eyre!("expected a local app-server socket"));
    };
    // A forward at the default address is not an implicitly trusted local peer.
    let shared = codex_app_server_client::verified_local_daemon_socket(socket_path.as_path())?;
    let endpoints = shared.iter().cloned().chain(sockets);
    let probes = futures::future::join_all(endpoints.map(|socket_path| {
        let home = &home;
        async move {
            let endpoint = RemoteAppServerEndpoint::UnixSocket { socket_path };
            let app =
                match tokio::time::timeout(Duration::from_secs(3), connect(endpoint, true)).await {
                    Ok(Ok(app)) => app,
                    Ok(Err(err))
                        if err.chain().any(|cause| {
                            cause.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                matches!(
                                    e.kind(),
                                    std::io::ErrorKind::ConnectionRefused
                                        | std::io::ErrorKind::NotFound
                                )
                            })
                        }) =>
                    {
                        return Ok(None);
                    }
                    Ok(Err(err)) => return Err(err),
                    Err(_) => return Err(eyre!("local server connection timed out")),
                };
            if app
                .codex_home()
                .and_then(|path| std::fs::canonicalize(path).ok())
                .as_ref()
                != Some(home)
            {
                return Err(eyre!("local server reported a different CODEX_HOME"));
            }
            let page = tokio::time::timeout(Duration::from_secs(3), loaded(&app))
                .await
                .map_err(|_| eyre!("local server discovery timed out"))??;
            Ok(Some((app, page)))
        }
    }))
    .await;
    let mut apps = Vec::new();
    let mut pages = Vec::new();
    let mut fallback = None;
    let mut incomplete = None;
    for (index, probe) in probes.into_iter().enumerate() {
        let (app, page) = match probe {
            Ok(Some(pair)) => pair,
            Ok(None) => continue,
            Err(err) => {
                incomplete = Some(err);
                continue;
            }
        };
        if index == 0 && shared.is_some() {
            fallback = Some(0);
        }
        pages.push(page);
        apps.push(app);
    }
    let result = async {
        // Creating a child resumes the source. Do it on its owning server.
        let source;
        let targets = if matches!(command, SessionTaskCommand::Create { .. }) {
            source = current_thread()?;
            std::slice::from_ref(&source)
        } else {
            route_targets(&command)
        };
        let mut routes = HashMap::new();
        let mut first = None;
        let mut loaded_target = false;
        for target in targets {
            let found = owner(&pages, target)?;
            // Partial discovery only permits reads of positively located targets.
            if let Some(err) = incomplete.as_ref()
                && (found.is_none()
                    || !matches!(
                        command,
                        SessionTaskCommand::Read { .. } | SessionTaskCommand::Wait { .. }
                    ))
            {
                return Err(eyre!("incomplete local server discovery: {err:#}"));
            }
            let index = found.or(fallback).ok_or_else(|| {
                eyre!("no loaded target and the shared app-server is unavailable")
            })?;
            if first.is_none() {
                first = Some(index);
                loaded_target = found.is_some();
            }
            routes.insert(
                target.clone(),
                AppServerRequestHandle::Remote(apps[index].request_handle()),
            );
        }
        let mut client =
            TaskClient::new(&apps[first.ok_or_else(|| eyre!("missing target"))?], true);
        client.routes = routes;
        client.loaded_target = loaded_target;
        if matches!(&command, SessionTaskCommand::Send { .. }) {
            let source = current_thread()?;
            if let Some(index) = owner(&pages, &source)? {
                client.source = Some(&apps[index]);
            }
        }
        client.execute(command).await
    }
    .await;
    futures::future::join_all(apps.into_iter().map(RemoteAppServerClient::shutdown)).await;
    result
}

struct TaskClient<'a> {
    app: &'a RemoteAppServerClient,
    request_id: i64,
    local_daemon: bool,
    routes: HashMap<String, AppServerRequestHandle>,
    source: Option<&'a RemoteAppServerClient>,
    loaded_target: bool,
}

impl TaskClient<'_> {
    fn new(app: &RemoteAppServerClient, local_daemon: bool) -> TaskClient<'_> {
        TaskClient {
            app,
            request_id: 0,
            local_daemon,
            routes: HashMap::new(),
            source: None,
            loaded_target: false,
        }
    }

    fn handle(&self) -> AppServerRequestHandle {
        AppServerRequestHandle::Remote(self.app.request_handle())
    }

    async fn local_worktree_service(&self) -> Result<ManagedWorktreeTools> {
        if !self.local_daemon {
            return Err(eyre!("managed worktrees require the local app-server"));
        }
        ManagedWorktreeTools::for_home(find_codex_home()?, Default::default())
            .await
            .map_err(|error| eyre!("{error:#}"))
    }

    async fn allocate_worktree(
        &mut self,
        thread_id: &str,
        revision: Option<String>,
    ) -> Result<(ManagedWorktreeTools, codex_worktree::ManagedWorktree)> {
        let service = self.local_worktree_service().await?;
        let cwd = service
            .source_cwd(&self.handle(), thread_id)
            .await
            .map_err(|error| eyre!("{error}"))?;
        let config = self.rpc("config/read", json!({"cwd": cwd})).await?;
        if let Some(projects) = config["config"]
            .get("projects")
            .filter(|entry| entry.is_object())
        {
            // Use the app-server's effective project trust as well as the local configuration.
            let source = WorktreeSourceConfig {
                cli_overrides: vec![(
                    "projects".to_owned(),
                    toml::Value::try_from(projects.clone())?,
                )],
                options: Default::default(),
            };
            if source
                .source_is_untrusted(&find_codex_home()?, &cwd)
                .await?
            {
                return Err(eyre!("Source project is explicitly untrusted"));
            }
        }
        let checkout = service
            .allocate(cwd, revision)
            .await
            .map_err(|error| eyre!("{error}"))?;
        Ok((service, checkout))
    }

    async fn task_snapshot(&self, tool: &str, arguments: Value) -> Result<Value> {
        // The daemon exposes the same state through RPC; refresh on the shared polling interval.
        let (_sender, updates) = tokio::sync::broadcast::channel(1);
        crate::dynamic_tools::execute_inner(
            self.handle(),
            &self.handle(),
            DynamicToolCallParams {
                supported_result_format: None,
                thread_id: std::env::var("CODEX_THREAD_ID").unwrap_or_default(),
                turn_id: String::new(),
                call_id: Uuid::new_v4().to_string(),
                namespace: Some(crate::dynamic_tools::NAMESPACE.to_owned()),
                tool: tool.to_owned(),
                arguments,
            },
            Default::default(),
            Default::default(),
            updates,
            None,
            &self.routes,
        )
        .await
        .map_err(|error| eyre!("{error}"))
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_id += 1;
        self.app
            .request_handle()
            .request_json_rpc(JSONRPCRequest {
                id: RequestId::Integer(self.request_id),
                method: method.to_string(),
                params: Some(params),
                trace: None,
            })
            .await
            .wrap_err_with(|| format!("{method}: connection lost before receiving a reply"))?
            .map_err(|err| eyre!("{method}: {} ({})", err.message, err.code))
    }

    async fn read(&mut self, thread_id: &str) -> Result<Value> {
        self.rpc(
            "thread/read",
            json!({"threadId": thread_id, "includeTurns": false}),
        )
        .await
    }

    async fn start_turn(
        &mut self,
        thread_id: &str,
        tool: &str,
        prompt: String,
        model: Option<String>,
        sandbox_policy: Option<&SandboxPolicy>,
        program: Option<codex_app_server_protocol::CyberAccessProgram>,
    ) -> Result<Value> {
        let result = self
            .rpc(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [],
                    "model": model,
                    "sandboxPolicy": sandbox_policy,
                    "cyberAccessProgram": program,
                    "toolOutput": {
                        "name": tool,
                        "kind": "delegation",
                        "namespace": crate::dynamic_tools::NAMESPACE,
                        "output": prompt,
                        "retain": true
                    }
                }),
            )
            .await?;
        let turn = &result["turn"];
        if turn["id"].as_str().is_none() {
            return Err(eyre!(
                "turn/start did not return a turn ID for thread {thread_id}"
            ));
        }
        Ok(json!({"threadId": thread_id, "turn": turn}))
    }

    async fn execute(&mut self, command: SessionTaskCommand) -> Result<Value> {
        use SessionTaskCommand::*;
        match command {
            List {
                limit,
                archived,
                cursor,
            } => {
                let mut page = self
                    .rpc(
                        "thread/list",
                        json!({
                            "limit": limit,
                            "archived": archived,
                            "cursor": cursor,
                            "sortKey": "updated_at",
                            "currentAccountOnly": true,
                            "useStateDbOnly": true,
                            "modelProviders": []
                        }),
                    )
                    .await?;
                page["navigationHint"] = json!(crate::dynamic_tools::THREAD_NAVIGATION_HINT);
                Ok(page)
            }
            Read {
                thread_id,
                limit,
                cursor,
                summary,
                include_outputs,
                max_output_chars_per_item,
            } => {
                if summary {
                    return self
                        .task_snapshot(
                            "read_thread",
                            json!({
                                "threadId": thread_id,
                                "turnLimit": limit,
                                "cursor": cursor,
                                "includeOutputs": include_outputs,
                                "maxOutputCharsPerItem": max_output_chars_per_item
                            }),
                        )
                        .await;
                }
                let mut result = self.read(&thread_id).await?;
                result["turnsPage"] = self
                    .rpc(
                        "thread/turns/list",
                        json!({
                            "threadId": thread_id,
                            "limit": limit,
                            "cursor": cursor,
                            "itemsView": "full"
                        }),
                    )
                    .await?;
                Ok(result)
            }
            Send {
                thread_id,
                prompt,
                model,
            } => {
                let source = current_thread()?;
                if same_thread_id(&source, &thread_id) {
                    return Err(eyre!("send requires a different target session"));
                }
                if model.as_deref().is_some_and(str::is_empty) {
                    return Err(eyre!("model must not be empty"));
                }
                let prompt =
                    prepare_delegated_prompt(&source, &prompt).map_err(|err| eyre!(err))?;
                if let Some(app) = self.source {
                    TaskClient::new(app, true).read(&source).await?;
                } else {
                    self.read(&source).await?;
                }
                let mut target =
                    serde_json::from_value::<ThreadReadResponse>(self.read(&thread_id).await?)?
                        .thread;
                // A loaded thread can accept a turn before it has a rollout to resume.
                if target.ephemeral
                    || !matches!(
                        target.status,
                        ThreadStatus::Idle | ThreadStatus::Active { .. }
                    )
                {
                    if self.loaded_target {
                        return Err(eyre!(
                            "target is no longer available for delegation; inspect its status before retrying"
                        ));
                    }
                    let (_, resumed) =
                        resume_delegation_target(&self.handle(), &thread_id, /*config*/ None)
                            .await
                            .map_err(|err| eyre!(err))?;
                    let saved = target;
                    target = resumed.thread;
                    target.attached_to_thread_id =
                        target.attached_to_thread_id.or(saved.attached_to_thread_id);
                    target.daybreak_enabled = target.daybreak_enabled.or(saved.daybreak_enabled);
                    target.model = Some(resumed.model);
                    target.model_provider = resumed.model_provider;
                }
                let program = background_turn_program(
                    &Features::with_defaults(),
                    &self.handle(),
                    &target,
                    BackgroundModel {
                        model: model
                            .as_deref()
                            .or(target.model.as_deref())
                            .unwrap_or_default(),
                        provider: &target.model_provider,
                        supports_selector: false,
                    },
                    target.daybreak_enabled,
                    BackgroundConfig::Resumed(&target.cwd),
                )
                .await
                .map_err(|err| eyre!(err))?;
                self.start_turn(
                    &thread_id,
                    "send_message_to_thread",
                    prompt,
                    model,
                    /*sandbox_policy*/ None,
                    program,
                )
                .await
            }
            Create {
                prompt,
                title,
                model,
                worktree,
                revision,
            } => {
                if title
                    .as_deref()
                    .is_some_and(|title| title.trim().is_empty())
                {
                    return Err(eyre!("title must not be empty"));
                }
                let source_id = current_thread()?;
                let prompt =
                    prepare_delegated_prompt(&source_id, &prompt).map_err(|err| eyre!(err))?;
                let (thread, source) =
                    resume_delegation_target(&self.handle(), &source_id, /*config*/ None)
                        .await
                        .map_err(|error| eyre!(error))?;
                if thread.ephemeral {
                    return Err(eyre!(
                        "ephemeral sessions cannot create inspectable background sessions"
                    ));
                }
                let mut params = ThreadStartParams {
                    cwd: Some(thread.cwd.as_str().to_owned()),
                    model_provider: Some(thread.model_provider),
                    project_id: thread.project_id,
                    history_mode: (thread.history_mode == ThreadHistoryMode::Paginated)
                        .then_some(ThreadHistoryMode::Paginated),
                    ..Default::default()
                };
                let turn_params = inherit_thread_start_settings(&mut params, source)
                    .map_err(|error| eyre!(error))?;
                if let Some(model) = model {
                    params.model = Some(model);
                }
                let checkout = if worktree {
                    let (service, checkout) = self.allocate_worktree(&source_id, revision).await?;
                    let cwd = checkout.cwd.to_str().ok_or_else(|| {
                        eyre!(
                            "worktree path is not valid UTF-8: {}",
                            checkout.cwd.display()
                        )
                    })?;
                    params.cwd = Some(cwd.to_owned());
                    params.environments = Some(vec![TurnEnvironmentParams {
                        environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
                        cwd: LegacyAppPathString::from_path(checkout.cwd.as_path()),
                        runtime_workspace_roots: None,
                    }]);
                    Some((service, checkout))
                } else {
                    None
                };
                let features = Features::with_defaults();
                let config = crate::dynamic_tools::background_defaults(
                    &features,
                    &self.handle(),
                    thread.cwd.as_path(),
                    &mut params,
                )
                .await
                .map_err(|err| eyre!(err))?;
                let daybreak = params.daybreak_enabled;
                let (started, _, _) = request_thread_start_with_history_fallback(
                    &self.handle(),
                    RequestId::String(Uuid::new_v4().to_string()),
                    params,
                )
                .await
                .wrap_err_with(|| {
                    checkout.as_ref().map_or_else(
                        || "could not confirm session creation".to_owned(),
                        |(_, checkout)| {
                            format!(
                                "checkout retained at {}; inspect sessions before retrying",
                                checkout.root.display()
                            )
                        },
                    )
                })?;
                let id = started.thread.id.as_str();
                let attachment = if let Some((service, checkout)) = checkout {
                    if started.cwd.as_path() != checkout.cwd.as_path() {
                        return Err(eyre!(
                            "thread {id} started outside the requested worktree; checkout retained at {}",
                            checkout.root.display()
                        ));
                    }
                    Some(
                        service
                            .attach(&self.handle(), id.to_owned(), checkout)
                            .await,
                    )
                } else {
                    None
                };
                let program = background_turn_program(
                    &features,
                    &self.handle(),
                    &started.thread,
                    BackgroundModel {
                        model: &started.model,
                        provider: &started.model_provider,
                        supports_selector: false,
                    },
                    started.thread.daybreak_enabled.or(daybreak),
                    config,
                )
                .await
                .map_err(|err| eyre!("created thread {id} without starting a turn: {err}"))?;
                let mut warnings = Vec::new();
                if let Some(title) = title
                    && let Err(err) = self
                        .rpc("thread/name/set", json!({"threadId": id, "name": title}))
                        .await
                {
                    warnings.push(err.to_string());
                }
                let mut result = self
                    .start_turn(
                        id,
                        "create_thread",
                        prompt,
                        /*model*/ None,
                        turn_params.sandbox_policy.as_ref(),
                        program,
                    )
                    .await
                    .wrap_err_with(|| {
                        format!("created thread {id}; could not confirm its first turn")
                    })?;
                if let Some(attachment) = attachment {
                    result["worktree"] = attachment;
                }
                if !warnings.is_empty() {
                    result["warnings"] = json!(warnings);
                }
                Ok(result)
            }
            Fork { thread_id } => {
                let thread_id = thread_id.map_or_else(current_thread, Ok)?;
                self.task_snapshot("fork_thread", json!({"threadId": thread_id}))
                    .await
            }
            Rename {
                thread_id,
                title,
                only_if_unnamed,
            } => {
                let id = thread_id.map_or_else(current_thread, Ok)?;
                if title.trim().is_empty() {
                    return Err(eyre!("title must not be empty"));
                }
                if only_if_unnamed
                    && let Some(name) = self.read(&id).await?["thread"]["name"].as_str()
                {
                    return Ok(json!({"threadId": id, "title": name, "updated": false}));
                }
                self.rpc(
                    "thread/name/set",
                    json!({"threadId": id, "name": title.trim()}),
                )
                .await?;
                Ok(json!({"threadId": id, "title": title.trim(), "updated": true}))
            }
            Archive { thread_id } => {
                self.task_snapshot(
                    "set_thread_archived",
                    json!({"threadId": thread_id, "archived": true}),
                )
                .await
            }
            Unarchive { thread_id } => {
                let thread_id = thread_id.map_or_else(current_thread, Ok)?;
                self.task_snapshot(
                    "set_thread_archived",
                    json!({"threadId": thread_id, "archived": false}),
                )
                .await
            }
            Wait {
                thread_ids,
                timeout_seconds,
                after,
            } => {
                let mut cursors = std::collections::HashMap::new();
                for entry in &after {
                    let (id, cursor) = entry
                        .split_once('=')
                        .ok_or_else(|| eyre!("--after requires THREAD_ID=CURSOR"))?;
                    if cursor.is_empty()
                        || !thread_ids.iter().any(|target| target == id)
                        || cursors.insert(id, cursor).is_some()
                    {
                        return Err(eyre!(
                            "each --after must name a distinct target and its cursor"
                        ));
                    }
                }
                let targets: Vec<_> = thread_ids
                    .iter()
                    .map(|id| json!({"threadId": id, "afterCursor": cursors.get(id.as_str())}))
                    .collect();
                let deadline = Instant::now() + Duration::from_secs(timeout_seconds);
                let mut result = loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let timeout_ms = remaining.as_millis().min(120_000) as u64;
                    let result = self
                        .task_snapshot(
                            "wait_threads",
                            json!({
                                "targets": targets,
                                "timeoutMs": timeout_ms,
                            }),
                        )
                        .await?;
                    if result["timedOut"] != true || remaining <= Duration::from_secs(120) {
                        break result;
                    }
                };
                result["threads"] =
                    json!(result["polls"].as_array().into_iter().flatten().map(|poll| {
                    json!({"threadId": poll["thread"]["id"], "status": poll["thread"]["status"]})
                }).collect::<Vec<_>>());
                Ok(result)
            }
            WorktreeCreate { revision } => {
                let thread_id = current_thread()?;
                let (service, checkout) = self.allocate_worktree(&thread_id, revision).await?;
                Ok(service.attach(&self.handle(), thread_id, checkout).await)
            }
            WorktreeList { cursor } => {
                let thread_id = current_thread()?;
                let service = self.local_worktree_service().await?;
                service
                    .execute_inner(
                        self.handle(),
                        thread_id,
                        "list_worktrees",
                        json!({"cursor": cursor}),
                    )
                    .await
                    .map_err(|error| eyre!("{error}"))
            }
        }
    }
}

fn current_thread() -> Result<String> {
    std::env::var("CODEX_THREAD_ID")
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| eyre!("this command requires a calling session (CODEX_THREAD_ID)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TaskCli {
        #[command(subcommand)]
        task: SessionTaskCommand,
    }

    #[cfg(unix)]
    #[test]
    fn registry_ignores_unverified_sockets_and_foreign_directories() -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp")?;
        let path = home.path().join("profile-servers");
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        let alias = path.join(format!("{}.sock", Uuid::new_v4()));
        let _listener = UnixListener::bind(&alias)?;
        assert!(crate::profile_server::sockets(home.path())?.is_empty());
        let link = path.join(format!("{}.sock", Uuid::new_v4()));
        symlink(&alias, &link)?;
        assert!(crate::profile_server::sockets(home.path())?.is_empty());
        let other = tempfile::tempdir()?;
        symlink(&path, other.path().join("profile-servers"))?;
        assert!(crate::profile_server::sockets(other.path()).is_err());
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o300))?;
        let result = crate::profile_server::sockets(home.path());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn routing_requires_a_unique_loaded_owner() {
        let pages = vec![
            vec!["a".into(), "shared".into()],
            vec!["b".into(), "shared".into()],
        ];
        assert_eq!(owner(&pages, "a").unwrap(), Some(0));
        assert_eq!(owner(&pages, "b").unwrap(), Some(1));
        assert_eq!(owner(&pages, "unknown").unwrap(), None);
        assert!(owner(&pages, "shared").is_err());
    }

    #[test]
    fn delegated_prompt_uses_upstream_utf8_and_escaped_limits() {
        let thread_id = "01a1f701-1b14-77d0-a2fe-297adb558d1e";
        assert!(prepare_delegated_prompt(thread_id, &"é".repeat(500)).is_ok());
        assert!(prepare_delegated_prompt(thread_id, &"é".repeat(501)).is_err());
        assert!(prepare_delegated_prompt(thread_id, &"&".repeat(1_000)).is_err());
    }

    #[test]
    fn worktree_options_parse_for_both_creation_modes() {
        let task = TaskCli::try_parse_from([
            "task",
            "create",
            "--prompt",
            "inspect",
            "--worktree",
            "--ref",
            "main",
        ])
        .expect("create in worktree");
        assert!(matches!(
            task.task,
            SessionTaskCommand::Create { worktree: true, revision: Some(ref revision), .. }
                if revision == "main"
        ));
        assert!(
            TaskCli::try_parse_from(["task", "create", "--prompt", "inspect", "--ref", "main",])
                .is_err()
        );

        let task = TaskCli::try_parse_from(["task", "worktree-create", "--ref", "main"])
            .expect("attach worktree to current task");
        assert!(matches!(
            task.task,
            SessionTaskCommand::WorktreeCreate { revision: Some(ref revision) } if revision == "main"
        ));
        let task = TaskCli::try_parse_from(["task", "worktree-list", "--cursor", "next"])
            .expect("continue listing worktree attachments");
        assert!(matches!(
            task.task,
            SessionTaskCommand::WorktreeList { cursor: Some(ref cursor) } if cursor == "next"
        ));
    }
}
