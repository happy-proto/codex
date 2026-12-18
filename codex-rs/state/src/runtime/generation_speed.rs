//! Fork-private final sampling throughput shared by local TUI and daemon processes.

use std::collections::HashMap;

use codex_protocol::ThreadId;
use sqlx::Row;
use sqlx::SqlitePool;

use super::StateRuntime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationSpeedCompletion {
    pub started_at: i64,
    pub completed_at: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GenerationSpeedRecord {
    speed: f64,
    completion: GenerationSpeedCompletion,
}

impl GenerationSpeedRecord {
    pub fn new(speed: f64, completion: GenerationSpeedCompletion) -> Self {
        Self { speed, completion }
    }

    pub fn tokens_per_second(&self) -> f64 {
        self.speed
    }

    /// A surviving pre-crash row is not evidence for a new completion of the same turn.
    pub fn for_completion(
        &self,
        started_at: Option<i64>,
        completed_at: Option<i64>,
        duration_ms: Option<i64>,
    ) -> Option<f64> {
        let matches = started_at == Some(self.completion.started_at)
            && completed_at == Some(self.completion.completed_at)
            && duration_ms == Some(self.completion.duration_ms);
        if !matches {
            tracing::info!(
                event.name = "codex.generation_speed.completion_mismatch",
                expected_started_at = self.completion.started_at,
                expected_completed_at = self.completion.completed_at,
                expected_duration_ms = self.completion.duration_ms,
                ?started_at,
                ?completed_at,
                ?duration_ms,
                "generation speed completion identity mismatch"
            );
        }
        matches.then_some(self.speed)
    }
}

pub(super) async fn initialize(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query(include_str!("generation_speed.sql"))
        .execute(pool)
        .await?;
    sqlx::query(include_str!("live_generation_speed.sql"))
        .execute(pool)
        .await?;
    sqlx::query(include_str!("ephemeral_generation_speed.sql"))
        .execute(pool)
        .await?;
    sqlx::query(include_str!("ephemeral_live_generation_speed.sql"))
        .execute(pool)
        .await?;
    Ok(())
}

/// Writes numeric metrics without enabling thread/history persistence for ephemeral sessions.
pub struct GenerationSpeedWriter<'a> {
    runtime: &'a StateRuntime,
    ephemeral: bool,
}

impl GenerationSpeedWriter<'_> {
    // SQL identifiers below come only from these fixed names; all data uses bind parameters.
    fn final_table(&self) -> &'static str {
        if self.ephemeral {
            "fork_ephemeral_generation_speeds_v1"
        } else {
            "fork_generation_speeds_v1"
        }
    }

    fn live_table(&self) -> &'static str {
        if self.ephemeral {
            "fork_ephemeral_live_generation_speeds_v1"
        } else {
            "fork_live_generation_speeds_v1"
        }
    }
}

