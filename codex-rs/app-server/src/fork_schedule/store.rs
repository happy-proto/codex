use std::path::Path;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use chrono::Utc;
use codex_app_server_protocol::ForkScheduleParams;
use codex_app_server_protocol::ScheduleDefinition;
use codex_app_server_protocol::ScheduleEntry;
use codex_app_server_protocol::ScheduleMissed;
use codex_app_server_protocol::ScheduleRun;
use codex_app_server_protocol::ScheduleTarget;
use codex_app_server_protocol::ScheduleWhen;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePoolOptions;
use uuid::Uuid;

use super::calendar;

#[derive(Clone)]
struct State {
    schedules: Vec<Plan>,
    runs: Vec<Run>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Plan {
    id: String,
    definition: ScheduleDefinition,
    status: String,
    next_at: Option<i64>,
    paused_occurrence: Option<i64>,
    revision: u64,
}

impl Plan {
    fn entry(&self) -> ScheduleEntry {
        ScheduleEntry {
            id: self.id.clone(),
            definition: self.definition.clone(),
            status: self.status.clone(),
            next_at: self.next_at.map(calendar::timestamp),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Run {
    #[serde(flatten)]
    entry: ScheduleRun,
    definition: ScheduleDefinition,
    deferred_until: Option<i64>,
    manual: bool,
    allocating_worktree: bool,
    revision: u64,
}

pub(super) struct Claimed {
    pub id: String,
    pub schedule_id: String,
    pub definition: ScheduleDefinition,
    pub thread_id: Option<String>,
    pub workspace_path: Option<String>,
}

#[derive(Clone)]
pub(super) struct Outcome {
    pub status: &'static str,
    pub detail: Option<String>,
    pub pause: bool,
    pub stop: bool,
}

pub(super) struct Store {
    pool: SqlitePool,
    _daemon_lock: std::fs::File,
}

impl Store {
    pub async fn open(home: &Path) -> Result<Self> {
        let path = home.join("fork-schedules.sqlite");
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let daemon_lock = options.open(home.join("fork-schedules.lock"))?;
        daemon_lock.try_lock()?;
        options.open(&path)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await?;
        for statement in [
            "CREATE TABLE IF NOT EXISTS schedules (id TEXT PRIMARY KEY, body TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS runs (seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, schedule_id TEXT NOT NULL REFERENCES schedules(id), pending INTEGER NOT NULL, body TEXT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS runs_by_schedule ON runs(schedule_id, seq DESC)",
            "CREATE INDEX IF NOT EXISTS pending_runs ON runs(seq) WHERE pending = 1",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }
        let store = Self {
            pool,
            _daemon_lock: daemon_lock,
        };
        store
            .change(|state| {
                let now = Utc::now().timestamp();
                let mut interrupted = Vec::new();
                for run in &mut state.runs {
                    if matches!(run.entry.status.as_str(), "preparing" | "deferred")
                        && !run.allocating_worktree
                    {
                        let current = state.schedules.iter().any(|plan| {
                            plan.id == run.entry.schedule_id && plan.revision == run.revision
                        });
                        run.entry.status = if current { "queued" } else { "cancelled" }.to_string();
                        run.entry.started_at = None;
                        run.deferred_until = None;
                    } else if is_claimed(&run.entry.status) {
                        run.entry.status = "interrupted".to_string();
                        let detail = if run.allocating_worktree {
                            "The daemon stopped while allocating a worktree. Check managed worktrees before retrying."
                        } else {
                            "The daemon restarted before recording the outcome."
                        };
                        run.entry.detail = Some(detail.to_string());
                        run.entry.finished_at = Some(calendar::timestamp(now));
                        interrupted.push((run.entry.schedule_id.clone(), run.revision));
                    }
                }
                for (id, revision) in interrupted {
                    pause_current(state, &id, revision, false, now)?;
                }
                Ok(())
            })
            .await?;
        Ok(store)
    }

    async fn change<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let original = State {
            schedules: read_plans(&mut transaction).await?,
            runs: sqlx::query_scalar::<_, String>(
                "SELECT body FROM runs WHERE pending = 1 ORDER BY seq",
            )
            .fetch_all(&mut *transaction)
            .await?
            .iter()
            .map(|body| serde_json::from_str(body))
            .collect::<serde_json::Result<_>>()?,
        };
        let mut state = original.clone();
        let result = change(&mut state)?;
        for plan in state
            .schedules
            .iter()
            .filter(|plan| !original.schedules.contains(plan))
        {
            sqlx::query("INSERT INTO schedules (id, body) VALUES (?, ?) ON CONFLICT (id) DO UPDATE SET body = excluded.body")
                .bind(&plan.id)
                .bind(serde_json::to_string(plan)?)
                .execute(&mut *transaction).await?;
        }
        for run in state.runs.iter().filter(|run| !original.runs.contains(run)) {
            let pending = is_pending(&run.entry.status);
            sqlx::query("INSERT INTO runs (id, schedule_id, pending, body) VALUES (?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET pending = excluded.pending, body = excluded.body")
                .bind(&run.entry.id)
                .bind(&run.entry.schedule_id)
                .bind(pending)
                .bind(if pending { serde_json::to_string(run)? } else { serde_json::to_string(&run.entry)? })
                .execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(result)
    }

    pub async fn request(
        &self,
        params: ForkScheduleParams,
    ) -> Result<(Vec<ScheduleEntry>, Vec<ScheduleRun>)> {
        let now = Utc::now().timestamp();
        match params {
            ForkScheduleParams::Pending { thread_id } => {
                // Read both sides of the transition from a future occurrence to a queued run
                // in one snapshot. The recent-run history limit must not hide waiting work.
                let mut tx = self.pool.begin().await?;
                let plans = sqlx::query_scalar::<_, String>(
                    "SELECT body FROM schedules WHERE json_extract(body, '$.definition.target.id') = ? ORDER BY id",
                )
                .bind(&thread_id)
                .fetch_all(&mut *tx)
                .await?;
                let rows = sqlx::query_scalar::<_, String>(
                    "SELECT body FROM runs WHERE pending = 1 AND json_extract(body, '$.definition.target.id') = ? ORDER BY seq",
                )
                .bind(thread_id)
                .fetch_all(&mut *tx)
                .await?;
                tx.commit().await?;
                let mut waiting = std::collections::HashMap::new();
                for body in rows {
                    let run: Run = serde_json::from_str(&body)?;
                    if run.entry.status != "running" {
                        waiting
                            .entry((run.entry.schedule_id.clone(), run.revision))
                            .or_insert_with(Vec::new)
                            .push(run.entry);
                    }
                }
                let mut schedules = Vec::new();
                let mut runs = Vec::new();
                for body in plans {
                    let plan: Plan = serde_json::from_str(&body)?;
                    let occurrences = waiting.remove(&(plan.id.clone(), plan.revision));
                    if occurrences.is_some() || (plan.status == "active" && plan.next_at.is_some())
                    {
                        schedules.push(plan.entry());
                        runs.extend(occurrences.into_iter().flatten());
                    }
                }
                Ok((schedules, runs))
            }
            ForkScheduleParams::List => Ok((
                read_plans(&mut *self.pool.acquire().await?)
                    .await?
                    .iter()
                    .map(Plan::entry)
                    .collect(),
                Vec::new(),
            )),
            ForkScheduleParams::Runs { id } => {
                let rows = sqlx::query_scalar::<_, String>(
                    "SELECT body FROM runs WHERE (?1 IS NULL OR schedule_id = ?1) ORDER BY seq DESC LIMIT 100",
                ).bind(id).fetch_all(&self.pool).await?;
                let runs = rows
                    .iter()
                    .map(|body| serde_json::from_str(body))
                    .collect::<serde_json::Result<_>>()?;
                Ok((Vec::new(), runs))
            }
            _ => self.change(|state| apply(state, params, now)).await,
        }
    }

    pub async fn claim(&self, now: i64) -> Result<Option<Claimed>> {
        self.change(|state| {
            let index = state.runs.iter().enumerate().position(|(index, run)| {
                eligible(run, now)
                    && !state
                        .runs
                        .iter()
                        .take(index)
                        .any(|previous| previous.entry.schedule_id == run.entry.schedule_id)
                    && !state.runs.iter().any(|other| {
                        other.entry.schedule_id == run.entry.schedule_id
                            && is_claimed(&other.entry.status)
                    })
            });
            Ok(index.map(|index| {
                let run = &mut state.runs[index];
                run.entry.status = "preparing".to_string();
                Claimed {
                    id: run.entry.id.clone(),
                    schedule_id: run.entry.schedule_id.clone(),
                    definition: run.definition.clone(),
                    thread_id: run.entry.thread_id.clone(),
                    workspace_path: run.entry.workspace_path.clone(),
                }
            }))
        })
        .await
    }

    pub async fn capture_due(&self, now: i64, online_since: Option<i64>) -> Result<()> {
        self.change(|state| enqueue_due(state, now, online_since))
            .await
    }

    pub async fn handoff_target(
        &self,
        id: &str,
        thread_id: &str,
        preflight: bool,
    ) -> Result<Option<ScheduleTarget>> {
        self.change(|state| {
            let Some(index) = state.runs.iter().position(|run| run.entry.id == id) else {
                return Ok(None);
            };
            let run = &state.runs[index];
            let plan = state
                .schedules
                .iter()
                .find(|plan| plan.id == run.entry.schedule_id);
            if plan.is_none_or(|plan| plan.revision != run.revision)
                || run.entry.status != "preparing"
                || run.entry.thread_id.as_deref() != Some(thread_id)
            {
                return Ok(None);
            }
            let mut target = run.definition.target.clone();
            if let ScheduleTarget::New {
                cwd,
                worktree: true,
            } = &mut target
            {
                *cwd = run
                    .entry
                    .workspace_path
                    .clone()
                    .ok_or_else(|| anyhow!("prepared worktree is missing"))?;
            }
            if !preflight {
                let run = &mut state.runs[index];
                run.entry.status = "submitting".to_string();
                run.entry.started_at = Some(calendar::timestamp(Utc::now().timestamp()));
            }
            Ok(Some(target))
        })
        .await
    }

    pub async fn still_current(&self, id: &str) -> Result<bool> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT runs.body, schedules.body FROM runs JOIN schedules ON runs.schedule_id = schedules.id WHERE runs.id = ? AND runs.pending = 1",
        ).bind(id).fetch_optional(&self.pool).await?;
        let Some((run, plan)) = row else {
            return Ok(false);
        };
        let run: Run = serde_json::from_str(&run)?;
        let plan: Plan = serde_json::from_str(&plan)?;
        Ok(run.entry.status == "preparing" && run.revision == plan.revision)
    }

    pub async fn begin_worktree_allocation(&self, id: &str) -> Result<()> {
        self.change(|state| {
            get_run(state, id)?.allocating_worktree = true;
            Ok(())
        })
        .await
    }

    pub async fn checkout(&self, id: &str, path: &Path) -> Result<()> {
        self.change(|state| {
            let run = get_run(state, id)?;
            run.entry.workspace_path = Some(path.to_string_lossy().into_owned());
            run.allocating_worktree = false;
            Ok(())
        })
        .await
    }

    pub async fn link(&self, id: &str, thread_id: &str, turn_id: Option<&str>) -> Result<()> {
        self.change(|state| {
            let run = get_run(state, id)?;
            run.entry.thread_id = Some(thread_id.to_string());
            run.entry.turn_id = turn_id.map(str::to_string);
            if turn_id.is_some() {
                run.entry.status = "running".to_string();
            }
            Ok(())
        })
        .await
    }

    pub async fn record_submission(&self, id: &str, turn_id: Option<&str>) -> Result<()> {
        self.change(|state| {
            let run = get_run(state, id)?;
            ensure!(run.entry.status == "submitting", "run is not submitting");
            if let Some(turn_id) = turn_id {
                run.entry.turn_id = Some(turn_id.to_string());
                run.entry.status = "running".to_string();
            } else {
                run.entry.status = "preparing".to_string();
                run.entry.started_at = None;
            }
            Ok(())
        })
        .await
    }

    pub async fn finish(&self, id: &str, outcome: Outcome) -> Result<()> {
        self.change(|state| {
            let now = Utc::now().timestamp();
            let Some(index) = state
                .runs
                .iter()
                .position(|run| run.entry.id == id && is_claimed(&run.entry.status))
            else {
                // The original result may already have committed before a connection error.
                return Ok(());
            };
            let plan_id = state.runs[index].entry.schedule_id.clone();
            let revision = state.runs[index].revision;
            let still_current = get_plan(state, &plan_id)?.revision == revision;
            let automatic = !state.runs[index].manual;
            if outcome.pause || outcome.stop {
                pause_current(state, &plan_id, revision, outcome.stop, now)?;
            } else if automatic && still_current && outcome.status != "deferred" {
                let plan = get_plan(state, &plan_id)?;
                if plan.status == "active"
                    && matches!(&plan.definition.when, ScheduleWhen::Once { .. })
                {
                    plan.status = "completed".to_string();
                }
            }
            let run = &mut state.runs[index];
            run.entry.status = outcome.status.to_string();
            run.entry.detail = outcome.detail;
            if outcome.status == "deferred" && still_current {
                run.deferred_until = Some(now + 15);
                run.entry.started_at = None;
            } else {
                if outcome.status == "deferred" {
                    run.entry.status = "cancelled".to_string();
                    run.entry.detail = None;
                }
                run.entry.finished_at = Some(calendar::timestamp(now));
            }
            Ok(())
        })
        .await
    }
}

async fn read_plans(connection: &mut SqliteConnection) -> Result<Vec<Plan>> {
    let rows = sqlx::query_scalar::<_, String>("SELECT body FROM schedules ORDER BY id")
        .fetch_all(connection)
        .await?;
    Ok(rows
        .iter()
        .map(|body| serde_json::from_str(body))
        .collect::<serde_json::Result<_>>()?)
}

fn is_claimed(status: &str) -> bool {
    matches!(status, "preparing" | "submitting" | "running")
}

fn is_pending(status: &str) -> bool {
    is_claimed(status) || matches!(status, "queued" | "deferred")
}

fn eligible(run: &Run, now: i64) -> bool {
    matches!(run.entry.status.as_str(), "queued" | "deferred")
        && run.deferred_until.is_none_or(|time| time <= now)
}

fn apply(
    state: &mut State,
    params: ForkScheduleParams,
    now: i64,
) -> Result<(Vec<ScheduleEntry>, Vec<ScheduleRun>)> {
    let cancel = matches!(&params, ForkScheduleParams::Cancel { .. });
    let mut runs = Vec::new();
    let entry = match params {
        ForkScheduleParams::Add { mut definition } => {
            normalize(&mut definition)?;
            let next_at = validate(&definition, now)?;
            let plan = Plan {
                id: Uuid::now_v7().to_string(),
                definition,
                status: "active".to_string(),
                next_at: Some(next_at),
                paused_occurrence: None,
                revision: 0,
            };
            let entry = plan.entry();
            state.schedules.push(plan);
            entry
        }
        ForkScheduleParams::Update { id, mut definition } => {
            normalize(&mut definition)?;
            let next_at = validate(&definition, now)?;
            let plan = get_plan(state, &id)?;
            ensure!(plan.status != "cancelled", "schedule is cancelled");
            plan.definition = definition;
            plan.revision += 1;
            if plan.status == "paused" {
                plan.paused_occurrence = Some(next_at);
            } else {
                plan.status = "active".to_string();
                plan.next_at = Some(next_at);
            }
            let entry = plan.entry();
            clear_pending(state, &id, now);
            entry
        }
        ForkScheduleParams::Pause { id } | ForkScheduleParams::Cancel { id } => {
            let plan = get_plan(state, &id)?;
            ensure!(
                cancel || plan.status != "cancelled",
                "schedule is cancelled"
            );
            let occurrence = if cancel {
                None
            } else {
                resumable_occurrence(state, &id)?
            };
            let plan = get_plan(state, &id)?;
            plan.revision += 1;
            plan.paused_occurrence = occurrence;
            plan.status = if cancel { "cancelled" } else { "paused" }.to_string();
            plan.next_at = None;
            let entry = plan.entry();
            clear_pending(state, &id, now);
            entry
        }
        ForkScheduleParams::Resume { id } => {
            let plan = get_plan(state, &id)?;
            ensure!(plan.status != "cancelled", "schedule is cancelled");
            if plan.status != "active" {
                plan.next_at = Some(
                    if matches!(&plan.definition.when, ScheduleWhen::Once { .. }) {
                        plan.paused_occurrence.take().ok_or_else(|| anyhow!("this one-time occurrence was already consumed; update its time or run it manually"))?
                    } else {
                        validate(&plan.definition, now)?
                    },
                );
                plan.status = "active".to_string();
            }
            plan.entry()
        }
        ForkScheduleParams::Run { id } => {
            let plan = get_plan(state, &id)?;
            ensure!(plan.status != "cancelled", "schedule is cancelled");
            let run = new_run(plan, now, "queued", /*manual*/ true);
            let entry = plan.entry();
            runs.push(run.entry.clone());
            state.runs.push(run);
            entry
        }
        ForkScheduleParams::List
        | ForkScheduleParams::Pending { .. }
        | ForkScheduleParams::Runs { .. } => unreachable!(),
    };
    Ok((vec![entry], runs))
}

fn normalize(definition: &mut ScheduleDefinition) -> Result<()> {
    match &mut definition.target {
        ScheduleTarget::Thread { id } => *id = Uuid::parse_str(id)?.to_string(),
        ScheduleTarget::New { cwd, .. } => {
            let path = Path::new(cwd);
            ensure!(
                path.is_absolute(),
                "working directory must be absolute on the execution host"
            );
            *cwd = AbsolutePathBuf::from_absolute_path(path.canonicalize()?)?
                .into_path_buf()
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow!("working directory is not valid UTF-8"))?;
        }
    }
    Ok(())
}

fn validate(definition: &ScheduleDefinition, now: i64) -> Result<i64> {
    ensure!(
        !definition.name.trim().is_empty() && definition.name.len() <= 200,
        "name must contain 1 to 200 bytes"
    );
    ensure!(
        !definition.prompt.trim().is_empty() && definition.prompt.len() <= 32_000,
        "prompt must contain 1 to 32,000 bytes"
    );
    if let Some(condition) = &definition.stop_when {
        ensure!(
            !condition.trim().is_empty() && condition.len() <= 2000,
            "stop condition must contain 1 to 2,000 bytes"
        );
    }
    match &definition.target {
        ScheduleTarget::New { cwd, .. } => {
            let cwd = Path::new(cwd);
            ensure!(
                cwd.is_absolute() && cwd.is_dir(),
                "working directory must be an absolute directory on the execution host"
            );
        }
        ScheduleTarget::Thread { id } => {
            Uuid::parse_str(id)?;
        }
    }
    calendar::next(&definition.when, now)?
        .ok_or_else(|| anyhow!("scheduled time must be in the future"))
}

fn enqueue_due(state: &mut State, now: i64, online_since: Option<i64>) -> Result<()> {
    for plan in &mut state.schedules {
        let Some(due) = plan.next_at.filter(|time| *time <= now) else {
            continue;
        };
        let latest = calendar::latest_due(&plan.definition.when, due, now)?;
        let run = online_since.is_some_and(|last_poll| latest > last_poll)
            || match plan.definition.missed {
                ScheduleMissed::Skip => now - latest < 15,
                ScheduleMissed::Latest => true,
                ScheduleMissed::Grace { seconds } => now - latest <= i64::from(seconds),
            };
        let already_waiting = state.runs.iter().any(|r| {
            r.entry.schedule_id == plan.id
                && r.revision == plan.revision
                && !r.manual
                && is_pending(&r.entry.status)
        });
        let status = if run && !already_waiting {
            "queued"
        } else {
            "skipped"
        };
        let mut occurrence = new_run(plan, latest, status, /*manual*/ false);
        if status == "skipped" {
            occurrence.entry.finished_at = Some(calendar::timestamp(now));
            occurrence.entry.detail = Some(
                if already_waiting {
                    "A previous run is pending."
                } else {
                    "The occurrence expired under the missed-run policy."
                }
                .to_string(),
            );
        }
        state.runs.push(occurrence);
        plan.next_at = calendar::after_due(&plan.definition.when, due, now)?;
        if plan.next_at.is_none() && status == "skipped" {
            plan.status = "completed".to_string();
        }
    }
    Ok(())
}

fn new_run(plan: &Plan, due: i64, status: &str, manual: bool) -> Run {
    Run {
        entry: ScheduleRun {
            id: Uuid::now_v7().to_string(),
            schedule_id: plan.id.clone(),
            scheduled_at: calendar::timestamp(due),
            status: status.to_string(),
            started_at: None,
            finished_at: None,
            thread_id: None,
            turn_id: None,
            detail: None,
            workspace_path: None,
        },
        definition: plan.definition.clone(),
        deferred_until: None,
        manual,
        allocating_worktree: false,
        revision: plan.revision,
    }
}

fn get_plan<'a>(state: &'a mut State, id: &str) -> Result<&'a mut Plan> {
    state
        .schedules
        .iter_mut()
        .find(|plan| plan.id == id)
        .ok_or_else(|| anyhow!("unknown schedule {id}"))
}

