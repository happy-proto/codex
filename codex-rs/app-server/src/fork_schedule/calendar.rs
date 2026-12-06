use anyhow::Result;
use anyhow::ensure;
use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::Utc;
use codex_app_server_protocol::ScheduleWhen;
use jiff::Timestamp;
use jiff::civil::Time;
use jiff::civil::Weekday;
use jiff::tz::TimeZone;

pub(super) fn timestamp(seconds: i64) -> String {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .expect("validated schedule timestamp")
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub(super) fn next(when: &ScheduleWhen, after: i64) -> Result<Option<i64>> {
    match when {
        ScheduleWhen::Once { at } => {
            let seconds = once(at)?;
            Ok((seconds > after).then_some(seconds))
        }
        ScheduleWhen::Interval { seconds } => {
            ensure!(*seconds >= 60, "the minimum interval is 60 seconds");
            Ok(Some(after + i64::from(*seconds)))
        }
        ScheduleWhen::Daily {
            time,
            timezone,
            weekdays,
        } => {
            let time: Time = time.parse()?;
            let timezone = TimeZone::get(timezone)?;
            let current = Timestamp::from_second(after)?.to_zoned(timezone.clone());
            let mut date = current.date();
            loop {
                if !weekdays || !matches!(date.weekday(), Weekday::Saturday | Weekday::Sunday) {
                    // Use the same local clock time across DST changes. For a gap, move forward
                    // by the gap. For an overlap, use the earlier occurrence once.
                    let occurrence = timezone
                        .to_ambiguous_zoned(date.to_datetime(time))
                        .compatible()?;
                    let when = occurrence.timestamp();
                    let seconds = when.as_second() + i64::from(when.subsec_nanosecond() > 0);
                    if seconds > after {
                        return Ok(Some(seconds));
                    }
                }
                date = date.tomorrow()?;
            }
        }
    }
}

fn once(at: &str) -> Result<i64> {
    let occurrence = DateTime::parse_from_rfc3339(at)?;
    // A fractional deadline rounds up so it cannot run early.
    Ok(occurrence.timestamp() + i64::from(occurrence.timestamp_subsec_nanos() > 0))
}

/// Retain the schedule's original phase when recovering from downtime.
pub(super) fn after_due(when: &ScheduleWhen, due: i64, now: i64) -> Result<Option<i64>> {
    match when {
        ScheduleWhen::Once { .. } => Ok(None),
        ScheduleWhen::Interval { seconds } => {
            let period = i64::from(*seconds);
            ensure!(period >= 60, "the minimum interval is 60 seconds");
            Ok(Some(now + period - (now - due).rem_euclid(period)))
        }
        _ => next(when, now),
    }
}

pub(super) fn latest_due(when: &ScheduleWhen, due: i64, now: i64) -> Result<i64> {
    if let ScheduleWhen::Interval { seconds } = when {
        let period = i64::from(*seconds);
        ensure!(period >= 60, "the minimum interval is 60 seconds");
        return Ok(now - (now - due).rem_euclid(period));
    }
    if matches!(when, ScheduleWhen::Daily { .. }) {
        // Seven days are enough to find the prior weekday even across a DST change.
        let mut occurrence = due;
        let mut cursor = (now - 7 * 86_400).max(due);
        while let Some(candidate) = next(when, cursor)? {
            if candidate > now {
                break;
            }
            occurrence = candidate;
            cursor = candidate;
        }
        return Ok(occurrence);
    }
    Ok(due)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals_keep_their_phase_after_downtime() -> Result<()> {
        let when = ScheduleWhen::Interval { seconds: 60 };
        assert_eq!(latest_due(&when, 100, 239)?, 220);
        assert_eq!(after_due(&when, 100, 239)?, Some(280));
        Ok(())
    }

    #[test]
    fn daily_uses_local_time_after_dst_changes() -> Result<()> {
        let when = ScheduleWhen::Daily {
            time: "09:00".to_string(),
            timezone: "America/New_York".to_string(),
            weekdays: true,
        };
        let friday = DateTime::parse_from_rfc3339("2026-03-06T14:00:00Z")?.timestamp();
        let monday = next(&when, friday)?.expect("daily recurrence");
        assert_eq!(timestamp(monday), "2026-03-09T13:00:00Z");
        Ok(())
    }

    #[test]
    fn daily_does_not_trigger_before_its_fractional_time() -> Result<()> {
        let when = ScheduleWhen::Daily {
            time: "09:00:00.900".to_string(),
            timezone: "UTC".to_string(),
            weekdays: false,
        };
        let same_second = DateTime::parse_from_rfc3339("2026-03-06T09:00:00Z")?.timestamp();
        assert_eq!(next(&when, same_second)?, Some(same_second + 1));
        Ok(())
    }
}