impl StateRuntime {
    pub fn generation_speed_writer(&self, ephemeral: bool) -> GenerationSpeedWriter<'_> {
        GenerationSpeedWriter {
            runtime: self,
            ephemeral,
        }
    }

    pub async fn start_live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        run_id: &str,
    ) -> anyhow::Result<()> {
        self.generation_speed_writer(false)
            .start_live_generation_speed(thread_id, turn_id, run_id)
            .await
    }

    pub async fn update_live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        run_id: &str,
        speed: Option<f64>,
    ) -> anyhow::Result<()> {
        self.generation_speed_writer(false)
            .update_live_generation_speed(thread_id, turn_id, run_id, speed)
            .await
    }

    pub async fn clear_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
    ) -> anyhow::Result<()> {
        self.generation_speed_writer(false)
            .clear_generation_speed(thread_id, turn_id)
            .await
    }

    pub async fn save_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        output_tokens: u64,
        request_duration_us: u64,
        completion: GenerationSpeedCompletion,
    ) -> anyhow::Result<()> {
        self.generation_speed_writer(false)
            .save_generation_speed(
                thread_id,
                turn_id,
                output_tokens,
                request_duration_us,
                completion,
            )
            .await
    }

    pub async fn clear_ephemeral_generation_speeds(
        &self,
        thread_id: ThreadId,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for query in [
            "DELETE FROM fork_ephemeral_generation_speeds_v1 WHERE thread_id = ?",
            "DELETE FROM fork_ephemeral_live_generation_speeds_v1 WHERE thread_id = ?",
        ] {
            sqlx::query(query)
                .bind(thread_id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl GenerationSpeedWriter<'_> {
    /// Reset the transient snapshot before a new local turn starts, including recovery.
    pub async fn start_live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        run_id: &str,
    ) -> anyhow::Result<()> {
        // Serialize claims inside a transaction. A cancelled SQLite worker can finish its
        // statement, but rollback (including a cancelled BEGIN) releases the lock before a
        // replacement claim can commit. No wall-clock ordering is needed.
        let table = self.live_table();
        let mut tx = self.runtime.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT run_id FROM {table} WHERE thread_id = ?"
        )))
        .bind(thread_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = &current
            && row.try_get::<String, _>("run_id")? == run_id
        {
            tx.commit().await?;
            return Ok(());
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (thread_id, turn_id, run_id, updated_at_ms, speed)
             VALUES (?, ?, ?, ?, NULL)
             ON CONFLICT(thread_id) DO UPDATE SET
               turn_id = excluded.turn_id, run_id = excluded.run_id,
               updated_at_ms = excluded.updated_at_ms, speed = NULL",
        )))
        .bind(thread_id.to_string())
        .bind(turn_id)
        .bind(run_id)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut *tx)
        .await?;
        if self.ephemeral {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE rowid NOT IN (SELECT rowid FROM {table} ORDER BY updated_at_ms DESC LIMIT 1000)")))
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// An old reporter cannot overwrite a replacement turn or a recovered run.
    pub async fn update_live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        run_id: &str,
        speed: Option<f64>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(speed.is_none_or(|speed| speed.is_finite() && speed >= 0.0));
        let table = self.live_table();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET speed = ?, updated_at_ms = ?
             WHERE thread_id = ? AND turn_id = ? AND run_id = ?",
        )))
        .bind(speed)
        .bind(chrono::Utc::now().timestamp_millis())
        .bind(thread_id.to_string())
        .bind(turn_id)
        .bind(run_id)
        .execute(self.runtime.pool.as_ref())
        .await?;
        Ok(())
    }
}

impl StateRuntime {
    /// Only the displayed active turn may use a transient metric.
    pub async fn live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        observed_turn_start_ms: i64,
    ) -> anyhow::Result<Option<f64>> {
        read_live_generation_speed(
            self.pool.as_ref(),
            thread_id,
            turn_id,
            observed_turn_start_ms,
        )
        .await
    }
}

impl crate::SqliteConfig {
    /// Query optional local metrics without starting a second state runtime.
    pub async fn live_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        observed_turn_start_ms: i64,
    ) -> anyhow::Result<Option<f64>> {
        let pool = self
            .open_read_only_pool(
                &self.state_db_path(),
                Some(std::time::Duration::from_millis(20)),
            )
            .await?;
        read_live_generation_speed(&pool, thread_id, turn_id, observed_turn_start_ms).await
    }
}

async fn read_live_generation_speed(
    pool: &SqlitePool,
    thread_id: ThreadId,
    turn_id: &str,
    observed_turn_start_ms: i64,
) -> anyhow::Result<Option<f64>> {
    // Wall time is only a reporter heartbeat, never the rolling sampling clock.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let speed = sqlx::query_scalar::<_, Option<f64>>(
        "SELECT speed FROM (
               SELECT * FROM fork_live_generation_speeds_v1
               UNION ALL SELECT * FROM fork_ephemeral_live_generation_speeds_v1
             ) WHERE thread_id = ? AND turn_id = ?
             AND updated_at_ms BETWEEN ? AND ?",
    )
    .bind(thread_id.to_string())
    .bind(turn_id)
    // A failed reset must not expose a still-fresh pre-crash row on WAL readers.
    .bind(
        now_ms
            .saturating_sub(3000)
            .max(observed_turn_start_ms.saturating_add(1)),
    )
    .bind(now_ms)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(speed.filter(|speed| speed.is_finite() && *speed >= 0.0))
}

