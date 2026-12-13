use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use gateway::config::WebhookConfig;
use gateway::webhooks::{self, Dispatcher, EventType};
use sqlx::PgPool;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{create_app, make_due, queue, wake};

#[derive(Clone, Default)]
struct Receiver {
    hits: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    /// Number of upcoming requests answered with HTTP 500.
    failures: Arc<Mutex<usize>>,
}

async fn receive(State(r): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    r.hits.lock().unwrap().push((headers, body));
    let mut failures = r.failures.lock().unwrap();
    if *failures > 0 {
        *failures -= 1;
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::NO_CONTENT
    }
}

/// Accepts requests but answers none until `release` is cancelled, like an
/// endpoint that accepts connections and then hangs.
#[derive(Clone, Default)]
struct HangingReceiver {
    hits: Arc<AtomicUsize>,
    release: CancellationToken,
}

async fn hang(State(r): State<HangingReceiver>) -> StatusCode {
    r.hits.fetch_add(1, Ordering::SeqCst);
    r.release.cancelled().await;
    StatusCode::NO_CONTENT
}

/// Serves `app` on a local port; returns the webhook URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn spawn_receiver() -> (Receiver, String) {
    let receiver = Receiver::default();
    let app = Router::new()
        .route("/hook", post(receive))
        .with_state(receiver.clone());
    (receiver, serve(app).await)
}

async fn spawn_hanging_receiver() -> (HangingReceiver, String) {
    let receiver = HangingReceiver::default();
    let app = Router::new()
        .route("/hook", post(hang))
        .with_state(receiver.clone());
    (receiver, serve(app).await)
}

