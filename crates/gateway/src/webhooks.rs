//! Outgoing webhooks: event enqueueing, HMAC signing and the dispatcher.
//!
//! Each event is a row of `webhook_deliveries` whose id is the event id sent
//! to the receiver (`X-Webhook-Id` header and `id` field) for dedup. The
//! signature is `X-Signature: sha256=<hex(hmac_sha256(secret,
//! "<X-Timestamp>.<raw body>"))>`.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use sqlx::{PgConnection, PgPool};
use tokio::sync::Notify;
use tokio::task::{Id, JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::WebhookConfig;
use crate::messages::{Message, MessageView};
use crate::metrics as m;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Received,
    Sent,
    Failed,
    Unknown,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        match self {
            EventType::Received => "message.received",
            EventType::Sent => "message.sent",
            EventType::Failed => "message.failed",
            EventType::Unknown => "message.unknown",
        }
    }
}

#[derive(Serialize)]
struct Event<'a> {
    id: Uuid,
    #[serde(rename = "type")]
    event_type: &'a str,
    created_at: DateTime<Utc>,
    data: MessageView,
}

/// Queues `event` for `message` if its app has a webhook configured.
/// Returns whether a delivery was queued.
pub async fn enqueue(
    conn: &mut PgConnection,
    event_type: EventType,
    message: &Message,
) -> sqlx::Result<bool> {
    let Some(app_id) = message.app_id else {
        return Ok(false);
    };
    let id = Uuid::now_v7();
    let payload = serde_json::to_value(Event {
        id,
        event_type: event_type.as_str(),
        created_at: Utc::now(),
        data: MessageView::from(message),
    })
    .expect("serializable event");
    let res = sqlx::query(
        "INSERT INTO webhook_deliveries (id, app_id, message_id, event_type, payload)
         SELECT $1, a.id, $3, $4, $5 FROM apps a
         WHERE a.id = $2 AND a.enabled AND a.webhook_url IS NOT NULL",
    )
    .bind(id)
    .bind(app_id)
    .bind(message.id)
    .bind(event_type.as_str())
    .bind(payload)
    .execute(conn)
    .await?;
    Ok(res.rows_affected() == 1)
}