fn get_run<'a>(state: &'a mut State, id: &str) -> Result<&'a mut Run> {
    state
        .runs
        .iter_mut()
        .find(|run| run.entry.id == id)
        .ok_or_else(|| anyhow!("unknown run {id}"))
}

fn resumable_occurrence(state: &State, id: &str) -> Result<Option<i64>> {
    let Some(plan) = state.schedules.iter().find(|plan| plan.id == id) else {
        return Ok(None);
    };
    if !matches!(&plan.definition.when, ScheduleWhen::Once { .. }) {
        return Ok(None);
    }
    if let Some(at) = plan.next_at.or(plan.paused_occurrence) {
        return Ok(Some(at));
    }
    Ok(state
        .runs
        .iter()
        .find(|run| {
            run.entry.schedule_id == id
                && run.revision == plan.revision
                && !run.manual
                && matches!(
                    run.entry.status.as_str(),
                    "queued" | "deferred" | "preparing"
                )
        })
        .map(|run| {
            chrono::DateTime::parse_from_rfc3339(&run.entry.scheduled_at)
                .map(|time| time.timestamp())
        })
        .transpose()?)
}

fn pause_current(
    state: &mut State,
    id: &str,
    revision: u64,
    completed: bool,
    now: i64,
) -> Result<()> {
    let occurrence = if completed {
        None
    } else {
        resumable_occurrence(state, id)?
    };
    let plan = get_plan(state, id)?;
    if plan.status != "cancelled" && plan.revision == revision {
        plan.revision += 1;
        plan.status = if completed { "completed" } else { "paused" }.to_string();
        plan.next_at = None;
        plan.paused_occurrence = occurrence;
        clear_pending(state, id, now);
    }
    Ok(())
}

