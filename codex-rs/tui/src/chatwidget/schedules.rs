use super::ChatWidget;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use chrono::DateTime;
use chrono::Local;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ForkScheduleParams;
use codex_app_server_protocol::ForkScheduleResponse;
use codex_app_server_protocol::RequestId;
use codex_protocol::ThreadId;
use std::time::Duration;
use std::time::Instant;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Schedules {
    thread: Option<ThreadId>,
    next_poll: Option<Instant>,
    request: Option<Uuid>,
    show: bool,
    count: usize,
}

impl ChatWidget {
    pub(crate) fn schedule_deadline(&self) -> Option<Instant> {
        let thread = self.thread_id?;
        if self.schedules.thread != Some(thread) {
            return Some(Instant::now());
        }
        self.schedules.next_poll
    }

    pub(super) fn schedule_label(&self) -> Option<String> {
        let count = self.schedules.count;
        (self.schedules.thread == self.thread_id && count > 0).then(|| format!("◷ {count} pending"))
    }

    pub(crate) fn load_schedules(&mut self, server: &AppServerSession, show: bool) {
        let Some(thread_id) = self.thread_id else {
            if show {
                self.add_info_message("No thread yet.".into(), None);
            }
            return;
        };
        if self.schedules.thread != Some(thread_id) {
            self.schedules = Schedules {
                thread: Some(thread_id),
                ..Default::default()
            };
        }
        let handle = server.request_handle();
        if !matches!(handle, AppServerRequestHandle::Remote(_)) {
            self.schedules.next_poll = None;
            if show {
                self.add_error_message("Schedules require a managed app-server daemon.".into());
            }
            return;
        }
        self.schedules.show |= show;
        let request_id = Uuid::new_v4();
        self.schedules.request = Some(request_id);
        self.schedules.next_poll = Some(Instant::now() + Duration::from_secs(10));
        self.app_event_tx.send_when_ready(async move {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                handle.request_typed::<ForkScheduleResponse>(ClientRequest::ForkSchedule {
                    request_id: RequestId::String(request_id.to_string()),
                    params: ForkScheduleParams::Pending {
                        thread_id: thread_id.to_string(),
                    },
                }),
            )
            .await
            .map_err(|_| "request timed out".to_string())
            .and_then(|result| result.map_err(|err| err.to_string()))
            .map(schedule_rows);
            AppEvent::SchedulesLoaded {
                thread_id,
                request_id,
                result,
            }
        });
    }

    pub(crate) fn finish_schedules(
        &mut self,
        thread_id: ThreadId,
        request_id: Uuid,
        result: Result<Vec<String>, String>,
    ) {
        if self.thread_id != Some(thread_id) || self.schedules.request != Some(request_id) {
            return;
        }
        self.schedules.request = None;
        let show = std::mem::take(&mut self.schedules.show);
        match result {
            Ok(rows) => {
                if self.schedules.count != rows.len() {
                    self.schedules.count = rows.len();
                    self.refresh_status_line();
                    self.request_redraw();
                }
                if show {
                    let message = if rows.is_empty() {
                        "No pending schedules for this thread.".to_string()
                    } else {
                        format!("Pending schedules for this thread\n{}", rows.join("\n"))
                    };
                    self.add_info_message(message, None);
                }
            }
            Err(error) => {
                self.schedules.next_poll = Some(Instant::now() + Duration::from_secs(60));
                if show {
                    self.add_error_message(format!("Could not load schedules: {error}"));
                }
            }
        }
    }
}

fn schedule_rows(response: ForkScheduleResponse) -> Vec<String> {
    response
        .schedules
        .into_iter()
        .map(|plan| {
            let mut details = response
                .runs
                .iter()
                .filter(|run| run.schedule_id == plan.id)
                .map(|run| run.status.clone())
                .collect::<Vec<_>>();
            if let Some(next) = plan.next_at {
                let time = DateTime::parse_from_rfc3339(&next)
                    .map(|time| {
                        time.with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M:%S %:z")
                            .to_string()
                    })
                    .unwrap_or(next);
                details.push(format!("next {time}"));
            }
            format!(
                "{} · {} · {}",
                plan.definition.name,
                details.join(", "),
                plan.id
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chatwidget::tests::make_chatwidget_manual_with_sender;
    use crate::slash_command::SlashCommand;

    #[tokio::test]
    async fn schedule_badge_tracks_only_the_displayed_thread() {
        let (mut chat, _sender, mut rx, _ops) = make_chatwidget_manual_with_sender().await;
        let thread = ThreadId::new();
        chat.thread_id = Some(thread);
        chat.dispatch_command(SlashCommand::Schedule);
        assert!(matches!(rx.try_recv(), Ok(AppEvent::ShowSchedules)));
        let request = Uuid::new_v4();
        chat.schedules.thread = Some(thread);
        chat.schedules.request = Some(request);
        chat.finish_schedules(ThreadId::new(), request, Ok(vec!["other".into()]));
        assert_eq!(chat.schedule_label(), None);
        chat.finish_schedules(thread, request, Ok(vec!["once".into()]));
        assert!(
            chat.status_line_text()
                .unwrap_or_default()
                .contains("◷ 1 pending")
        );
        let next = Uuid::new_v4();
        chat.schedules.request = Some(next);
        chat.finish_schedules(thread, next, Ok(Vec::new()));
        assert!(
            !chat
                .status_line_text()
                .unwrap_or_default()
                .contains("pending")
        );
    }
}