/// Polls `check` until it holds; fails after 5 s.
async fn wait_for(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `(status, attempts)` of a delivery and its number of logged attempts.
async fn delivery(pool: &PgPool, id: Uuid) -> (String, i32, i64) {
    sqlx::query_as(
        "SELECT status, attempts,
                (SELECT count(*) FROM webhook_attempts WHERE delivery_id = d.id)
         FROM webhook_deliveries d WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn enqueue(pool: &PgPool, app_id: Uuid) -> Uuid {
    let message = queue(pool, app_id, "+33612345678", "hello").await;
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        webhooks::enqueue(&mut conn, EventType::Sent, &message)
            .await
            .unwrap()
    );
    sqlx::query_scalar("SELECT id FROM webhook_deliveries WHERE message_id = $1")
        .bind(message.id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn dispatcher(pool: &PgPool, max_age_secs: u64) -> Arc<Dispatcher> {
    let config = WebhookConfig {
        retry_schedule_secs: vec![60],
        max_age_secs,
        ..WebhookConfig::default()
    };
    Arc::new(Dispatcher::new(pool.clone(), config, wake()).unwrap())
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn deliveries_are_signed_and_retried(pool: PgPool) {
    let (receiver, url) = spawn_receiver().await;
    let (app, _) = create_app(&pool, "otp", Some(&url), &[], false).await;
    let secret = app.webhook_secret.clone().unwrap();
    let id = enqueue(&pool, app.id).await;
    let dispatcher = dispatcher(&pool, 3600);

    *receiver.failures.lock().unwrap() = 1;
    assert_eq!(dispatcher.dispatch_once().await.unwrap(), 1);
    assert_eq!(delivery(&pool, id).await, ("pending".into(), 1, 1));
    // Next attempt scheduled per retry_schedule_secs, not before.
    assert_eq!(dispatcher.dispatch_once().await.unwrap(), 0);
    make_due(&pool).await;
    assert_eq!(dispatcher.dispatch_once().await.unwrap(), 1);
    assert_eq!(delivery(&pool, id).await, ("delivered".into(), 2, 2));

    let hits = receiver.hits.lock().unwrap();
    assert_eq!(hits.len(), 2);
    for (headers, body) in hits.iter() {
        let header = |name: &str| headers[name].to_str().unwrap().to_string();
        // Same event id on every attempt, for receiver-side dedup.
        assert_eq!(header("x-webhook-id"), id.to_string());
        assert_eq!(header("x-event-type"), "message.sent");
        let timestamp: i64 = header("x-timestamp").parse().unwrap();
        assert_eq!(
            header("x-signature"),
            webhooks::sign(&secret, timestamp, body)
        );
        let event: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(event["id"], id.to_string());
        assert_eq!(event["data"]["text"], "hello");
    }
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn deliveries_are_abandoned_after_max_age(pool: PgPool) {
    let (receiver, url) = spawn_receiver().await;
    let (app, _) = create_app(&pool, "otp", Some(&url), &[], false).await;
    let id = enqueue(&pool, app.id).await;

    *receiver.failures.lock().unwrap() = usize::MAX;
    assert_eq!(dispatcher(&pool, 0).dispatch_once().await.unwrap(), 1);
    assert_eq!(delivery(&pool, id).await, ("failed".into(), 1, 1));
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn overdue_retry_is_abandoned_without_another_request(pool: PgPool) {
    let (receiver, url) = spawn_receiver().await;
    let (app, _) = create_app(&pool, "otp", Some(&url), &[], false).await;
    let id = enqueue(&pool, app.id).await;
    let dispatcher = dispatcher(&pool, 3600);

    *receiver.failures.lock().unwrap() = 1;
    assert_eq!(dispatcher.dispatch_once().await.unwrap(), 1);
    assert_eq!(delivery(&pool, id).await, ("pending".into(), 1, 1));

    // Simulate resuming the dispatcher after the retry window has elapsed.
    sqlx::query(
        "UPDATE webhook_deliveries SET created_at = now() - interval '2 hours' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    make_due(&pool).await;
    dispatcher.dispatch_once().await.unwrap();

    assert_eq!(delivery(&pool, id).await, ("failed".into(), 1, 1));
    assert_eq!(receiver.hits.lock().unwrap().len(), 1);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn slots_are_shared_between_apps(pool: PgPool) {
    let (_, url) = spawn_receiver().await;
    for (name, events) in [("a", 3), ("b", 2), ("c", 1)] {
        let (app, _) = create_app(&pool, name, Some(&url), &[], false).await;
        for _ in 0..events {
            enqueue(&pool, app.id).await;
        }
    }
    let config = WebhookConfig {
        concurrency: 4,
        ..WebhookConfig::default()
    };
    let dispatcher = Arc::new(Dispatcher::new(pool.clone(), config, wake()).unwrap());

    // The oldest event of every app goes before the second one of any app,
    // even though a's events are all older.
    assert_eq!(dispatcher.dispatch_once().await.unwrap(), 4);
    let delivered: Vec<(String, i64)> = sqlx::query_as(
        "SELECT a.name, count(*) FILTER (WHERE d.status = 'delivered')
         FROM webhook_deliveries d JOIN apps a ON a.id = d.app_id
         GROUP BY a.name ORDER BY a.name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        delivered,
        [("a".into(), 2), ("b".into(), 1), ("c".into(), 1)]
    );
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn hanging_receiver_does_not_hold_up_other_apps(pool: PgPool) {
    let (hanging, hanging_url) = spawn_hanging_receiver().await;
    let (_, url) = spawn_receiver().await;
    let (campaign, _) = create_app(&pool, "campaign", Some(&hanging_url), &[], false).await;
    let (otp, _) = create_app(&pool, "otp", Some(&url), &[], false).await;
    // A backlog larger than all the slots.
    let mut backlog = Vec::new();
    for _ in 0..8 {
        backlog.push(enqueue(&pool, campaign.id).await);
    }
    // The test releases the hanging requests itself: they must not time out
    // first, however slow the machine, or their slots would be reused.
    let config = WebhookConfig {
        concurrency: 4,
        timeout_secs: 60,
        connect_timeout_secs: 1,
        ..WebhookConfig::default()
    };
    let wake = wake();
    let shutdown = CancellationToken::new();
    let dispatcher = Dispatcher::new(pool.clone(), config, wake.clone()).unwrap();
    let run = tokio::spawn(dispatcher.run(shutdown.clone()));

    // The hanging receiver gets half of the slots, not all of them.
    wait_for("the campaign requests", async || {
        hanging.hits.load(Ordering::SeqCst) == 2
    })
    .await;

    // Another app's event is delivered while those requests still hang.
    let id = enqueue(&pool, otp.id).await;
    wake.notify_one();
    wait_for("the otp delivery", async || {
        delivery(&pool, id).await.0 == "delivered"
    })
    .await;
    assert_eq!(hanging.hits.load(Ordering::SeqCst), 2);

    // Shutdown claims nothing more and lets the requests in flight finish
    // and be recorded.
    shutdown.cancel();
    hanging.release.cancel();
    run.await.unwrap();
    let mut outcomes = Vec::new();
    for id in backlog {
        outcomes.push(delivery(&pool, id).await);
    }
    outcomes.sort();
    let mut expected = vec![("delivered".to_string(), 1, 1); 2];
    expected.extend(vec![("pending".to_string(), 0, 0); 6]);
    assert_eq!(outcomes, expected);
}
