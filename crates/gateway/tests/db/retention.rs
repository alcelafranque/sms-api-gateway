use gateway::config::RetentionConfig;
use gateway::workers;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{create_app, queue};

/// Inserts `n` sent messages created `days` ago, each with a delivered
/// webhook of the same age.
async fn sent_messages(pool: &PgPool, app_id: Uuid, days: i32, n: i32) {
    sqlx::query(
        r#"WITH m AS (
               INSERT INTO messages
                   (id, app_id, direction, status, peer, body, body_sha256, created_at)
               SELECT gen_random_uuid(), $1, 'outbound', 'sent', '+33600000000', 'hello',
                      sha256('hello'), now() - make_interval(days => $2)
               FROM generate_series(1, $3)
               RETURNING id, created_at
           )
           INSERT INTO webhook_deliveries
               (id, app_id, message_id, event_type, payload, status, created_at)
           SELECT gen_random_uuid(), $1, id, 'message.sent',
                  '{"data": {"text": "hello"}}', 'delivered', created_at
           FROM m"#,
    )
    .bind(app_id)
    .bind(days)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn purge_goes_through_every_batch_and_spares_messages_in_flight(pool: PgPool) {
    let (app, _) = create_app(&pool, "app", Some("http://127.0.0.1:9/hook"), &[], false).await;
    // Several purge batches of each kind.
    sent_messages(&pool, app.id, 100, 2500).await;
    sent_messages(&pool, app.id, 400, 2500).await;
    let in_flight = queue(&pool, app.id, "+33600000000", "still queued").await;
    sqlx::query("UPDATE messages SET created_at = now() - interval '400 days' WHERE id = $1")
        .bind(in_flight.id)
        .execute(&pool)
        .await
        .unwrap();

    let mut config = RetentionConfig {
        message_body_days: 30,
        message_days: 365,
        webhook_days: 0,
        ..RetentionConfig::default()
    };
    let shutdown = CancellationToken::new();
    workers::purge(&pool, &config, &shutdown).await.unwrap();

    // (status, messages, with a text, with a purge time)
    let messages: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT status, count(*), count(body), count(body_purged_at)
         FROM messages GROUP BY status ORDER BY status",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        messages,
        [("queued".into(), 1, 1, 0), ("sent".into(), 2500, 0, 2500)]
    );
    // Deliveries are kept, without their text, detached from the deleted
    // messages: (deliveries, with a message, with a text).
    let deliveries: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(message_id), count(payload #>> '{data,text}')
         FROM webhook_deliveries",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(deliveries, (5000, 2500, 0));

    config.webhook_days = 30;
    workers::purge(&pool, &config, &shutdown).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_deliveries")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}
