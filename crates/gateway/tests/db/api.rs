use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use gateway::api::{self, AppState};
use gateway::apps;
use gateway::config::ModemKind;
use gateway::messages::{self, InsertOutcome, NewOutbound};
use gateway::modem_ctl::PauseState;
use gateway::phone::NumberPolicy;
use metrics_exporter_prometheus::PrometheusBuilder;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{config, create_app, modem, queue, wake};

fn app_state(pool: &PgPool) -> AppState {
    let config = config();
    let (dev, handle) = modem();
    AppState {
        pool: pool.clone(),
        policy: Arc::new(NumberPolicy::new(&config.validation)),
        config: Arc::new(config),
        modem: handle,
        modem_kind: ModemKind::Mock,
        dev: Some(dev),
        metrics: PrometheusBuilder::new().build_recorder().handle(),
        outbound_wake: wake(),
    }
}

fn router(pool: &PgPool) -> Router {
    api::router(app_state(pool), true)
}

async fn call(
    router: &Router,
    method: Method,
    uri: &str,
    key: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = match body {
        Some(body) => req
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (parts.status, parts.headers, json)
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn apps_only_see_their_own_messages(pool: PgPool) {
    let router = router(&pool);
    let (_, key_a) = create_app(&pool, "a", None, &[], false).await;
    let (_, key_b) = create_app(&pool, "b", None, &[], false).await;

    let send = json!({"to": "06 12 34 56 78", "text": "hello"});
    let (status, headers, msg) = call(
        &router,
        Method::POST,
        "/v1/messages",
        Some(&key_a),
        &[],
        Some(send),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        (msg["status"].as_str(), msg["to"].as_str()),
        (Some("queued"), Some("+33612345678"))
    );
    let id = msg["id"].as_str().unwrap();
    assert_eq!(headers["location"], format!("/v1/messages/{id}").as_str());
    let uri = format!("/v1/messages/{id}");

    let (status, _, body) = call(&router, Method::GET, &uri, Some(&key_a), &[], None).await;
    assert_eq!((status, body["id"].as_str()), (StatusCode::OK, Some(id)));
    let (status, _, body) = call(&router, Method::GET, &uri, Some(&key_b), &[], None).await;
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found"))
    );

    let list = |key: String| {
        let router = router.clone();
        async move {
            let (_, _, body) =
                call(&router, Method::GET, "/v1/messages", Some(&key), &[], None).await;
            body["items"].as_array().unwrap().len()
        }
    };
    assert_eq!(list(key_a.clone()).await, 1);
    assert_eq!(list(key_b.clone()).await, 0);

    // Missing, forged and disabled credentials.
    let (status, _, _) = call(&router, Method::GET, &uri, None, &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let forged = format!("{}x", &key_a[..key_a.len() - 1]);
    let (status, _, _) = call(&router, Method::GET, &uri, Some(&forged), &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    apps::set_enabled(&pool, "a", false).await.unwrap();
    let (status, _, _) = call(&router, Method::GET, &uri, Some(&key_a), &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn admins_list_unrouted_inbound_messages(pool: PgPool) {
    let router = router(&pool);
    let (app, key) = create_app(&pool, "a", None, &[], false).await;
    let (_, admin) = create_app(&pool, "ops", None, &[], true).await;
    // The outbound messages of a deleted app have no app either.
    let (gone, _) = create_app(&pool, "gone", None, &[], false).await;
    queue(&pool, gone.id, "+33612345678", "outbound").await;
    sqlx::query("DELETE FROM apps WHERE id = $1")
        .bind(gone.id)
        .execute(&pool)
        .await
        .unwrap();
    // Oldest first.
    for (age, app_id, text) in [
        (4, None, "one"),
        (3, Some(app.id), "routed"),
        (2, None, "two"),
        (1, None, "three"),
    ] {
        sqlx::query(
            "INSERT INTO messages (id, app_id, direction, status, peer, body, body_sha256,
                                   routed_by, received_at, created_at)
             VALUES ($1, $2, 'inbound', 'received', '+33700000000', $3,
                     sha256(convert_to($3, 'UTF8')),
                     CASE WHEN $2 IS NULL THEN 'none' ELSE 'default' END,
                     now(), now() - make_interval(secs => $4::int))",
        )
        .bind(Uuid::now_v7())
        .bind(app_id)
        .bind(text)
        .bind(age)
        .execute(&pool)
        .await
        .unwrap();
    }
    let list = |key: String, query: &str| {
        let router = router.clone();
        let uri = format!("/v1/messages/unrouted{query}");
        async move {
            let (status, _, body) = call(&router, Method::GET, &uri, Some(&key), &[], None).await;
            let texts: Vec<String> = body["items"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|m| m["text"].as_str().unwrap().into())
                        .collect()
                })
                .unwrap_or_default();
            (
                status,
                texts,
                body["next_cursor"].as_str().map(String::from),
            )
        }
    };

    let (status, _, _) = list(key.clone(), "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, texts, cursor) = list(admin.clone(), "?limit=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(texts, ["three", "two"]);
    let (_, texts, cursor) = list(
        admin.clone(),
        &format!("?limit=2&cursor={}", cursor.unwrap()),
    )
    .await;
    assert_eq!(texts, ["one"]);
    assert_eq!(cursor, None);
    let (_, texts, _) = list(admin.clone(), "?order=asc").await;
    assert_eq!(texts, ["one", "two", "three"]);
    // Only the parameters that apply to these messages are accepted.
    let (status, _, _) = list(admin.clone(), "?direction=inbound").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn text_length_is_limited_in_sms_segments(pool: PgPool) {
    let router = router(&pool);
    let (_, key) = create_app(&pool, "a", None, &[], false).await;
    let send = |text: String| {
        let router = router.clone();
        let key = key.clone();
        async move {
            let body = json!({"to": "+33612345678", "text": text});
            let (status, _, msg) = call(
                &router,
                Method::POST,
                "/v1/messages",
                Some(&key),
                &[],
                Some(body),
            )
            .await;
            (status, msg)
        }
    };
    // 382 × 2 septets: 764 of the 765 that fit in 5 segments.
    let (status, msg) = send("€".repeat(382)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        (msg["encoding"].as_str(), msg["segments"].as_u64()),
        (Some("gsm7"), Some(5))
    );
    let (status, msg) = send("€".repeat(383)).await;
    assert_eq!(
        (status, msg["error"]["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("validation_failed"))
    );
    // Emoji are two UCS-2 units: 168 of them exceed the 335 allowed.
    let (status, msg) = send("📡".repeat(167)).await;
    assert_eq!(
        (status, msg["encoding"].as_str(), msg["segments"].as_u64()),
        (StatusCode::ACCEPTED, Some("ucs2"), Some(5))
    );
    let (status, _) = send("📡".repeat(168)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn idempotency_key_replays_or_conflicts(pool: PgPool) {
    let router = router(&pool);
    let (_, key_a) = create_app(&pool, "a", None, &[], false).await;
    let (_, key_b) = create_app(&pool, "b", None, &[], false).await;
    let idem = [("idempotency-key", "order-1")];
    let body = json!({"to": "+33612345678", "text": "hello"});

    let (s1, _, first) = call(
        &router,
        Method::POST,
        "/v1/messages",
        Some(&key_a),
        &idem,
        Some(body.clone()),
    )
    .await;
    let (s2, h2, replay) = call(
        &router,
        Method::POST,
        "/v1/messages",
        Some(&key_a),
        &idem,
        Some(body.clone()),
    )
    .await;
    assert_eq!((s1, s2), (StatusCode::ACCEPTED, StatusCode::ACCEPTED));
    assert_eq!(first["id"], replay["id"]);
    assert_eq!(h2["idempotent-replayed"], "true");

    // Keys are scoped per app.
    let (_, _, other) = call(
        &router,
        Method::POST,
        "/v1/messages",
        Some(&key_b),
        &idem,
        Some(body),
    )
    .await;
    assert_ne!(first["id"], other["id"]);

    let changed = json!({"to": "+33612345678", "text": "different"});
    let (status, _, err) = call(
        &router,
        Method::POST,
        "/v1/messages",
        Some(&key_a),
        &idem,
        Some(changed),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["error"]["code"], "idempotency_conflict");
}

async fn send_with_key(
    router: &Router,
    key: &str,
    idempotency_key: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let body = json!({"to": "+33612345678", "text": "hello"});
    let idem = [("idempotency-key", idempotency_key)];
    call(
        router,
        Method::POST,
        "/v1/messages",
        Some(key),
        &idem,
        Some(body),
    )
    .await
}

fn retry_after(headers: &axum::http::HeaderMap) -> u64 {
    headers["retry-after"].to_str().unwrap().parse().unwrap()
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn daily_quota_refuses_new_messages_but_not_replays(pool: PgPool) {
    let mut state = app_state(&pool);
    Arc::make_mut(&mut state.config).outbound.daily_quota = 2;
    let router = api::router(state, true);
    let (_, key) = create_app(&pool, "a", None, &[], false).await;
    let (_, unlimited) = create_app(&pool, "b", None, &[], false).await;
    let req = apps::UpdateApp {
        daily_quota: Some(Some(0)),
        ..Default::default()
    };
    apps::update(&pool, "b", req).await.unwrap();

    let (status, _, first) = send_with_key(&router, &key, "k1").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _, _) = send_with_key(&router, &key, "k2").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    // Every accepted message counts, whatever became of it.
    sqlx::query("UPDATE messages SET status = 'failed' WHERE id = $1::uuid")
        .bind(first["id"].as_str())
        .execute(&pool)
        .await
        .unwrap();
    let (status, headers, err) = send_with_key(&router, &key, "k3").await;
    assert_eq!(
        (status, err["error"]["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("quota_exceeded"))
    );
    assert!((86_000..=86_400).contains(&retry_after(&headers)));

    // A replay still answers with the original message.
    let (status, headers, replay) = send_with_key(&router, &key, "k1").await;
    assert_eq!(
        (status, &replay["id"]),
        (StatusCode::ACCEPTED, &first["id"])
    );
    assert_eq!(headers["idempotent-replayed"], "true");

    // An app's own quota replaces the configured one (0 = unlimited).
    for i in 0..3 {
        let (status, _, _) = send_with_key(&router, &unlimited, &format!("u{i}")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    // Retry-After is the time until the oldest message leaves the window.
    let age = |hours: i32| {
        sqlx::query("UPDATE messages SET created_at = now() - make_interval(hours => $2) WHERE id = $1::uuid")
            .bind(first["id"].as_str())
            .bind(hours)
            .execute(&pool)
    };
    age(23).await.unwrap();
    let (status, headers, _) = send_with_key(&router, &key, "k3").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!((3_500..=3_600).contains(&retry_after(&headers)));
    // Once it has left, the refused key is still free.
    age(25).await.unwrap();
    let (status, headers, _) = send_with_key(&router, &key, "k3").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(headers.get("idempotent-replayed").is_none());
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn concurrent_inserts_cannot_exceed_the_quota(pool: PgPool) {
    let (app, _) = create_app(&pool, "a", None, &[], false).await;
    let insert = |text: String| {
        let pool = pool.clone();
        async move {
            let new = NewOutbound {
                app_id: app.id,
                to: "+33612345678",
                text: &text,
                client_ref: None,
                idempotency_key: None,
            };
            messages::insert_outbound(&pool, new, 5).await.unwrap()
        }
    };
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..20 {
        tasks.spawn(insert(format!("hello {i}")));
    }
    let mut created = 0;
    while let Some(outcome) = tasks.join_next().await {
        match outcome.unwrap() {
            InsertOutcome::Created(_) => created += 1,
            InsertOutcome::QuotaExceeded { quota: 5, .. } => {}
            _ => panic!("unexpected outcome"),
        }
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((created, stored), (5, 5));

    // A request authenticated before the app was disabled stores nothing.
    apps::set_enabled(&pool, "a", false).await.unwrap();
    assert!(matches!(
        insert("late".into()).await,
        InsertOutcome::AppDisabled
    ));
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn modem_control_requires_admin_and_persists(pool: PgPool) {
    let router = router(&pool);
    let (_, user) = create_app(&pool, "user", None, &[], false).await;
    let (_, admin) = create_app(&pool, "ops", None, &[], true).await;

    let (status, _, _) = call(
        &router,
        Method::POST,
        "/v1/modem/pause",
        Some(&user),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(&router, Method::GET, "/metrics", Some(&user), &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, info) = call(
        &router,
        Method::POST,
        "/v1/modem/pause",
        Some(&admin),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (info["paused"].as_bool(), info["session"]["state"].as_str()),
        (Some(true), Some("paused"))
    );
    let stored: Option<PauseState> = gateway::db::get_setting(&pool, api::modem::PAUSE_SETTING)
        .await
        .unwrap();
    assert!(stored.unwrap().paused);

    let (status, _, info) = call(
        &router,
        Method::POST,
        "/v1/modem/resume",
        Some(&admin),
        &[],
        None,
    )
    .await;
    assert_eq!(
        (status, info["paused"].as_bool()),
        (StatusCode::OK, Some(false))
    );
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn pause_timing_out_while_waiting_for_the_modem_leaves_state_unchanged(pool: PgPool) {
    let (_, admin) = create_app(&pool, "ops", None, &[], true).await;
    let mut state = app_state(&pool);
    Arc::make_mut(&mut state.config).server.request_timeout_secs = 1;
    let modem = state.modem.clone();
    let router = api::router(state, true);

    let session = modem.session().await.unwrap();
    let (status, _, _) = call(
        &router,
        Method::POST,
        "/v1/modem/pause",
        Some(&admin),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    drop(session);

    let stored: Option<PauseState> = gateway::db::get_setting(&pool, api::modem::PAUSE_SETTING)
        .await
        .unwrap();
    assert_eq!(stored.unwrap_or_default(), modem.pause_state());
    assert!(!modem.is_paused());
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn pause_completes_when_the_http_request_times_out_during_persistence(pool: PgPool) {
    let (_, admin) = create_app(&pool, "ops", None, &[], true).await;
    let mut state = app_state(&pool);
    Arc::make_mut(&mut state.config).server.request_timeout_secs = 1;
    let mut pause = state.modem.subscribe_pause();
    let router = api::router(state, true);

    // Let the transition take the modem lock, but block its database write
    // until the request reaches its HTTP timeout.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE gateway_settings IN SHARE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let (status, _, _) = call(
        &router,
        Method::POST,
        "/v1/modem/pause",
        Some(&admin),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    tx.commit().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), pause.wait_for(|state| state.paused))
        .await
        .unwrap()
        .unwrap();
    let stored: Option<PauseState> = gateway::db::get_setting(&pool, api::modem::PAUSE_SETTING)
        .await
        .unwrap();
    assert_eq!(stored.as_ref(), Some(&*pause.borrow()));
}