fn clear_pending(state: &mut State, id: &str, now: i64) {
    for run in &mut state.runs {
        if run.entry.schedule_id == id && matches!(run.entry.status.as_str(), "queued" | "deferred")
        {
            run.entry.status = "cancelled".to_string();
            run.entry.finished_at = Some(calendar::timestamp(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelling_a_claim_prevents_busy_work_from_being_deferred() -> Result<()> {
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path()).await?;
        let (plans, _) = store
            .request(ForkScheduleParams::Add {
                definition: ScheduleDefinition {
                    name: "heartbeat".into(),
                    prompt: "continue".into(),
                    when: ScheduleWhen::Interval { seconds: 60 },
                    target: ScheduleTarget::Thread {
                        id: Uuid::now_v7().to_string(),
                    },
                    missed: ScheduleMissed::Latest,
                    stop_when: None,
                },
            })
            .await?;
        let id = plans[0].id.clone();
        store
            .request(ForkScheduleParams::Run { id: id.clone() })
            .await?;
        let now = Utc::now().timestamp();
        let run = store.claim(now).await?.expect("claim");
        assert!(store.still_current(&run.id).await?);
        store
            .request(ForkScheduleParams::Cancel { id: id.clone() })
            .await?;
        assert!(!store.still_current(&run.id).await?);
        store
            .finish(
                &run.id,
                Outcome {
                    status: "deferred",
                    detail: None,
                    pause: false,
                    stop: false,
                },
            )
            .await?;
        assert!(store.claim(now + 30).await?.is_none());
        let (_, runs) = store
            .request(ForkScheduleParams::Runs { id: Some(id) })
            .await?;
        assert_eq!(runs[0].status, "cancelled");
        Ok(())
    }

    #[tokio::test]
    async fn restart_retries_preparation_and_does_not_repeat_submitted_work() -> Result<()> {
        let home = tempfile::tempdir()?;
        let definition = ScheduleDefinition {
            name: "heartbeat".into(),
            prompt: "continue".into(),
            when: ScheduleWhen::Interval { seconds: 60 },
            target: ScheduleTarget::Thread {
                id: Uuid::now_v7().to_string(),
            },
            missed: ScheduleMissed::Latest,
            stop_when: None,
        };
        let store = Store::open(home.path()).await?;
        let (plans, _) = store
            .request(ForkScheduleParams::Add { definition })
            .await?;
        let id = plans[0].id.clone();
        store
            .request(ForkScheduleParams::Run { id: id.clone() })
            .await?;
        let now = Utc::now().timestamp();
        let preparing = store.claim(now).await?.expect("preparing");
        drop(store);

        let store = Store::open(home.path()).await?;
        let retry = store.claim(now).await?.expect("requeued preparation");
        assert_eq!(preparing.id, retry.id);
        let thread = Uuid::now_v7().to_string();
        store.link(&retry.id, &thread, None).await?;
        assert!(
            store
                .handoff_target(&retry.id, &thread, false)
                .await?
                .is_some()
        );
        drop(store);

        let store = Store::open(home.path()).await?;
        assert!(store.claim(now).await?.is_none());
        let (_, runs) = store
            .request(ForkScheduleParams::Runs { id: Some(id) })
            .await?;
        assert_eq!(runs[0].status, "interrupted");
        assert_eq!(runs[0].thread_id.as_deref(), Some(thread.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn zero_grace_applies_to_missed_runs_and_allows_live_poll_delay() -> Result<()> {
        let now = Utc::now().timestamp();
        for (online_since, expected) in [(None, "skipped"), (Some(now + 28), "queued")] {
            let home = tempfile::tempdir()?;
            let store = Store::open(home.path()).await?;
            let definition = ScheduleDefinition {
                name: "zero grace".into(),
                prompt: "continue".into(),
                when: ScheduleWhen::Once {
                    at: calendar::timestamp(now + 30),
                },
                target: ScheduleTarget::Thread {
                    id: Uuid::now_v7().to_string(),
                },
                missed: ScheduleMissed::Grace { seconds: 0 },
                stop_when: None,
            };
            let (plans, _) = store
                .request(ForkScheduleParams::Add { definition })
                .await?;
            store.capture_due(now + 33, online_since).await?;
            let (_, runs) = store
                .request(ForkScheduleParams::Runs {
                    id: Some(plans[0].id.clone()),
                })
                .await?;
            assert_eq!(runs[0].status, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_follows_a_thread_occurrence_until_it_starts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path()).await?;
        let now = Utc::now().timestamp();
        let thread_id = Uuid::now_v7().to_string();
        let query = ForkScheduleParams::Pending {
            thread_id: thread_id.clone(),
        };
        let (plans, _) = store
            .request(ForkScheduleParams::Add {
                definition: ScheduleDefinition {
                    name: "once".into(),
                    prompt: "continue".into(),
                    when: ScheduleWhen::Once {
                        at: calendar::timestamp(now + 60),
                    },
                    target: ScheduleTarget::Thread {
                        id: thread_id.clone(),
                    },
                    missed: ScheduleMissed::Latest,
                    stop_when: None,
                },
            })
            .await?;
        assert_eq!(store.request(query.clone()).await?.0, plans);
        let other = ForkScheduleParams::Pending {
            thread_id: Uuid::now_v7().to_string(),
        };
        assert!(store.request(other).await?.0.is_empty());
        let id = plans[0].id.clone();
        store
            .request(ForkScheduleParams::Pause { id: id.clone() })
            .await?;
        assert!(store.request(query.clone()).await?.0.is_empty());
        store.request(ForkScheduleParams::Resume { id }).await?;
        store.capture_due(now + 60, None).await?;
        let (plans, runs) = store.request(query.clone()).await?;
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].next_at, None);
        assert_eq!(runs[0].status, "queued");
        let run = store.claim(now + 60).await?.expect("queued run");
        assert_eq!(store.request(query.clone()).await?.1[0].status, "preparing");
        store
            .finish(
                &run.id,
                Outcome {
                    status: "deferred",
                    detail: None,
                    pause: false,
                    stop: false,
                },
            )
            .await?;
        assert_eq!(store.request(query.clone()).await?.1[0].status, "deferred");
        let run = store.claim(now + 120).await?.expect("deferred run");
        store.link(&run.id, &thread_id, Some("turn")).await?;
        assert!(store.request(query).await?.0.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn manual_run_does_not_consume_a_one_time_occurrence() -> Result<()> {
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path()).await?;
        let now = Utc::now().timestamp();
        let at = calendar::timestamp(now + 30);
        let definition = ScheduleDefinition {
            name: "once".into(),
            prompt: "continue".into(),
            when: ScheduleWhen::Once { at },
            target: ScheduleTarget::Thread {
                id: Uuid::now_v7().to_string(),
            },
            missed: ScheduleMissed::Latest,
            stop_when: None,
        };
        let (plans, _) = store
            .request(ForkScheduleParams::Add { definition })
            .await?;
        let id = plans[0].id.clone();
        store
            .request(ForkScheduleParams::Run { id: id.clone() })
            .await?;
        let manual = store.claim(now).await?.expect("manual run");
        store.capture_due(now + 30, None).await?;
        assert!(store.claim(now + 30).await?.is_none());
        store
            .finish(
                &manual.id,
                Outcome {
                    status: "completed",
                    detail: None,
                    pause: false,
                    stop: false,
                },
            )
            .await?;
        let automatic = store
            .claim(now + 31)
            .await?
            .expect("automatic one-time occurrence");
        assert_ne!(manual.id, automatic.id);
        Ok(())
    }

    #[tokio::test]
    async fn manual_run_pause_preserves_the_original_occurrence() -> Result<()> {
        for finish_before_restart in [true, false] {
            let home = tempfile::tempdir()?;
            let store = Store::open(home.path()).await?;
            let now = Utc::now().timestamp();
            let at = calendar::timestamp(now + 300);
            let thread = Uuid::now_v7().to_string();
            let definition = ScheduleDefinition {
                name: "once".into(),
                prompt: "continue".into(),
                when: ScheduleWhen::Once { at: at.clone() },
                target: ScheduleTarget::Thread { id: thread.clone() },
                missed: ScheduleMissed::Latest,
                stop_when: None,
            };
            let (plans, _) = store
                .request(ForkScheduleParams::Add { definition })
                .await?;
            let id = plans[0].id.clone();
            store
                .request(ForkScheduleParams::Run { id: id.clone() })
                .await?;
            let manual = store.claim(now).await?.expect("manual run");
            store.link(&manual.id, &thread, None).await?;
            assert!(
                store
                    .handoff_target(&manual.id, &thread, false)
                    .await?
                    .is_some()
            );
            if finish_before_restart {
                store
                    .finish(
                        &manual.id,
                        Outcome {
                            status: "failed",
                            detail: None,
                            pause: true,
                            stop: false,
                        },
                    )
                    .await?;
            }
            drop(store);

            let store = Store::open(home.path()).await?;
            let (plans, _) = store.request(ForkScheduleParams::Resume { id }).await?;
            assert_eq!(plans[0].next_at.as_deref(), Some(at.as_str()));
        }
        Ok(())
    }
}
