use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gateway::api::dev::DevModem;
use gateway::apps::{self, UpdateApp};
use gateway::config::InboundConfig;
use gateway::modem_ctl::ModemHandle;
use gateway::phone::NumberPolicy;
use gateway::workers::inbound::{InboundPoller, PollState};
use gateway::workers::outbound::OutboundWorker;
use modem::{InboundSms, InboxRef, MockModem, ModemError, ModemStatus, SendOutcome, SmsModem};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{config, create_app, deliveries, modem, queue, wake};

fn poller(pool: &PgPool, modem: &Arc<ModemHandle>, inbound: InboundConfig) -> InboundPoller {
    InboundPoller {
        pool: pool.clone(),
        modem: modem.clone(),
        config: inbound,
        timezone: chrono_tz::Europe::Paris,
        policy: Arc::new(NumberPolicy::new(&config().validation)),
        webhook_wake: wake(),
    }
}

fn mock_modem() -> (Arc<MockModem>, Arc<ModemHandle>) {
    let device = Arc::new(MockModem::default());
    let handle = Arc::new(ModemHandle::new(
        device.clone(),
        Default::default(),
        std::time::Duration::from_secs(5),
    ));
    (device, handle)
}

/// `(sender, text, app_id, routed_by)` of stored inbound messages.
async fn inbound(pool: &PgPool) -> Vec<(String, String, Option<Uuid>, String)> {
    sqlx::query_as(
        "SELECT peer, body, app_id, routed_by FROM messages
         WHERE direction = 'inbound' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn device_inbox(dev: &dyn SmsModem) -> usize {
    dev.inbox().await.unwrap().len()
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn routes_by_keyword_then_reply_then_default(pool: PgPool) {
    let hook = Some("http://127.0.0.1:9/hook");
    let (agenda, _) = create_app(&pool, "agenda", hook, &["RDV"], false).await;
    let (otp, _) = create_app(&pool, "otp", hook, &[], false).await;
    let (catchall, _) = create_app(&pool, "catchall", hook, &[], false).await;
    let replied = queue(&pool, otp.id, "+33612345678", "your code").await;
    // Queue age must not shorten the reply window after the modem sends.
    sqlx::query("UPDATE messages SET created_at = now() - interval '30 days' WHERE id = $1")
        .bind(replied.id)
        .execute(&pool)
        .await
        .unwrap();

    let dev = Arc::new(DevModem::new(chrono_tz::UTC));
    let handle = Arc::new(ModemHandle::new(
        dev.clone(),
        Default::default(),
        std::time::Duration::from_secs(5),
    ));
    OutboundWorker {
        pool: pool.clone(),
        modem: handle.clone(),
        config: config().outbound,
        wake: wake(),
        webhook_wake: wake(),
    }
    .step()
    .await
    .unwrap();
    let mut poller = poller(
        &pool,
        &handle,
        InboundConfig {
            default_app: Some("catchall".into()),
            ..InboundConfig::default()
        },
    );
    poller.timezone = chrono_tz::UTC;
    // The keyword wins over the reply correlation.
    dev.inject_inbound("+33612345678", "rdv demain 10h");
    // National format: normalized before correlation.
    dev.inject_inbound("0612345678", "merci");
    dev.inject_inbound("+33700000000", "bonjour");
    assert!(poller.poll_once(&mut PollState::default()).await.unwrap());

    let s = |v: &str| v.to_string();
    assert_eq!(
        inbound(&pool).await,
        [
            (
                s("+33612345678"),
                s("rdv demain 10h"),
                Some(agenda.id),
                s("keyword")
            ),
            (s("+33612345678"), s("merci"), Some(otp.id), s("reply")),
            (
                s("+33700000000"),
                s("bonjour"),
                Some(catchall.id),
                s("default")
            ),
        ]
    );
    assert_eq!(
        device_inbox(dev.as_ref()).await,
        0,
        "ingested messages are deleted"
    );
    let received_events: Vec<Uuid> = deliveries(&pool)
        .await
        .into_iter()
        .filter(|d| d.0 == "message.received")
        .map(|d| d.1)
        .collect();
    assert_eq!(received_events, [agenda.id, otp.id, catchall.id]);

    // Without a default app, unmatched messages are only stored.
    let store_only = self::poller(&pool, &handle, InboundConfig::default());
    dev.inject_inbound("+33700000001", "anyone?");
    store_only
        .poll_once(&mut PollState::default())
        .await
        .unwrap();
    let last = inbound(&pool).await.pop().unwrap();
    assert_eq!((last.2, last.3.as_str()), (None, "none"));
    assert_eq!(deliveries(&pool).await.len(), 4);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn replies_are_routed_when_the_device_clock_is_ahead(pool: PgPool) {
    let (otp, _) = create_app(&pool, "otp", None, &[], false).await;
    let (device, handle) = mock_modem();
    queue(&pool, otp.id, "+33612345678", "your code").await;
    OutboundWorker {
        pool: pool.clone(),
        modem: handle.clone(),
        config: config().outbound,
        wake: wake(),
        webhook_wake: wake(),
    }
    .step()
    .await
    .unwrap();

    let poller = poller(&pool, &handle, InboundConfig::default());
    // A reply received right after the send, by a device whose clock runs
    // ten minutes ahead of the gateway's.
    let ahead = chrono::Utc::now() + chrono::Duration::minutes(10);
    let device_time = ahead.with_timezone(&poller.timezone).naive_local();
    device.inject_inbound_at("+33612345678", "thanks", Some(device_time));
    // Without a device time, the reply rule is still skipped.
    device.inject_inbound_at("+33612345678", "no time", None);
    poller.poll_once(&mut PollState::default()).await.unwrap();

    let s = |v: &str| v.to_string();
    assert_eq!(
        inbound(&pool).await,
        [
            (s("+33612345678"), s("thanks"), Some(otp.id), s("reply")),
            (s("+33612345678"), s("no time"), None, s("none")),
        ]
    );
    // The reception time stays the one the device reported.
    let received_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT received_at FROM messages WHERE body = 'thanks'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(received_at > chrono::Utc::now() + chrono::Duration::minutes(9));
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn legacy_duplicate_keywords_go_to_the_oldest_app(pool: PgPool) {
    create_app(&pool, "newer", None, &[], false).await;
    let (older, _) = create_app(&pool, "older", None, &[], false).await;
    // Keywords accepted by earlier versions. Each update moves the row, so
    // that the table order is not the creation order.
    sqlx::query(
        "UPDATE apps SET inbound_keywords = CASE name
             WHEN 'older' THEN ARRAY['PAY', 'PAY NOW'] ELSE ARRAY['PAY'] END",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE apps SET created_at = created_at - interval '1 day' WHERE name = 'older'")
        .execute(&pool)
        .await
        .unwrap();

    let (dev, handle) = modem();
    let poller = poller(&pool, &handle, InboundConfig::default());
    dev.inject_inbound("+33700000000", "pay 42");
    poller.poll_once(&mut PollState::default()).await.unwrap();
    let stored = inbound(&pool).await.pop().unwrap();
    assert_eq!((stored.2, stored.3.as_str()), (Some(older.id), "keyword"));

    let issues = apps::keyword_issues(&pool).await.unwrap();
    let s = |v: &str| v.to_string();
    assert_eq!(
        issues.duplicated,
        [(s("PAY"), vec![s("older"), s("newer")])]
    );
    assert_eq!(issues.unusable, [(s("PAY NOW"), s("older"))]);
    // Updates that add no keyword still work on these apps.
    let keep = UpdateApp {
        keywords: Some(vec![s("pay")]),
        admin: Some(true),
        ..UpdateApp::default()
    };
    apps::update(&pool, "newer", keep).await.unwrap().unwrap();
    let webhook = UpdateApp {
        webhook_url: Some(Some(s("http://127.0.0.1:9/hook"))),
        ..UpdateApp::default()
    };
    apps::update(&pool, "older", webhook)
        .await
        .unwrap()
        .unwrap();
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn inbox_keeps_identical_entries_and_deduplicates_rereads(pool: PgPool) {
    let (device, handle) = mock_modem();
    let keep = poller(
        &pool,
        &handle,
        InboundConfig {
            delete_after_ingest: false,
            ..InboundConfig::default()
        },
    );
    let now = chrono::Local::now().naive_local();
    for _ in 0..2 {
        device.inject_inbound_at("+33700000000", "same time", Some(now));
        device.inject_inbound_at("+33700000000", "missing time", None);
    }
    for _ in 0..2 {
        keep.poll_once(&mut PollState::default()).await.unwrap();
    }
    let stored = inbound(&pool).await;
    for text in ["same time", "missing time"] {
        assert_eq!(stored.iter().filter(|row| row.1 == text).count(), 2);
    }

    let remove = poller(&pool, &handle, InboundConfig::default());
    remove.poll_once(&mut PollState::default()).await.unwrap();
    assert!(device.inbox().await.unwrap().is_empty());
    device.inject_inbound_at("+33700000000", "missing time", None);
    keep.poll_once(&mut PollState::default()).await.unwrap();
    assert_eq!(inbound(&pool).await.len(), 5);

    // The SMS can also be removed through the web UI during a pause. The
    // unread count drops to zero, but the first poll after the pause scans
    // the inbox anyway.
    let mut state = PollState::default();
    keep.poll_once(&mut state).await.unwrap();
    handle.pause(None).await;
    let remaining = device.inbox().await.unwrap().pop().unwrap();
    device.delete(&remaining.inbox_ref).await.unwrap();
    assert!(!keep.poll_once(&mut state).await.unwrap());
    handle.resume();
    keep.poll_once(&mut state).await.unwrap();
    device.inject_inbound_at("+33700000000", "missing time", None);
    keep.poll_once(&mut state).await.unwrap();
    assert_eq!(inbound(&pool).await.len(), 6);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn nul_characters_are_stored_as_replacement_characters(pool: PgPool) {
    let hook = Some("http://127.0.0.1:9/hook");
    let (catchall, _) = create_app(&pool, "catchall", hook, &[], false).await;
    let (device, handle) = mock_modem();
    let keep = poller(
        &pool,
        &handle,
        InboundConfig {
            delete_after_ingest: false,
            default_app: Some("catchall".into()),
            ..InboundConfig::default()
        },
    );
    device.inject_inbound("+3370000000\0", "code\0 1234");
    // The same text and hash at every scan: stored once.
    for _ in 0..2 {
        keep.poll_once(&mut PollState::default()).await.unwrap();
    }
    assert_eq!(
        inbound(&pool).await,
        [(
            "+3370000000\u{FFFD}".to_owned(),
            "code\u{FFFD} 1234".to_owned(),
            Some(catchall.id),
            "default".to_owned()
        )]
    );
    assert_eq!(deliveries(&pool).await.len(), 1);

    let remove = poller(&pool, &handle, InboundConfig::default());
    remove.poll_once(&mut PollState::default()).await.unwrap();
    assert_eq!(device_inbox(device.as_ref()).await, 0);
    assert_eq!(inbound(&pool).await.len(), 1);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn entries_that_cannot_be_stored_stay_on_the_device(pool: PgPool) {
    // Refuse one message, and the second occurrence of another.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_for_test() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.body = 'poison' OR (NEW.body = 'twin' AND NEW.inbox_occurrence = 2) THEN
                 RAISE EXCEPTION 'rejected for the test';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER reject_for_test BEFORE INSERT ON messages
             FOR EACH ROW EXECUTE FUNCTION reject_for_test();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (device, handle) = mock_modem();
    let poller = poller(&pool, &handle, InboundConfig::default());
    let now = chrono::Local::now().naive_local();
    for text in ["first", "poison", "twin", "twin", "last"] {
        device.inject_inbound_at("+33700000000", text, Some(now));
    }
    let texts = |rows: Vec<(String, String, Option<Uuid>, String)>| -> Vec<String> {
        rows.into_iter().map(|row| row.1).collect()
    };

    // The others are stored and deleted. Both twins stay: deleting the
    // stored one would let the other pass for it at the next scan.
    let mut state = PollState::default();
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(texts(inbound(&pool).await), ["first", "twin", "last"]);
    let mut left: Vec<String> = device
        .inbox()
        .await
        .unwrap()
        .into_iter()
        .map(|sms| sms.text)
        .collect();
    left.sort();
    assert_eq!(left, ["poison", "twin", "twin"]);

    sqlx::query("DROP TRIGGER reject_for_test ON messages")
        .execute(&pool)
        .await
        .unwrap();
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(
        texts(inbound(&pool).await),
        ["first", "twin", "last", "poison", "twin"]
    );
    assert_eq!(device_inbox(device.as_ref()).await, 0);
}

/// Mock device whose next deletions fail: an `Unknown` failure comes after
/// the message was deleted (the reply was lost), any other one before.
#[derive(Default)]
struct FailingDeletes {
    device: MockModem,
    faults: Mutex<VecDeque<ModemError>>,
}

#[async_trait]
impl SmsModem for FailingDeletes {
    async fn send(&self, to: &str, text: &str) -> modem::Result<SendOutcome> {
        self.device.send(to, text).await
    }

    async fn unread_count(&self) -> modem::Result<u32> {
        self.device.unread_count().await
    }

    async fn inbox(&self) -> modem::Result<Vec<InboundSms>> {
        self.device.inbox().await
    }

    async fn delete(&self, inbox_ref: &InboxRef) -> modem::Result<bool> {
        let fault = self.faults.lock().unwrap().pop_front();
        match fault {
            None => self.device.delete(inbox_ref).await,
            Some(e @ ModemError::Unknown(_)) => {
                self.device.delete(inbox_ref).await?;
                Err(e)
            }
            Some(e) => Err(e),
        }
    }

    async fn status(&self) -> modem::Result<ModemStatus> {
        self.device.status().await
    }
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn unconfirmed_deletions_do_not_swallow_later_undated_sms(pool: PgPool) {
    let device = Arc::new(FailingDeletes::default());
    let handle = Arc::new(ModemHandle::new(
        device.clone(),
        Default::default(),
        std::time::Duration::from_secs(5),
    ));
    let poller = poller(&pool, &handle, InboundConfig::default());
    // One state throughout, as in a running gateway: no restart forces a
    // full scan.
    let mut state = PollState::default();
    let receive = |count| {
        for _ in 0..count {
            device
                .device
                .inject_inbound_at("+33700000000", "missing time", None);
        }
    };
    let fail_deletes = |faults: [ModemError; 2]| *device.faults.lock().unwrap() = faults.into();
    let lost_reply = || ModemError::Unknown("reply lost".into());

    // The first deletion runs but its reply is lost, the second does not run.
    receive(2);
    fail_deletes([lost_reply(), ModemError::Unavailable("unreachable".into())]);
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(device_inbox(device.as_ref()).await, 1);
    // The entry left is still known; the occurrence above it is released.
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(inbound(&pool).await.len(), 2);
    assert_eq!(device_inbox(device.as_ref()).await, 0);

    // Both deletions run and both replies are lost.
    receive(2);
    fail_deletes([lost_reply(), lost_reply()]);
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(inbound(&pool).await.len(), 4);
    assert_eq!(device_inbox(device.as_ref()).await, 0);
    // No unread message, but the next poll scans the empty inbox and
    // releases both occurrences.
    poller.poll_once(&mut state).await.unwrap();
    receive(1);
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(inbound(&pool).await.len(), 5);
}

/// Mock device that logs sends and deletions, and holds the first deletion
/// until `resume` is notified.
#[derive(Default)]
struct HeldDeletion {
    device: MockModem,
    ops: Mutex<Vec<&'static str>>,
    deleting: Notify,
    resume: Notify,
}

#[async_trait]
impl SmsModem for HeldDeletion {
    async fn send(&self, to: &str, text: &str) -> modem::Result<SendOutcome> {
        self.ops.lock().unwrap().push("send");
        self.device.send(to, text).await
    }

    async fn unread_count(&self) -> modem::Result<u32> {
        self.device.unread_count().await
    }

    async fn inbox(&self) -> modem::Result<Vec<InboundSms>> {
        self.device.inbox().await
    }

    async fn delete(&self, inbox_ref: &InboxRef) -> modem::Result<bool> {
        let first = {
            let mut ops = self.ops.lock().unwrap();
            ops.push("delete");
            ops.len() == 1
        };
        if first {
            self.deleting.notify_one();
            self.resume.notified().await;
        }
        self.device.delete(inbox_ref).await
    }

    async fn status(&self) -> modem::Result<ModemStatus> {
        self.device.status().await
    }
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn sends_and_pause_do_not_wait_for_every_deletion(pool: PgPool) {
    let device = Arc::new(HeldDeletion::default());
    let handle = Arc::new(ModemHandle::new(
        device.clone(),
        Default::default(),
        Duration::from_secs(5),
    ));
    let (app, _) = create_app(&pool, "otp", None, &[], false).await;
    device.device.inject_inbound("+33700000000", "one");
    device.device.inject_inbound("+33700000000", "two");
    let poller = poller(&pool, &handle, InboundConfig::default());
    let poll = tokio::spawn(async move {
        let mut state = PollState::default();
        let polled = poller.poll_once(&mut state).await.unwrap();
        (poller, state, polled)
    });

    // While the first deletion holds the device, a send and a pause wait
    // for it.
    device.deleting.notified().await;
    queue(&pool, app.id, "+33612345678", "code 1234").await;
    let worker = OutboundWorker {
        pool: pool.clone(),
        modem: handle.clone(),
        config: config().outbound,
        wake: wake(),
        webhook_wake: wake(),
    };
    let send = tokio::spawn(async move { worker.step().await.unwrap() });
    let pause = tokio::spawn({
        let handle = handle.clone();
        async move { handle.pause(None).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    device.resume.notify_one();

    // Both run right after that deletion, and the pause stops the others.
    let (poller, mut state, polled) = poll.await.unwrap();
    assert!(polled);
    send.await.unwrap();
    pause.await.unwrap();
    assert_eq!(*device.ops.lock().unwrap(), ["delete", "send"]);
    assert_eq!(inbound(&pool).await.len(), 2);
    assert_eq!(device_inbox(device.as_ref()).await, 1);

    handle.resume();
    poller.poll_once(&mut state).await.unwrap();
    assert_eq!(device_inbox(device.as_ref()).await, 0);
    assert_eq!(inbound(&pool).await.len(), 2);
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn messages_left_on_the_device_are_stored_once(pool: PgPool) {
    let (dev, handle) = modem();
    let poller = poller(
        &pool,
        &handle,
        InboundConfig {
            delete_after_ingest: false,
            ..InboundConfig::default()
        },
    );
    dev.inject_inbound("+33700000000", "first");
    dev.inject_inbound("+33700000000", "second");
    // Each fresh state forces a full scan, as after a restart (or a crash
    // between storage and deletion).
    for _ in 0..3 {
        poller.poll_once(&mut PollState::default()).await.unwrap();
    }
    assert_eq!(inbound(&pool).await.len(), 2);
    assert_eq!(device_inbox(dev.as_ref()).await, 2);

    // A paused modem is not polled.
    handle.pause(None).await;
    dev.inject_inbound("+33700000000", "third");
    assert!(!poller.poll_once(&mut PollState::default()).await.unwrap());
    assert_eq!(inbound(&pool).await.len(), 2);
}
