//! Background tasks.

pub mod inbound;
pub mod outbound;

use std::sync::Arc;
use std::time::Duration;

use metrics_exporter_prometheus::PrometheusHandle;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::config::RetentionConfig;
use crate::messages;
use crate::metrics as m;
use crate::modem_ctl::ModemHandle;

/// Periodically refreshes the radio status (signal level...).
pub async fn status_refresher(
    modem: Arc<ModemHandle>,
    interval: Duration,
    shutdown: CancellationToken,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
        if let Ok(session) = modem.session().await
            && let Err(e) = session.status().await
        {
            tracing::warn!(error = %e, "cannot read modem status");
        }
    }
}

/// Publishes queue gauges and runs exporter upkeep.
pub async fn stats(pool: PgPool, metrics: PrometheusHandle, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(Duration::from_secs(15));
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
        match messages::queue_depth(&pool).await {
            Ok(depth) => {
                metrics::gauge!(m::OUTBOUND_QUEUE_DEPTH).set(depth.queued as f64);
                metrics::gauge!(m::WEBHOOK_QUEUE_DEPTH).set(depth.webhooks_pending as f64);
            }
            Err(e) => tracing::warn!(error = %e, "cannot compute queue depth"),
        }
        metrics.run_upkeep();
    }
}

/// Rows handled per statement by the retention job. A large purge, for
/// instance after lowering a retention period, runs as many short
/// statements instead of one long transaction holding its locks.
const PURGE_BATCH: i64 = 1000;

// Retention statements: each handles at most `$2` of the oldest rows older
// than `$1` days, skipping rows locked by another transaction. Messages
// still in flight are never touched.
const PURGE_BODIES: &str = "
    UPDATE messages SET body = NULL, body_purged_at = now(), updated_at = now()
    WHERE id = ANY(ARRAY(
        SELECT id FROM messages
        WHERE body IS NOT NULL AND status NOT IN ('queued', 'sending')
          AND created_at < now() - make_interval(days => $1)
        ORDER BY created_at
        LIMIT $2
        FOR NO KEY UPDATE SKIP LOCKED
    ))";
const PURGE_PAYLOAD_TEXTS: &str = "
    UPDATE webhook_deliveries
    SET payload = jsonb_set(payload, '{data,text}', 'null'), updated_at = now()
    WHERE id = ANY(ARRAY(
        SELECT id FROM webhook_deliveries
        WHERE status <> 'pending' AND payload #>> '{data,text}' IS NOT NULL
          AND created_at < now() - make_interval(days => $1)
        ORDER BY created_at
        LIMIT $2
        FOR NO KEY UPDATE SKIP LOCKED
    ))";
const DELETE_MESSAGES: &str = "
    DELETE FROM messages
    WHERE id = ANY(ARRAY(
        SELECT id FROM messages
        WHERE status NOT IN ('queued', 'sending')
          AND created_at < now() - make_interval(days => $1)
        ORDER BY created_at
        LIMIT $2
        FOR UPDATE SKIP LOCKED
    ))";
const DELETE_WEBHOOK_DELIVERIES: &str = "
    DELETE FROM webhook_deliveries
    WHERE id = ANY(ARRAY(
        SELECT id FROM webhook_deliveries
        WHERE status <> 'pending'
          AND created_at < now() - make_interval(days => $1)
        ORDER BY created_at
        LIMIT $2
        FOR UPDATE SKIP LOCKED
    ))";

/// Periodically purges old message bodies, messages and webhook deliveries.
pub async fn retention(pool: PgPool, config: RetentionConfig, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(Duration::from_secs(config.interval_secs.max(60)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = ticker.tick() => {}
        }
        purge(&pool, &config, &shutdown).await;
    }
}

/// One run of the retention job. Each rule runs on its own, so that one
/// failing does not keep the others from running. Stops between two
/// batches once `shutdown` is cancelled; the next run picks up the
/// remaining rows.
pub async fn purge(pool: &PgPool, config: &RetentionConfig, shutdown: &CancellationToken) {
    if let Some(days) = period(config.message_body_days) {
        let kind = "message_bodies";
        let purged = async {
            let bodies = in_batches(pool, shutdown, kind, PURGE_BODIES, days).await?;
            let payloads = in_batches(pool, shutdown, kind, PURGE_PAYLOAD_TEXTS, days).await?;
            Ok(bodies + payloads)
        };
        report(kind, purged.await);
    }
    if let Some(days) = period(config.message_days) {
        let kind = "messages";
        let purged = in_batches(pool, shutdown, kind, DELETE_MESSAGES, days).await;
        report(kind, purged);
    }
    if let Some(days) = period(config.webhook_days) {
        let kind = "webhook_deliveries";
        let purged = in_batches(pool, shutdown, kind, DELETE_WEBHOOK_DELIVERIES, days).await;
        report(kind, purged);
    }
}

/// The `make_interval(days => ...)` argument of a retention period, `None`
/// when the rule is disabled (`0`). Periods are range-checked at load; one
/// that does not fit an `i32` could not match any row anyway.
fn period(days: u32) -> Option<i32> {
    i32::try_from(days).ok().filter(|&days| days > 0)
}

/// Runs a retention statement until a batch handles fewer than
/// `PURGE_BATCH` rows, each batch in its own transaction. Returns the
/// number of rows handled.
async fn in_batches(
    pool: &PgPool,
    shutdown: &CancellationToken,
    kind: &'static str,
    sql: &'static str,
    days: i32,
) -> sqlx::Result<u64> {
    let mut total = 0;
    while !shutdown.is_cancelled() {
        let n = sqlx::query(sql)
            .bind(days)
            .bind(PURGE_BATCH)
            .execute(pool)
            .await?
            .rows_affected();
        if n > 0 {
            metrics::counter!(m::RETENTION_PURGED, "kind" => kind).increment(n);
        }
        total += n;
        if n < PURGE_BATCH as u64 {
            break;
        }
    }
    Ok(total)
}

fn report(kind: &'static str, purged: sqlx::Result<u64>) {
    match purged {
        Ok(0) => {}
        Ok(rows) => tracing::info!(kind, rows, "retention purge"),
        Err(e) => tracing::error!(kind, error = %e, "retention purge failed"),
    }
}
