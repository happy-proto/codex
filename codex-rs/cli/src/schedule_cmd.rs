use anyhow::Context;
use anyhow::Result;
use clap::Args;
use clap::Subcommand;
use codex_app_server_client::RemoteAppServerClient;
use codex_app_server_client::RemoteAppServerConnectArgs;
use codex_app_server_client::RemoteAppServerEndpoint;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ForkScheduleParams;
use codex_app_server_protocol::ForkScheduleResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ScheduleDefinition;
use codex_app_server_protocol::ScheduleMissed;
use codex_app_server_protocol::ScheduleTarget;
use codex_app_server_protocol::ScheduleWhen;

#[derive(Debug, Subcommand)]
pub(crate) enum ScheduleCommand {
    /// Add a single or recurring schedule.
    Add(DefinitionArgs),
    /// Replace a schedule's configuration.
    Update {
        id: String,
        #[command(flatten)]
        definition: DefinitionArgs,
    },
    /// List active schedules and their next occurrence.
    List {
        /// Include schedules of every status.
        #[arg(long)]
        all: bool,
        /// Output JSON instead of YAML.
        #[arg(long)]
        json: bool,
    },
    /// Pause future occurrences and clear queued runs.
    Pause { id: String },
    /// Resume the schedule.
    Resume { id: String },
    /// Cancel future occurrences and clear queued runs.
    Cancel { id: String },
    /// Queue an immediate run, leaving the calendar unchanged.
    Run { id: String },
    /// Show up to 100 recent runs across all schedules or for one ID.
    Runs { id: Option<String> },
}

#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("calendar").required(true).args(["at", "every_seconds", "daily"])))]
pub(crate) struct DefinitionArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    prompt: String,
    /// Single future occurrence as RFC 3339, including an offset.
    #[arg(long)]
    at: Option<String>,
    /// Fixed interval in seconds, at least 60.
    #[arg(long)]
    every_seconds: Option<u32>,
    /// Local clock time for daily occurrences, e.g. 09:00.
    #[arg(long, requires = "timezone")]
    daily: Option<String>,
    /// IANA time zone of the daily schedule.
    #[arg(long, requires = "daily")]
    timezone: Option<String>,
    /// Run a daily schedule on Monday through Friday.
    #[arg(long, requires = "daily")]
    weekdays: bool,
    /// Absolute working directory on the execution host. Defaults to the local cwd.
    #[arg(long, conflicts_with = "thread")]
    cwd: Option<String>,
    /// Start each run in a dedicated managed Git worktree with workspace writes enabled.
    #[arg(long, conflicts_with = "thread")]
    worktree: bool,
    /// Resume this thread ID, or use "current" for the invoking session.
    #[arg(long)]
    thread: Option<String>,
    /// Mark occurrences after a 15-second delay as skipped.
    #[arg(long, conflicts_with = "grace_seconds")]
    skip_missed: bool,
    /// Only catch up occurrences within this many seconds.
    #[arg(long)]
    grace_seconds: Option<u32>,
    /// End the schedule when a completed turn reports this condition is met.
    #[arg(long)]
    stop_when: Option<String>,
}

impl DefinitionArgs {
    fn resolve(self, remote: bool) -> Result<ScheduleDefinition> {
        let when = if let Some(at) = self.at {
            ScheduleWhen::Once { at }
        } else if let Some(seconds) = self.every_seconds {
            ScheduleWhen::Interval { seconds }
        } else {
            ScheduleWhen::Daily {
                time: self.daily.context("daily time is required")?,
                timezone: self.timezone.context("daily time zone is required")?,
                weekdays: self.weekdays,
            }
        };
        let target = if let Some(id) = self.thread {
            let id = if id == "current" {
                std::env::var("CODEX_THREAD_ID").context("current session ID is unavailable")?
            } else {
                id
            };
            ScheduleTarget::Thread { id }
        } else {
            let cwd = match self.cwd {
                Some(cwd) => cwd,
                None if remote => anyhow::bail!("a remote new-session schedule requires --cwd"),
                None => std::env::current_dir()?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("working directory is not valid UTF-8"))?,
            };
            ScheduleTarget::New {
                cwd,
                worktree: self.worktree,
            }
        };
        let missed = if self.skip_missed {
            ScheduleMissed::Skip
        } else if let Some(seconds) = self.grace_seconds {
            ScheduleMissed::Grace { seconds }
        } else {
            ScheduleMissed::Latest
        };
        Ok(ScheduleDefinition {
            name: self.name,
            prompt: self.prompt,
            when,
            target,
            missed,
            stop_when: self.stop_when,
        })
    }
}

pub(crate) async fn run(
    command: ScheduleCommand,
    endpoint: Option<RemoteAppServerEndpoint>,
) -> Result<()> {
    let (yaml, active_only) = match &command {
        ScheduleCommand::List { all, json } => (!json, !all),
        _ => (false, false),
    };
    let remote = endpoint.is_some();
    let params = match command {
        ScheduleCommand::Add(definition) => ForkScheduleParams::Add {
            definition: definition.resolve(remote)?,
        },
        ScheduleCommand::Update { id, definition } => ForkScheduleParams::Update {
            id,
            definition: definition.resolve(remote)?,
        },
        ScheduleCommand::List { .. } => ForkScheduleParams::List,
        ScheduleCommand::Pause { id } => ForkScheduleParams::Pause { id },
        ScheduleCommand::Resume { id } => ForkScheduleParams::Resume { id },
        ScheduleCommand::Cancel { id } => ForkScheduleParams::Cancel { id },
        ScheduleCommand::Run { id } => ForkScheduleParams::Run { id },
        ScheduleCommand::Runs { id } => ForkScheduleParams::Runs { id },
    };
    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        None => {
            let home = crate::find_codex_home()?;
            let socket_path = codex_app_server::app_server_control_socket_path(&home)?;
            RemoteAppServerEndpoint::UnixSocket { socket_path }
        }
    };
    let args = RemoteAppServerConnectArgs {
        endpoint,
        client_name: "codex-schedule".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        required_human_approval: false,
        mcp_server_openai_form_elicitation: false,
        channel_capacity: 32,
        opt_out_notification_methods: Vec::new(),
    };
    #[cfg(windows)]
    let connection = if remote {
        RemoteAppServerClient::connect(args).await
    } else {
        RemoteAppServerClient::connect_local_daemon(args).await
    };
    #[cfg(not(windows))]
    let connection = RemoteAppServerClient::connect(args).await;
    let client = connection.context("could not reach the selected app-server daemon")?;
    let result = client
        .request_typed::<ForkScheduleResponse>(ClientRequest::ForkSchedule {
            request_id: RequestId::Integer(1),
            params,
        })
        .await;
    let _ = client.shutdown().await;
    let mut result = result?;
    if active_only {
        result.schedules.retain(|plan| plan.status == "active");
    }
    if yaml {
        print!("{}", serde_yaml::to_string(&result)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}
