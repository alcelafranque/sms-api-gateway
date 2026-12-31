//! Inbound poller: reads the device inbox, stores new messages, deletes them
//! from the device and queues `message.received` webhooks.
//!
//! List the inbox, insert messages and webhook deliveries in one
//! transaction, wake the dispatcher, then delete from the device. Each
//! message is inserted in its own savepoint: one that cannot be stored stays
//! on the device and does not hold up the others. A later scan deduplicates
//! entries still on the device by sender, reception time, text hash and
//! occurrence.
//!
//! The device is held for the unread count and the listing, then released:
//! storage needs no device, and each deletion takes the device again, so
//! that sends, a pause or a status read can run between two deletions.
//!
//! A message without a readable device time keeps its dedup key only while
//! it is on the device: the key is released after a confirmed deletion, or
//! by the first scan that no longer lists it. Any deletion with another
//! outcome forces a full scan at the next poll, so that this happens before
//! a new identical SMS can arrive.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use modem::InboundSms;
use sqlx::{Acquire, PgConnection, PgPool};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::apps::{self, App};
use crate::config::InboundConfig;
use crate::messages::{MESSAGE_COLUMNS, Message, sha256};
use crate::metrics as m;
use crate::modem_ctl::{ModemHandle, ModemSession};
use crate::phone::{Masked, NumberPolicy};
use crate::webhooks::{self, EventType};

pub struct InboundPoller {
    pub pool: PgPool,
    pub modem: Arc<ModemHandle>,
    pub config: InboundConfig,
    pub timezone: Tz,
    pub policy: Arc<NumberPolicy>,
    pub webhook_wake: Arc<Notify>,
}

/// What identifies a stored inbound message, besides its occurrence number.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Fingerprint {
    /// Sender as normalized by the gateway.
    peer: String,
    device_time: Option<NaiveDateTime>,
    /// Raw device time when it cannot be parsed, empty otherwise.
    raw_time: String,
    body_sha256: Vec<u8>,
}

/// An inbox entry in the form it is stored in.
struct Entry<'a> {
    sms: &'a InboundSms,
    text: String,
    fingerprint: Fingerprint,
    occurrence: i32,
}

/// Outcome of [`InboundPoller::store`].
struct Stored {
    queued_webhooks: bool,
    /// Per inbox entry, whether it may be deleted from the device: it is in
    /// the database, and so is every identical entry of the listing.
    deletable: Vec<bool>,
}

/// Result of an inbox scan.
struct Scan {
    inbox: Vec<InboundSms>,
    listed_at: Instant,
    /// Unread count read just before the listing.
    unread: u32,
}

#[derive(Default)]
pub struct PollState {
    /// `None` forces a full scan at the next poll.
    last_full_scan: Option<Instant>,
    /// Unread count seen at the last scan, to avoid rescanning an unchanged
    /// inbox when messages are kept on the device.
    unread_at_last_scan: Option<u32>,
}

impl InboundPoller {
    pub async fn run(self, shutdown: CancellationToken) {
        let mut ticker =
            tokio::time::interval(Duration::from_secs(self.config.poll_interval_secs.max(1)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut state = PollState::default();
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ticker.tick() => {}
            }
            if let Err(e) = self.poll_once(&mut state).await {
                tracing::warn!(error = %e, "inbox poll failed");
            }
        }
        tracing::info!("inbound poller stopped");
    }

    /// One poll cycle; returns `false` when skipped because the modem is
    /// paused.
    pub async fn poll_once(&self, state: &mut PollState) -> anyhow::Result<bool> {
        let Ok(session) = self.modem.session().await else {
            // A pause lets someone use the device web UI, which can delete
            // messages: scan the whole inbox once it ends.
            state.last_full_scan = None;
            return Ok(false);
        };
        let scan = self.scan(&session, state).await?;
        drop(session);
        if let Some(scan) = scan {
            self.ingest(state, scan).await?;
        }
        self.modem.set_last_poll(Utc::now());
        Ok(true)
    }

    /// Checks the unread count and lists the inbox when a scan is due.
    async fn scan(
        &self,
        session: &ModemSession<'_>,
        state: &PollState,
    ) -> anyhow::Result<Option<Scan>> {
        let unread = session.unread_count().await?;
        let full_due = state.last_full_scan.is_none_or(|t| {
            t.elapsed() >= Duration::from_secs(self.config.full_scan_interval_secs)
        });
        let news = unread > 0
            && (self.config.delete_after_ingest || state.unread_at_last_scan != Some(unread));
        if !news && !full_due {
            return Ok(None);
        }
        Ok(Some(Scan {
            inbox: session.inbox().await?,
            listed_at: Instant::now(),
            unread,
        }))
    }

