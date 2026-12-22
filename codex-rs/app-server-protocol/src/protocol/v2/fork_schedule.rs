use crate::JsonSchema;
use crate::TS;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export_to = "v2/")]
pub enum ForkScheduleParams {
    Add {
        definition: ScheduleDefinition,
    },
    Update {
        id: String,
        definition: ScheduleDefinition,
    },
    List,
    Pending {
        thread_id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Cancel {
        id: String,
    },
    Run {
        id: String,
    },
    Runs {
        id: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ScheduleDefinition {
    pub name: String,
    pub prompt: String,
    pub when: ScheduleWhen,
    pub target: ScheduleTarget,
    pub missed: ScheduleMissed,
    pub stop_when: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[ts(export_to = "v2/")]
pub enum ScheduleWhen {
    Once {
        at: String,
    },
    Interval {
        seconds: u32,
    },
    Daily {
        time: String,
        timezone: String,
        weekdays: bool,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum ScheduleTarget {
    New { cwd: String, worktree: bool },
    Thread { id: String },
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum ScheduleMissed {
    Skip,
    Latest,
    Grace { seconds: u32 },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ForkScheduleResponse {
    pub schedules: Vec<ScheduleEntry>,
    pub runs: Vec<ScheduleRun>,
    pub execution_host: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ScheduleEntry {
    pub id: String,
    pub definition: ScheduleDefinition,
    pub status: String,
    pub next_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ScheduleRun {
    pub id: String,
    pub schedule_id: String,
    pub scheduled_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub status: String,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub detail: Option<String>,
    pub workspace_path: Option<String>,
}

/// Internal handoff from the scheduler to the daemon's normal turn admission path.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ForkScheduleStartParams {
    pub token: String,
    pub run_id: String,
    pub preflight: bool,
    pub heartbeat: bool,
    pub thread_id: String,
    pub prompt: String,
    pub output_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ForkScheduleStartResponse {
    pub turn_id: Option<String>,
    pub unavailable: bool,
    pub cancelled: bool,
}