impl GenerationSpeedWriter<'_> {
    /// Remove any pre-crash measurement when the same turn resumes or becomes invalid.
    pub async fn clear_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
    ) -> anyhow::Result<()> {
        let table = self.final_table();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE thread_id = ? AND turn_id = ?"
        )))
        .bind(thread_id.to_string())
        .bind(turn_id)
        .execute(self.runtime.pool.as_ref())
        .await?;
        Ok(())
    }

    /// Persist only a complete, valid local turn before publishing its completion event.
    pub async fn save_generation_speed(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        output_tokens: u64,
        request_duration_us: u64,
        completion: GenerationSpeedCompletion,
    ) -> anyhow::Result<()> {
        let output_tokens = i64::try_from(output_tokens)?;
        let request_duration_us = i64::try_from(request_duration_us)?;
        anyhow::ensure!(
            output_tokens > 0
                && request_duration_us > 0
                && !turn_id.is_empty()
                && completion.duration_ms >= 0
        );
        let table = self.final_table();
        let mut tx = self.runtime.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (thread_id, turn_id, output_tokens, request_duration_us, started_at, completed_at, duration_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(thread_id, turn_id) DO UPDATE SET
               output_tokens = excluded.output_tokens,
               request_duration_us = excluded.request_duration_us,
               started_at = excluded.started_at,
               completed_at = excluded.completed_at,
               duration_ms = excluded.duration_ms",
        )))
        .bind(thread_id.to_string())
        .bind(turn_id)
        .bind(output_tokens)
        .bind(request_duration_us)
        .bind(completion.started_at)
        .bind(completion.completed_at)
        .bind(completion.duration_ms)
        .execute(&mut *tx)
        .await?;
        // Old histories may omit this optional metric. Bound storage and TUI replay caches.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table}
             WHERE thread_id = ? AND rowid NOT IN (
               SELECT rowid FROM {table} WHERE thread_id = ?
               ORDER BY rowid DESC LIMIT 1000
             )",
        )))
        .bind(thread_id.to_string())
        .bind(thread_id.to_string())
        .execute(&mut *tx)
        .await?;
        if self.ephemeral {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE rowid NOT IN (SELECT rowid FROM {table} ORDER BY rowid DESC LIMIT 1000)")))
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl StateRuntime {
    /// Read final metrics only; legacy turns and unavailable storage have no estimate.
    pub async fn generation_speeds(
        &self,
        thread_id: ThreadId,
    ) -> anyhow::Result<HashMap<String, GenerationSpeedRecord>> {
        read_generation_speeds(self.pool.as_ref(), thread_id).await
    }
}

impl crate::SqliteConfig {
    /// Query optional local metrics without starting a second state runtime.
    pub async fn generation_speeds(
        &self,
        thread_id: ThreadId,
    ) -> anyhow::Result<HashMap<String, GenerationSpeedRecord>> {
        let pool = self
            .open_read_only_pool(
                &self.state_db_path(),
                Some(std::time::Duration::from_millis(20)),
            )
            .await?;
        read_generation_speeds(&pool, thread_id).await
    }
}

async fn read_generation_speeds(
    pool: &SqlitePool,
    thread_id: ThreadId,
) -> anyhow::Result<HashMap<String, GenerationSpeedRecord>> {
    let rows = sqlx::query(
        "SELECT turn_id, output_tokens, request_duration_us, started_at, completed_at, duration_ms
             FROM (
               SELECT * FROM fork_generation_speeds_v1
               UNION ALL SELECT * FROM fork_ephemeral_generation_speeds_v1
             ) WHERE thread_id = ?",
    )
    .bind(thread_id.to_string())
    .fetch_all(pool)
    .await?;
    let mut speeds = HashMap::with_capacity(rows.len());
    for row in rows {
        let output_tokens: i64 = row.try_get("output_tokens")?;
        let duration_us: i64 = row.try_get("request_duration_us")?;
        if output_tokens > 0 && duration_us > 0 {
            speeds.insert(
                row.try_get("turn_id")?,
                GenerationSpeedRecord::new(
                    output_tokens as f64 * 1_000_000.0 / duration_us as f64,
                    GenerationSpeedCompletion {
                        started_at: row.try_get("started_at")?,
                        completed_at: row.try_get("completed_at")?,
                        duration_ms: row.try_get("duration_ms")?,
                    },
                ),
            );
        }
    }
    Ok(speeds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_support::test_thread_metadata;
    use crate::runtime::test_support::unique_temp_dir;
    use codex_utils_absolute_path::test_support::PathExt;

    #[tokio::test]
    async fn generation_speed_ephemeral_metrics_need_no_thread_row_and_cleanup_is_isolated()
    -> anyhow::Result<()> {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let db = StateRuntime::init(
            crate::SqliteConfig::new_for_testing(home.as_path().abs()),
            "test".into(),
        )
        .await?;
        let id = ThreadId::new();
        let normal = ThreadId::new();
        db.upsert_thread(&test_thread_metadata(&home, normal, home.clone()))
            .await?;
        db.save_generation_speed(normal, "normal", 100, 1_000_000, completion())
            .await?;
        let writer = db.generation_speed_writer(true);
        writer
            .start_live_generation_speed(id, "turn", "old")
            .await?;
        writer
            .start_live_generation_speed(id, "turn", "current")
            .await?;
        writer
            .update_live_generation_speed(id, "turn", "old", Some(999.0))
            .await?;
        assert_eq!(db.live_generation_speed(id, "turn", 0).await?, None);
        writer
            .update_live_generation_speed(id, "turn", "current", Some(22.0))
            .await?;
        assert_eq!(db.live_generation_speed(id, "turn", 0).await?, Some(22.0));
        writer
            .save_generation_speed(id, "turn", 220, 10_000_000, completion())
            .await?;
        assert_eq!(
            db.generation_speeds(id).await?["turn"].tokens_per_second(),
            22.0
        );
        assert!(db.get_thread(id).await?.is_none());
        let persisted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fork_generation_speeds_v1 WHERE thread_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(db.pool.as_ref())
        .await?;
        assert_eq!(persisted, 0);
        db.clear_ephemeral_generation_speeds(id).await?;
        assert!(db.generation_speeds(id).await?.is_empty());
        assert_eq!(db.live_generation_speed(id, "turn", 0).await?, None);
        assert_eq!(db.generation_speeds(normal).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn live_generation_speed_is_shared_isolated_and_rejects_old_reporters()
    -> anyhow::Result<()> {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let config = crate::SqliteConfig::new_for_testing(home.as_path().abs());
        let writer = StateRuntime::init(config.clone(), "test".into()).await?;
        let thread_id = ThreadId::new();
        writer
            .upsert_thread(&test_thread_metadata(&home, thread_id, home.clone()))
            .await?;
        let reader = config;
        writer
            .start_live_generation_speed(thread_id, "turn", "old")
            .await?;
        writer
            .update_live_generation_speed(thread_id, "turn", "old", Some(42.3))
            .await?;
        assert_eq!(
            reader.live_generation_speed(thread_id, "turn", 0).await?,
            Some(42.3)
        );
        assert_eq!(
            reader.live_generation_speed(thread_id, "other", 0).await?,
            None
        );
        assert_eq!(
            reader
                .live_generation_speed(ThreadId::new(), "turn", 0)
                .await?,
            None
        );
        writer
            .start_live_generation_speed(thread_id, "turn", "recovered")
            .await?;
        writer
            .update_live_generation_speed(thread_id, "turn", "old", Some(999.0))
            .await?;
        assert_eq!(
            reader.live_generation_speed(thread_id, "turn", 0).await?,
            None
        );
        writer
            .update_live_generation_speed(thread_id, "turn", "recovered", Some(0.0))
            .await?;
        assert_eq!(
            reader.live_generation_speed(thread_id, "turn", 0).await?,
            Some(0.0)
        );
        for invalid in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(
                writer
                    .update_live_generation_speed(thread_id, "turn", "recovered", Some(invalid))
                    .await
                    .is_err()
            );
        }
        writer
            .update_live_generation_speed(thread_id, "turn", "recovered", None)
            .await?;
        assert_eq!(
            reader.live_generation_speed(thread_id, "turn", 0).await?,
            None
        );
        Ok(())
    }

    fn completion() -> GenerationSpeedCompletion {
        GenerationSpeedCompletion {
            started_at: 10,
            completed_at: 14,
            duration_ms: 4000,
        }
    }

    #[tokio::test]
    async fn live_generation_speed_recovery_rejects_fresh_old_row_when_reset_is_locked()
    -> anyhow::Result<()> {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let config = crate::SqliteConfig::new_for_testing(home.as_path().abs());
        let writer = StateRuntime::init(config.clone(), "test".into()).await?;
        let id = ThreadId::new();
        writer
            .upsert_thread(&test_thread_metadata(&home, id, home.clone()))
            .await?;
        writer
            .start_live_generation_speed(id, "turn", "before-crash")
            .await?;
        writer
            .update_live_generation_speed(id, "turn", "before-crash", Some(42.0))
            .await?;
        let reader = StateRuntime::init(config, "test".into()).await?;
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let tx = writer.pool.begin_with("BEGIN IMMEDIATE").await?;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                reader.start_live_generation_speed(id, "turn", "recovered"),
            )
            .await
            .is_err()
        );
        // WAL readers can still see the old row despite the failed reset.
        assert_eq!(
            reader.live_generation_speed(id, "turn", 0).await?,
            Some(42.0)
        );
        assert_eq!(
            reader
                .live_generation_speed(id, "turn", observed_at_ms)
                .await?,
            None
        );
        tx.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn live_generation_speed_cancelled_initialization_cannot_replace_newer_run()
    -> anyhow::Result<()> {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let config = crate::SqliteConfig::new_for_testing(home.as_path().abs());
        let old_writer = StateRuntime::init(config.clone(), "test".into()).await?;
        let current = StateRuntime::init(config, "test".into()).await?;
        let id = ThreadId::new();
        current
            .upsert_thread(&test_thread_metadata(&home, id, home.clone()))
            .await?;
        let mut tx = current.pool.begin_with("BEGIN IMMEDIATE").await?;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                old_writer.start_live_generation_speed(id, "old-turn", "old"),
            )
            .await
            .is_err()
        );
        // Install a replacement while the cancelled old SQLite statement is still blocked.
        sqlx::query(
            "INSERT INTO fork_live_generation_speeds_v1
                    (thread_id, turn_id, run_id, updated_at_ms, speed)
                    VALUES (?, 'new-turn', 'new', ?, 42.0)",
        )
        .bind(id.to_string())
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        // Closing the old pool waits for the cancelled statement's connection to return.
        old_writer.pool.close().await;
        assert_eq!(
            current.live_generation_speed(id, "new-turn", 0).await?,
            Some(42.0)
        );
        // Retrying the current generation must not reset an already published sample.
        current
            .start_live_generation_speed(id, "new-turn", "new")
            .await?;
        assert_eq!(
            current.live_generation_speed(id, "new-turn", 0).await?,
            Some(42.0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn persists_isolated_turns_across_connections_and_thread_deletion() -> anyhow::Result<()>
    {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let config = crate::SqliteConfig::new_for_testing(home.as_path().abs());
        let writer = StateRuntime::init(config.clone(), "test".to_string()).await?;
        let first = ThreadId::new();
        let second = ThreadId::new();
        for id in [first, second] {
            writer
                .upsert_thread(&test_thread_metadata(&home, id, home.clone()))
                .await?;
        }
        writer
            .save_generation_speed(first, "turn", 200, 4_000_000, completion())
            .await?;
        writer
            .save_generation_speed(second, "turn", 300, 1_000_000, completion())
            .await?;
        let reader = StateRuntime::init(config, "test".to_string()).await?;
        assert_eq!(
            reader
                .generation_speeds(first)
                .await?
                .get("turn")
                .map(GenerationSpeedRecord::tokens_per_second),
            Some(50.0)
        );
        assert_eq!(
            reader
                .generation_speeds(second)
                .await?
                .get("turn")
                .map(GenerationSpeedRecord::tokens_per_second),
            Some(300.0)
        );
        assert!(
            !reader
                .generation_speeds(first)
                .await?
                .contains_key("legacy")
        );
        writer.clear_generation_speed(first, "turn").await?;
        assert!(reader.generation_speeds(first).await?.is_empty());
        writer
            .save_generation_speed(first, "turn", 200, 4_000_000, completion())
            .await?;
        writer.delete_thread(first).await?;
        assert!(reader.generation_speeds(first).await?.is_empty());
        assert_eq!(
            reader
                .generation_speeds(second)
                .await?
                .get("turn")
                .map(GenerationSpeedRecord::tokens_per_second),
            Some(300.0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejects_invalid_totals_and_bounds_retention() -> anyhow::Result<()> {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let runtime = StateRuntime::init(
            crate::SqliteConfig::new_for_testing(home.as_path().abs()),
            "test".to_string(),
        )
        .await?;
        let id = ThreadId::new();
        runtime
            .upsert_thread(&test_thread_metadata(&home, id, home.clone()))
            .await?;
        assert!(
            runtime
                .save_generation_speed(id, "zero", 0, 1, completion())
                .await
                .is_err()
        );
        assert!(
            runtime
                .save_generation_speed(id, "zero", 1, 0, completion())
                .await
                .is_err()
        );
        assert!(
            runtime
                .save_generation_speed(id, "overflow", u64::MAX, 1, completion())
                .await
                .is_err()
        );
        for index in 0..1001 {
            runtime
                .save_generation_speed(id, &format!("turn-{index}"), 10, 1_000_000, completion())
                .await?;
        }
        let speeds = runtime.generation_speeds(id).await?;
        assert_eq!(speeds.len(), 1000);
        assert!(!speeds.contains_key("turn-0"));
        assert_eq!(
            speeds
                .get("turn-1000")
                .map(GenerationSpeedRecord::tokens_per_second),
            Some(10.0)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_write_lock_cannot_make_old_statistics_match_a_new_completion() -> anyhow::Result<()>
    {
        let home = unique_temp_dir();
        let _cleanup = scopeguard::guard(home.clone(), |path| {
            let _ = std::fs::remove_dir_all(path);
        });
        let runtime = StateRuntime::init(
            crate::SqliteConfig::new_for_testing(home.as_path().abs()),
            "test".into(),
        )
        .await?;
        let id = ThreadId::new();
        runtime
            .upsert_thread(&test_thread_metadata(&home, id, home.clone()))
            .await?;
        runtime
            .save_generation_speed(id, "turn", 200, 4_000_000, completion())
            .await?;
        let tx = runtime.pool.begin_with("BEGIN IMMEDIATE").await?;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                runtime.clear_generation_speed(id, "turn")
            )
            .await
            .is_err()
        );
        // WAL readers can still see the committed old row while the writer is blocked.
        let speeds = runtime.generation_speeds(id).await?;
        let saved = speeds
            .get("turn")
            .expect("old row survived cleanup timeout");
        assert_eq!(
            saved.for_completion(Some(10), Some(14), Some(4000)),
            Some(50.0)
        );
        for current in [(11, 14, 4000), (10, 15, 4000), (10, 14, 4001)] {
            assert_eq!(
                saved.for_completion(Some(current.0), Some(current.1), Some(current.2)),
                None
            );
        }
        assert_eq!(saved.for_completion(None, Some(14), Some(4000)), None);
        tx.rollback().await?;
        Ok(())
    }
}