    async fn ingest(&self, state: &mut PollState, scan: Scan) -> anyhow::Result<()> {
        let stored = self.store(&scan.inbox).await?;
        state.unread_at_last_scan = Some(scan.unread);
        if stored.queued_webhooks {
            self.webhook_wake.notify_one();
        }
        // An entry that could not be stored stays on the device: scan again
        // at the next poll to retry it.
        let all_stored = stored.deletable.iter().all(|ok| *ok);
        if !self.config.delete_after_ingest || scan.inbox.is_empty() {
            state.last_full_scan = all_stored.then_some(scan.listed_at);
            return Ok(());
        }

        // Until every deletion is confirmed, including the release of its
        // dedup key, the next poll must scan the inbox again: this also
        // covers an early return on a database error.
        state.last_full_scan = None;
        if self.delete_ingested(&scan.inbox, &stored.deletable).await? && all_stored {
            state.last_full_scan = Some(scan.listed_at);
        }
        Ok(())
    }

    /// Deletes stored messages from the device; returns whether the device
    /// confirmed every deletion.
    ///
    /// Each deletion takes the device for itself. Waiting for it queues
    /// behind the device users already waiting (the lock is fair), so a send
    /// waits for one deletion at most, and a pause stops the deletions.
    async fn delete_ingested(
        &self,
        inbox: &[InboundSms],
        deletable: &[bool],
    ) -> anyhow::Result<bool> {
        let mut confirmed = true;
        // From the last listed entry backwards: on the TP-Link, a deletion
        // moves the entries listed after it, never the ones before.
        for (sms, _) in inbox.iter().zip(deletable).rev().filter(|(_, ok)| **ok) {
            let Ok(session) = self.modem.session().await else {
                tracing::info!("modem paused, remaining deletions left for the next scan");
                return Ok(false);
            };
            let deleted = session.delete(&sms.inbox_ref).await;
            drop(session);
            match deleted {
                Ok(true) => {
                    if sms.received_at.is_none() {
                        self.record_undated_deletion(sms).await?;
                    }
                }
                Ok(false) => {
                    tracing::debug!(
                        index = sms.inbox_ref.index,
                        "SMS not found where listed, left for the next scan"
                    );
                    confirmed = false;
                }
                Err(e) => {
                    // Even a timeout reported as `Unavailable` may come after
                    // the device executed the deletion.
                    tracing::warn!(index = sms.inbox_ref.index, error = %e, "cannot delete SMS from the device");
                    confirmed = false;
                    if e.is_retryable() {
                        break; // device unreachable: retry at the next scan
                    }
                }
            }
        }
        Ok(confirmed)
    }

