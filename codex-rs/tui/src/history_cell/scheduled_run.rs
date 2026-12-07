//! Render the fork scheduler's heartbeat and optional structured result as one history cell.

use super::HistoryCell;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::plain_hyperlink_lines;
use chrono::DateTime;
use chrono::Local;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_history::Heartbeat;
use ratatui::style::Stylize;
use ratatui::text::Line;
use serde::Deserialize;
use uuid::Uuid;

const NAME_PREFIX: &str = "Scheduled task name: ";
const STOP_CONDITION: &str = "\n\nReport the result and whether this schedule's stop condition is now satisfied. Stop condition: ";

#[derive(Debug)]
pub(crate) struct ScheduledRunCell {
    id: String,
    title: String,
    input: String,
    instructions: String,
    condition: Option<String>,
    result: Option<(ScheduleResult, String)>,
    status: Option<TurnStatus>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleResult {
    summary: String,
    stop: bool,
}

impl ScheduledRunCell {
    pub(crate) fn from_input(id: &str, content: &[UserInput]) -> Option<Self> {
        let [
            UserInput::Text {
                text,
                text_elements,
            },
        ] = content
        else {
            return None;
        };
        if !text_elements.is_empty() {
            return None;
        }
        let heartbeat = Heartbeat::parse_envelope(text)?;
        let schedule_id = Uuid::parse_str(heartbeat.automation_id).ok()?;
        if schedule_id.get_version_num() != 7 {
            return None;
        }
        let timestamp = DateTime::parse_from_rfc3339(heartbeat.timestamp).ok()?;
        let (name, instructions) = heartbeat
            .instructions
            .strip_prefix(NAME_PREFIX)
            .and_then(|instructions| instructions.split_once("\n\n"))
            .and_then(|(name, instructions)| {
                Some((serde_json::from_str::<String>(name).ok()?, instructions))
            })
            .unwrap_or_else(|| (String::new(), heartbeat.instructions));
        let (instructions, condition) = instructions
            .rsplit_once(STOP_CONDITION)
            .map_or((instructions, None), |(instructions, condition)| {
                (instructions, Some(condition.to_owned()))
            });
        let mut title = format!(
            "{} Scheduled run",
            timestamp.with_timezone(&Local).format("%H:%M")
        );
        if !name.trim().is_empty() {
            title.push_str(" · ");
            title.push_str(&name.replace(char::is_control, " "));
        }
        Some(Self {
            id: format!("schedule:{id}"),
            title,
            input: text.clone(),
            instructions: instructions.to_owned(),
            condition,
            result: None,
            status: None,
        })
    }

    pub(crate) fn expects_result(&self) -> bool {
        self.condition.is_some()
    }

    pub(crate) fn set_result(&mut self, text: &str) -> bool {
        let Ok(result) = serde_json::from_str(text) else {
            return false;
        };
        self.result = Some((result, text.to_owned()));
        true
    }

    pub(crate) fn set_turn_status(&mut self, status: TurnStatus) {
        self.status = Some(status);
    }

    pub(crate) fn result_text(&self) -> Option<(&str, &str)> {
        self.result
            .as_ref()
            .map(|(result, raw)| (result.summary.as_str(), raw.as_str()))
    }

    fn summary(&self) -> &str {
        self.result_text().map_or("", |(summary, _)| summary)
    }
}

impl HistoryCell for ScheduledRunCell {
    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        let mut title = self.title.clone();
        title.push_str(match (self.status.as_ref(), &self.result) {
            (Some(TurnStatus::Interrupted), _) => " · Interrupted",
            (Some(TurnStatus::Failed), _) => " · Failed",
            (_, Some((result, _))) if result.stop => " · Stop condition met",
            (_, Some(_)) => " · Continuing",
            _ => "",
        });
        let mut lines = vec![Line::from(title).bold()];
        lines.extend(
            self.summary()
                .lines()
                .map(|line| Line::from(format!("  {}", line.replace(char::is_control, " ")))),
        );
        lines
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        self.input
            .lines()
            .chain(self.result.iter().flat_map(|(_, raw)| raw.lines()))
            .map(|line| Line::from(line.to_owned()))
            .collect()
    }

    fn transcript_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = self.display_lines(width);
        lines.push(Line::from("Instructions").dim());
        lines.extend(
            self.instructions
                .lines()
                .map(|line| Line::from(line.to_owned())),
        );
        if let Some(condition) = &self.condition {
            lines.push(Line::from("Stop condition").dim());
            lines.extend(condition.lines().map(|line| Line::from(line.to_owned())));
        }
        lines
    }

    fn expanded_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        plain_hyperlink_lines(self.transcript_lines(width))
    }

    fn activity_ids(&self) -> Vec<String> {
        vec![self.id.clone()]
    }

    fn copy_source(&self) -> Option<&str> {
        self.result
            .as_ref()
            .map(|(result, _)| result.summary.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_legacy_schedule_without_protocol_text_until_requested() {
        let input = format!(
            "<heartbeat>\n  <automation_id>01a24fb2-8753-7c31-b87b-18a349b854b6</automation_id>\n  <current_time_iso>2026-12-07T08:51:33Z</current_time_iso>\n  <instructions>\nCheck production.{STOP_CONDITION}Deadline reached.\n  </instructions>\n</heartbeat>\n"
        );
        let mut run = ScheduledRunCell::from_input(
            "input",
            &[UserInput::Text {
                text: input,
                text_elements: vec![],
            }],
        )
        .expect("scheduled run");
        assert!(run.expects_result());
        assert!(!run.set_result("Ordinary prose"));
        assert!(run.set_result(r#"{"summary":"Waiting for rollout.","stop":false}"#));
        let compact = run.display_lines(80);
        assert!(
            compact[0]
                .to_string()
                .ends_with("Scheduled run · Continuing")
        );
        assert_eq!(compact[1].to_string(), "  Waiting for rollout.");
        assert!(
            run.transcript_lines(80)
                .iter()
                .any(|line| line.to_string() == "Deadline reached.")
        );
        assert_eq!(run.raw_lines()[0].to_string(), "<heartbeat>");
        assert!(run.set_result(r#"{"summary":"Deadline reached.","stop":true}"#));
        assert!(
            run.display_lines(80)[0]
                .to_string()
                .ends_with("Stop condition met")
        );
    }
}