pub fn sign(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[derive(sqlx::FromRow)]
struct Claimed {
    id: Uuid,
    app_id: Uuid,
    event_type: String,
    payload: serde_json::Value,
    attempts: i32,
    created_at: DateTime<Utc>,
    enabled: bool,
    webhook_url: Option<String>,
    webhook_secret: Option<String>,
}

pub struct Dispatcher {
    pool: PgPool,
    config: WebhookConfig,
    client: reqwest::Client,
    wake: Arc<Notify>,
}

impl Dispatcher {
    pub fn new(pool: PgPool, config: WebhookConfig, wake: Arc<Notify>) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("sms-gateway/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            pool,
            config,
            client,
            wake,
        })
    }

    /// Attempts due deliveries until `shutdown`, keeping up to
    /// `concurrency` of them in flight: a slot is refilled as soon as its
    /// delivery finishes. In-flight requests are short (bounded by the HTTP
    /// timeout) and run to completion on shutdown, so their outcome is
    /// recorded.
    pub async fn run(self, shutdown: CancellationToken) {
        let this = Arc::new(self);
        let idle = Duration::from_millis(this.config.poll_interval_ms);
        let mut in_flight = InFlight::default();
        while !shutdown.is_cancelled() {
            in_flight.reap();
            if let Err(e) = this.fill(&mut in_flight).await {
                tracing::error!(error = %e, "webhook claim failed");
            }
            // Claim again as soon as a slot frees up. While a slot is free,
            // also on new events, and periodically for retries that became
            // due.
            let free = in_flight.len() < this.config.concurrency;
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(()) = in_flight.join_next() => {}
                _ = this.wake.notified(), if free => {}
                _ = tokio::time::sleep(idle), if free => {}
            }
        }
        while in_flight.join_next().await.is_some() {}
        tracing::info!("webhook dispatcher stopped");
    }

    /// Claims due deliveries for every slot, waits for them to finish and
    /// returns how many were claimed. `run` instead refills each slot as
    /// soon as it frees up.
    pub async fn dispatch_once(self: &Arc<Self>) -> sqlx::Result<usize> {
        let mut in_flight = InFlight::default();
        let n = self.fill(&mut in_flight).await?;
        while in_flight.join_next().await.is_some() {}
        Ok(n)
    }

    /// Claims due deliveries for the free slots and starts them; returns how
    /// many were claimed. Only what can start right away is claimed, so a
    /// lease never runs out while its delivery waits for a slot.
    async fn fill(self: &Arc<Self>, in_flight: &mut InFlight) -> sqlx::Result<usize> {
        let free = self.config.concurrency.saturating_sub(in_flight.len());
        if free == 0 {
            return Ok(0);
        }
        let claimed = self.claim(free, &in_flight.per_app).await?;
        let n = claimed.len();
        for delivery in claimed {
            let this = self.clone();
            in_flight.spawn(delivery.app_id, async move { this.deliver(delivery).await });
        }
        Ok(n)
    }

    /// Leases up to `limit` due deliveries: pushing `next_attempt_at`
    /// forward hides them from other dispatchers while being attempted and
    /// lets them come back if this process dies.
    ///
    /// The claim is fair across apps. An app never has more than
    /// [`per_app_limit`] deliveries in flight (`in_flight` counts those
    /// already running), so a receiver that hangs cannot hold every slot.
    /// The due deliveries of each app are ranked by due time and an app's
    /// n-th slot is served before any app's (n+1)-th, so the backlog of one
    /// app does not delay the events of the others.
    async fn claim(
        &self,
        limit: usize,
        in_flight: &HashMap<Uuid, usize>,
    ) -> sqlx::Result<Vec<Claimed>> {
        let lease = self
            .config
            .timeout_secs
            .saturating_add(self.config.connect_timeout_secs)
            .saturating_add(30) as f64;
        let (apps, counts): (Vec<Uuid>, Vec<i64>) =
            in_flight.iter().map(|(&app, &n)| (app, n as i64)).unzip();
        sqlx::query_as(
            "WITH ranked AS (
                SELECT d.id, d.next_attempt_at,
                       COALESCE(f.n, 0) + row_number() OVER (
                           PARTITION BY d.app_id ORDER BY d.next_attempt_at, d.id
                       ) AS slot
                FROM webhook_deliveries d
                LEFT JOIN unnest($3::uuid[], $4::int8[]) AS f (app_id, n)
                       ON f.app_id = d.app_id
                WHERE d.status = 'pending' AND d.next_attempt_at <= now()
             ),
             due AS (
                SELECT d.id FROM webhook_deliveries d JOIN ranked r ON r.id = d.id
                WHERE r.slot <= $5 AND d.status = 'pending' AND d.next_attempt_at <= now()
                ORDER BY r.slot, r.next_attempt_at, d.id
                LIMIT $1
                FOR UPDATE OF d SKIP LOCKED
             )
             UPDATE webhook_deliveries d
             SET next_attempt_at = now() + make_interval(secs => $2), updated_at = now()
             FROM due, apps a
             WHERE d.id = due.id AND a.id = d.app_id
             RETURNING d.id, d.app_id, d.event_type, d.payload, d.attempts, d.created_at,
                       a.enabled, a.webhook_url, a.webhook_secret",
        )
        .bind(limit as i64)
        .bind(lease)
        .bind(apps)
        .bind(counts)
        .bind(per_app_limit(self.config.concurrency) as i64)
        .fetch_all(&self.pool)
        .await
    }

    async fn deliver(&self, d: Claimed) {
        let max_age = Duration::from_secs(self.config.max_age_secs);
        let expired = |at: DateTime<Utc>| {
            at.signed_duration_since(d.created_at)
                .to_std()
                .is_ok_and(|age| age >= max_age)
        };
        // The age limit applies to retries. Always allow the first attempt.
        if d.attempts > 0 && expired(Utc::now()) {
            tracing::warn!(event_id = %d.id, attempts = d.attempts, "webhook retry expired");
            metrics::counter!(m::WEBHOOK_DELIVERIES, "outcome" => "failed").increment(1);
            self.finish(
                d.id,
                d.attempts,
                "failed",
                None,
                Some("webhook retry window expired"),
                None,
            )
            .await;
            return;
        }

        let (url, secret) = match (d.enabled, d.webhook_url, d.webhook_secret) {
            (true, Some(url), Some(secret)) => (url, secret),
            _ => {
                self.finish(
                    d.id,
                    d.attempts,
                    "failed",
                    None,
                    Some("app disabled or webhook removed"),
                    None,
                )
                .await;
                metrics::counter!(m::WEBHOOK_DELIVERIES, "outcome" => "dropped").increment(1);
                return;
            }
        };
        let body = serde_json::to_vec(&d.payload).expect("serializable payload");
        let timestamp = Utc::now().timestamp();
        let started = Instant::now();
        let result = self
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Webhook-Id", d.id.to_string())
            .header("X-Event-Type", &d.event_type)
            .header("X-Timestamp", timestamp.to_string())
            .header("X-Signature", sign(&secret, timestamp, &body))
            .body(body)
            .send()
            .await;
        let elapsed = started.elapsed();
        let (status_code, error) = match result {
            Ok(resp) if resp.status().is_success() => (Some(resp.status().as_u16()), None),
            Ok(resp) => (
                Some(resp.status().as_u16()),
                Some(format!("HTTP {}", resp.status())),
            ),
            Err(e) => (None, Some(describe_reqwest_error(e))),
        };
        let attempts = d.attempts + 1;
        if let Err(e) = sqlx::query(
            "INSERT INTO webhook_attempts (delivery_id, status_code, error, duration_ms)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(d.id)
        .bind(status_code.map(i32::from))
        .bind(&error)
        .bind(elapsed.as_millis().min(i32::MAX as u128) as i32)
        .execute(&self.pool)
        .await
        {
            tracing::error!(error = %e, "cannot record webhook attempt");
        }

        let Some(error) = error else {
            tracing::info!(event_id = %d.id, event = %d.event_type, attempts, "webhook delivered");
            metrics::counter!(m::WEBHOOK_DELIVERIES, "outcome" => "delivered").increment(1);
            self.finish(d.id, attempts, "delivered", status_code, None, None)
                .await;
            return;
        };

        let schedule = &self.config.retry_schedule_secs;
        let delay = schedule[(d.attempts as usize).min(schedule.len() - 1)];
        // A retry too far ahead to be represented is past any age limit.
        let next = i64::try_from(delay)
            .ok()
            .and_then(chrono::Duration::try_seconds)
            .and_then(|delay| Utc::now().checked_add_signed(delay))
            .filter(|&next| !expired(next));
        if let Some(next) = next {
            tracing::info!(event_id = %d.id, attempts, %error, retry_in_secs = delay, "webhook failed, will retry");
            metrics::counter!(m::WEBHOOK_DELIVERIES, "outcome" => "retry").increment(1);
            self.finish(
                d.id,
                attempts,
                "pending",
                status_code,
                Some(&error),
                Some(next),
            )
            .await;
        } else {
            tracing::warn!(event_id = %d.id, attempts, %error, "webhook abandoned");
            metrics::counter!(m::WEBHOOK_DELIVERIES, "outcome" => "failed").increment(1);
            self.finish(d.id, attempts, "failed", status_code, Some(&error), None)
                .await;
        }
    }

    async fn finish(
        &self,
        id: Uuid,
        attempts: i32,
        status: &str,
        status_code: Option<u16>,
        error: Option<&str>,
        next: Option<DateTime<Utc>>,
    ) {
        let res = sqlx::query(
            "UPDATE webhook_deliveries
             SET status = $2, attempts = $3, last_status_code = $4, last_error = $5,
                 next_attempt_at = COALESCE($6, next_attempt_at),
                 delivered_at = CASE WHEN $2 = 'delivered' THEN now() END,
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .bind(attempts)
        .bind(status_code.map(i32::from))
        .bind(error)
        .bind(next)
        .execute(&self.pool)
        .await;
        if let Err(e) = res {
            tracing::error!(error = %e, "cannot update webhook delivery");
        }
    }
}

/// Deliveries one app may have in flight: half of the slots, rounded up,
/// so that a slow or unreachable receiver leaves the others to the other
/// apps.
fn per_app_limit(concurrency: usize) -> usize {
    concurrency.div_ceil(2)
}

/// Deliveries being attempted by this process, counted per app.
#[derive(Default)]
struct InFlight {
    tasks: JoinSet<()>,
    app_of: HashMap<Id, Uuid>,
    per_app: HashMap<Uuid, usize>,
}

impl InFlight {
    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn spawn(&mut self, app_id: Uuid, task: impl Future<Output = ()> + Send + 'static) {
        let handle = self.tasks.spawn(task);
        self.app_of.insert(handle.id(), app_id);
        *self.per_app.entry(app_id).or_default() += 1;
    }

    /// Waits for a delivery to finish; `None` when none is in flight.
    async fn join_next(&mut self) -> Option<()> {
        let res = self.tasks.join_next_with_id().await?;
        self.release(res);
        Some(())
    }

    /// Frees the slots of the deliveries that already finished.
    fn reap(&mut self) {
        while let Some(res) = self.tasks.try_join_next_with_id() {
            self.release(res);
        }
    }

    fn release(&mut self, res: Result<(Id, ()), JoinError>) {
        let id = match res {
            Ok((id, ())) => id,
            Err(e) => {
                tracing::error!(error = %e, "webhook task panicked");
                e.id()
            }
        };
        let Some(app_id) = self.app_of.remove(&id) else {
            return;
        };
        if let Entry::Occupied(mut n) = self.per_app.entry(app_id) {
            *n.get_mut() -= 1;
            if *n.get() == 0 {
                n.remove();
            }
        }
    }
}

fn describe_reqwest_error(e: reqwest::Error) -> String {
    // The URL may embed credentials: never include it.
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        source = s.source();
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_hmac_sha256_of_timestamp_dot_body() {
        // Reference value computed independently:
        // python3 -c 'import hmac,hashlib;print(hmac.new(b"whsec_test",
        //   b"1700000000.{\"a\":1}", hashlib.sha256).hexdigest())'
        assert_eq!(
            sign("whsec_test", 1_700_000_000, br#"{"a":1}"#),
            "sha256=38877139021993b830af32feea6e18a8da83eb2f6e49ee50bd9e4cf4ca4d3789"
        );
    }
}