    /// Stores new messages, each in its own savepoint: an entry that cannot
    /// be stored is logged and skipped, and stays on the device.
    ///
    /// The listing must be complete: an undated occurrence it does not
    /// contain is considered gone from the device.
    async fn store(&self, inbox: &[InboundSms]) -> anyhow::Result<Stored> {
        let keyword_apps = apps::with_keywords(&self.pool).await?;
        let default_app = match &self.config.default_app {
            Some(name) => apps::find_by_name(&self.pool, name)
                .await?
                .filter(|a| a.enabled),
            None => None,
        };

        // Number identical entries, so that each one is stored.
        let mut counts: HashMap<Fingerprint, i32> = HashMap::new();
        let entries: Vec<_> = inbox
            .iter()
            .map(|sms| {
                let (text, fingerprint) = self.stored_form(sms);
                let count = counts.entry(fingerprint.clone()).or_default();
                *count += 1;
                Entry {
                    sms,
                    text,
                    fingerprint,
                    occurrence: *count,
                }
            })
            .collect();

        let mut tx = self.pool.begin().await?;
        release_unlisted_undated(&mut tx, &counts).await?;
        let mut queued_webhooks = false;
        let mut unrouted = 0;
        let mut stored = Vec::with_capacity(entries.len());
        let mut failed = HashSet::new();
        let scanned_at = Utc::now();
        for entry in &entries {
            let mut savepoint = tx.begin().await?;
            let inserted = self
                .insert(
                    &mut savepoint,
                    entry,
                    scanned_at,
                    &keyword_apps,
                    default_app.as_ref(),
                )
                .await;
            match inserted {
                Ok(inserted) => {
                    savepoint.commit().await?;
                    stored.push(true);
                    let Some((message, routed_by, queued)) = inserted else {
                        continue; // already stored by a previous scan
                    };
                    tracing::info!(
                        message_id = %message.id,
                        from = %Masked(&entry.fingerprint.peer),
                        routed_by,
                        "inbound message stored"
                    );
                    metrics::counter!(m::INBOUND_MESSAGES, "routed_by" => routed_by).increment(1);
                    queued_webhooks |= queued;
                    if routed_by == "none" {
                        unrouted += 1;
                    }
                }
                Err(e) => {
                    savepoint.rollback().await?;
                    tracing::warn!(
                        index = entry.sms.inbox_ref.index,
                        from = %Masked(&entry.fingerprint.peer),
                        error = %e,
                        "cannot store inbound message, left on the device"
                    );
                    stored.push(false);
                    failed.insert(&entry.fingerprint);
                }
            }
        }
        tx.commit().await?;
        // With a default app that exists and is enabled, every message is
        // routed to some app.
        if let Some(name) = &self.config.default_app
            && unrouted > 0
        {
            tracing::warn!(
                default_app = %name,
                count = unrouted,
                "inbound SMS stored without an app: inbound.default_app names no enabled app"
            );
        }
        // Deleting an identical entry would let the one left on the device
        // take its occurrence number at the next scan, and be taken for it.
        let deletable = entries
            .iter()
            .zip(stored)
            .map(|(entry, ok)| ok && !failed.contains(&entry.fingerprint))
            .collect();
        Ok(Stored {
            queued_webhooks,
            deletable,
        })
    }

    /// Text and fingerprint of an entry as stored. PostgreSQL refuses U+0000
    /// in `text` and `jsonb` values: it is replaced with U+FFFD, the same way
    /// at every scan.
    fn stored_form(&self, sms: &InboundSms) -> (String, Fingerprint) {
        let text = replace_nul(&sms.text);
        let fingerprint = Fingerprint {
            peer: self.policy.sender(&replace_nul(&sms.from)),
            device_time: sms.received_at,
            raw_time: replace_nul(&sms.unparsed_received_at),
            body_sha256: sha256(&text),
        };
        (text, fingerprint)
    }

    /// Routes and inserts an entry unless already stored; returns the new
    /// message, its routing rule, and whether a webhook delivery was queued.
    async fn insert(
        &self,
        conn: &mut PgConnection,
        entry: &Entry<'_>,
        scanned_at: DateTime<Utc>,
        keyword_apps: &[App],
        default_app: Option<&App>,
    ) -> sqlx::Result<Option<(Message, &'static str, bool)>> {
        let Fingerprint {
            peer,
            device_time,
            raw_time,
            body_sha256,
        } = &entry.fingerprint;
        // The message was received before the scan: a later device time
        // means the device clock runs ahead of the gateway's.
        let reply_timestamp = device_time
            .and_then(|at| self.timezone.from_local_datetime(&at).single())
            .map(|at| at.with_timezone(&Utc).min(scanned_at));
        let received_at = device_time.map(|at| device_time_to_utc(self.timezone, at));
        let (app_id, routed_by) = self
            .route(
                conn,
                peer,
                &entry.text,
                reply_timestamp,
                keyword_apps,
                default_app,
            )
            .await?;
        let inserted: Option<Message> = sqlx::query_as(&format!(
            "INSERT INTO messages (id, app_id, direction, status, peer, body, body_sha256,
                                   device_received_at, received_at, routed_by,
                                   unparsed_device_time, inbox_occurrence)
             VALUES ($1, $2, 'inbound', 'received', $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (
                peer, COALESCE(device_received_at, '-infinity'::timestamp),
                unparsed_device_time, body_sha256, inbox_occurrence
             ) WHERE direction = 'inbound'
                 AND (device_received_at IS NOT NULL OR inbox_removed_at IS NULL)
             DO NOTHING
             RETURNING {MESSAGE_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(app_id)
        .bind(peer)
        .bind(&entry.text)
        .bind(body_sha256)
        .bind(device_time)
        .bind(received_at.unwrap_or(scanned_at))
        .bind(routed_by)
        .bind(raw_time)
        .bind(entry.occurrence)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(message) = inserted else {
            return Ok(None);
        };
        let queued = webhooks::enqueue(conn, EventType::Received, &message).await?;
        Ok(Some((message, routed_by, queued)))
    }

    /// An undated fingerprint can be reused by a later SMS: once the device
    /// confirmed a deletion, release its highest active occurrence, keeping
    /// the remaining occurrence numbers contiguous.
    async fn record_undated_deletion(&self, sms: &InboundSms) -> sqlx::Result<()> {
        let (_, fingerprint) = self.stored_form(sms);
        sqlx::query(
            "UPDATE messages SET inbox_removed_at = now() WHERE id = (
                 SELECT id FROM messages
                 WHERE direction = 'inbound' AND device_received_at IS NULL
                   AND inbox_removed_at IS NULL
                   AND peer = $1 AND unparsed_device_time = $2 AND body_sha256 = $3
                 ORDER BY inbox_occurrence DESC
                 LIMIT 1
             )",
        )
        .bind(fingerprint.peer)
        .bind(fingerprint.raw_time)
        .bind(fingerprint.body_sha256)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Keyword prefix, then reply correlation, then the default app.
    async fn route(
        &self,
        conn: &mut PgConnection,
        from: &str,
        text: &str,
        received_at: Option<DateTime<Utc>>,
        keyword_apps: &[App],
        default_app: Option<&App>,
    ) -> sqlx::Result<(Option<Uuid>, &'static str)> {
        if let Some(app) = keyword_app(text, keyword_apps) {
            return Ok((Some(app.id), "keyword"));
        }
        let replied: Option<Uuid> = sqlx::query_scalar(
            "SELECT m.app_id FROM messages m JOIN apps a ON a.id = m.app_id
             WHERE m.direction = 'outbound' AND m.peer = $1 AND a.enabled
               AND m.status IN ('sent', 'submitted', 'unknown', 'sending')
               AND COALESCE(m.send_attempted_at, m.sent_at) <= $3::timestamptz
               AND COALESCE(m.send_attempted_at, m.sent_at) > $3::timestamptz - make_interval(hours => $2)
             ORDER BY COALESCE(m.send_attempted_at, m.sent_at) DESC, m.id DESC
             LIMIT 1",
        )
        .bind(from)
        .bind(i32::try_from(self.config.reply_window_hours).unwrap_or(i32::MAX))
        .bind(received_at)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(app_id) = replied {
            return Ok((Some(app_id), "reply"));
        }
        if let Some(app) = default_app {
            return Ok((Some(app.id), "default"));
        }
        Ok((None, "none"))
    }
}

/// Logs a warning for each routing setting that sends inbound SMS
/// elsewhere than configured. Only advisory: the gateway starts anyway, as
/// apps can be created or changed while it runs.
pub async fn check_routing(pool: &PgPool, config: &InboundConfig) {
    if let Err(e) = log_routing_problems(pool, config).await {
        tracing::warn!(error = %e, "cannot check the inbound routing settings");
    }
}

async fn log_routing_problems(pool: &PgPool, config: &InboundConfig) -> sqlx::Result<()> {
    if let Some(name) = &config.default_app {
        match apps::find_by_name(pool, name).await? {
            None => tracing::warn!(
                default_app = %name,
                "inbound.default_app names no app: inbound SMS matching no keyword nor reply \
                 are stored without an app until it is created"
            ),
            Some(app) if !app.enabled => tracing::warn!(
                default_app = %name,
                "inbound.default_app names a disabled app: inbound SMS matching no keyword \
                 nor reply are stored without an app until it is enabled"
            ),
            Some(_) => {}
        }
    }
    let issues = apps::keyword_issues(pool).await?;
    if !issues.duplicated.is_empty() || !issues.unusable.is_empty() {
        let duplicated: Vec<String> = issues
            .duplicated
            .iter()
            .map(|(keyword, apps)| format!("{keyword:?} ({})", apps.join(", ")))
            .collect();
        let unusable: Vec<String> = issues
            .unusable
            .iter()
            .map(|(keyword, app)| format!("{keyword:?} ({app})"))
            .collect();
        tracing::warn!(
            duplicated = %duplicated.join("; "),
            unusable = %unusable.join("; "),
            "inbound keywords owned by several apps go to the oldest enabled one (listed \
             first), unusable keywords never match: change them with `sms-gateway app update`"
        );
    }
    Ok(())
}

/// Releases the dedup key of the undated occurrences a complete listing no
/// longer contains: per fingerprint, the active occurrences numbered above
/// the count listed, which is zero for a fingerprint absent from it. The
/// listed entries keep the numbers `1..=count`.
async fn release_unlisted_undated(
    conn: &mut PgConnection,
    listed: &HashMap<Fingerprint, i32>,
) -> sqlx::Result<()> {
    let (mut peers, mut raw_times, mut hashes, mut counts) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (fingerprint, count) in listed {
        if fingerprint.device_time.is_none() {
            peers.push(fingerprint.peer.as_str());
            raw_times.push(fingerprint.raw_time.as_str());
            hashes.push(fingerprint.body_sha256.as_slice());
            counts.push(*count);
        }
    }
    sqlx::query(
        "UPDATE messages m SET inbox_removed_at = now()
         WHERE m.direction = 'inbound' AND m.device_received_at IS NULL
           AND m.inbox_removed_at IS NULL
           AND m.inbox_occurrence > COALESCE((
               SELECT listed.count
               FROM unnest($1::text[], $2::text[], $3::bytea[], $4::int4[])
                   AS listed (peer, raw_time, body_sha256, count)
               WHERE listed.peer = m.peer AND listed.raw_time = m.unparsed_device_time
                 AND listed.body_sha256 = m.body_sha256
           ), 0)",
    )
    .bind(peers)
    .bind(raw_times)
    .bind(hashes)
    .bind(counts)
    .execute(conn)
    .await?;
    Ok(())
}

/// Replaces U+0000, which PostgreSQL refuses in `text` and `jsonb` values.
fn replace_nul(s: &str) -> String {
    s.replace('\0', "\u{FFFD}")
}

/// The app whose keyword is the first word of `text` (case-insensitive),
/// the first one in `apps` if several own it.
pub fn keyword_app<'a>(text: &str, apps: &'a [App]) -> Option<&'a App> {
    let first = text.split_whitespace().next()?.to_uppercase();
    apps.iter().find(|a| a.inbound_keywords.contains(&first))
}

/// Converts the naive local time reported by the device to UTC.
pub fn device_time_to_utc(tz: Tz, local: NaiveDateTime) -> DateTime<Utc> {
    match tz.from_local_datetime(&local).earliest() {
        Some(t) => t.with_timezone(&Utc),
        // Inside a DST gap the device clock cannot legitimately show this
        // time: shift by one hour.
        None => tz
            .from_local_datetime(&(local + chrono::Duration::hours(1)))
            .earliest()
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(|| local.and_utc()),
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn app(name: &str, keywords: &[&str]) -> App {
        App {
            id: Uuid::now_v7(),
            name: name.into(),
            key_prefix: String::new(),
            key_hash: Vec::new(),
            admin: false,
            enabled: true,
            webhook_url: None,
            webhook_secret: None,
            inbound_keywords: keywords.iter().map(|k| k.to_string()).collect(),
            daily_quota: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn keyword_is_the_first_word_case_insensitive() {
        let apps = [app("agenda", &["RDV"]), app("stop", &["STOP"])];
        assert_eq!(
            keyword_app("  rdv demain 10h", &apps).unwrap().name,
            "agenda"
        );
        assert_eq!(keyword_app("Stop", &apps).unwrap().name, "stop");
        // Not a prefix match, and only the first word counts.
        assert!(keyword_app("RDVS demain", &apps).is_none());
        assert!(keyword_app("ok pour le rdv", &apps).is_none());
        assert!(keyword_app("", &apps).is_none());
    }

    #[test]
    fn device_time_converts_with_dst() {
        let tz: Tz = "Europe/Paris".parse().unwrap();
        let at = |d: u32, m: u32, h: u32, min: u32| {
            NaiveDate::from_ymd_opt(2026, m, d)
                .unwrap()
                .and_hms_opt(h, min, 0)
                .unwrap()
        };
        // Winter (UTC+1) and summer (UTC+2).
        assert_eq!(
            device_time_to_utc(tz, at(15, 1, 12, 0)),
            at(15, 1, 11, 0).and_utc()
        );
        assert_eq!(
            device_time_to_utc(tz, at(15, 7, 12, 0)),
            at(15, 7, 10, 0).and_utc()
        );
        // Ambiguous hour when clocks go back (2026-10-25 03:00 -> 02:00):
        // the earliest instant is chosen.
        assert_eq!(
            device_time_to_utc(tz, at(25, 10, 2, 30)),
            at(25, 10, 0, 30).and_utc()
        );
        // Nonexistent hour when clocks go forward (2026-03-29 02:00 -> 03:00).
        assert_eq!(
            device_time_to_utc(tz, at(29, 3, 2, 30)),
            at(29, 3, 1, 30).and_utc()
        );
    }
}
