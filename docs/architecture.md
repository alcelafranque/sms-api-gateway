# Architecture

This document describes how `sms-gateway` is built and why. It covers the
components, the life of outbound and inbound messages, the constraints
imposed by the device, and the database schema.

- [Context](#context)
- [Components](#components)
- [Device access](#device-access)
- [Outbound messages](#outbound-messages)
- [Inbound messages](#inbound-messages)
- [Webhooks](#webhooks)
- [Pause](#pause)
- [Retention](#retention)
- [Data model](#data-model)
- [Limitations and possible extensions](#limitations-and-possible-extensions)

## Context

The TP-Link NE200-Outdoor is an outdoor 5G CPE with a SIM slot. It has no
official API, no SSH or telnet access and no AT command port: its only
management interface is the web UI. That UI talks to the device through a
single encrypted endpoint, `/cgi_gdpr`, shared by the TP-Link "EX" and "MR"
firmware families. The gateway speaks that protocol the way the browser
does. [ne200-protocol.md](ne200-protocol.md) documents it.

Four properties of the device shape the whole design:

- **One administrator session at a time.** The gateway must own a single
  session, serialize every call on it, and log in again when it is lost.
  Using the web UI while the gateway runs makes the two fight over the
  session, hence the [pause](#pause).
- **No push for inbound SMS.** The inbox has to be polled.
- **A small inbox.** Once the device inbox is full, new SMS are lost, so
  messages are deleted from the device once they are safely stored.
- **No idempotency on sends.** If a send request times out after it
  reached the device, nobody can tell whether the SMS left. Sending it
  again could deliver it twice, so such a message is never re-sent
  automatically.

## Components

```text
            HTTP + API key                      signed webhooks
  apps ──────────────────────┐            ┌──────────────────────▶ apps
                             ▼            │
 ┌─────────────────────── sms-gateway ────┼─────────────────────────────┐
 │                                        │                             │
 │  axum API ─────────▶ PostgreSQL ◀──── webhook dispatcher             │
 │  (/v1, /healthz,      ▲        ▲                                     │
 │   /metrics, /docs)    │        │                                     │
 │                 outbound    inbound      status      retention       │
 │                  worker     poller      refresher       job          │
 │                       │        │           │                         │
 │                       ▼        ▼           ▼                         │
 │             ModemHandle: one device call at a time, pause,           │
 │                          safety timeout, session health              │
 │                                  │                                   │
 │             SmsModem trait ── TplinkModem (tplink-ex) | mock         │
 └──────────────────────────────────┼───────────────────────────────────┘
                                    │ HTTP, /cgi_gdpr (AES + RSA)
                                    ▼
                       NE200-Outdoor ── SIM ── mobile network
```

The Cargo workspace has three crates:

| Crate | Role |
|---|---|
| [`tplink-ex`](../crates/tplink-ex) | Device driver: session crypto (AES-CBC/GCM, raw/OAEP RSA), login and variant detection, transparent re-login, generic acts, typed SMS and status operations. Errors say whether a request may have been executed. Independent of the gateway. |
| [`modem`](../crates/modem) | The `SmsModem` trait, its error model, the `TplinkModem` backend built on `tplink-ex`, and an in-memory `MockModem`. |
| [`gateway`](../crates/gateway) | The `sms-gateway` binary: configuration, HTTP API, PostgreSQL storage, background workers, webhooks, metrics and the CLI. |

Inside the gateway, `serve` starts these tasks:

| Task | Module | Job |
|---|---|---|
| HTTP API | `api` | Authenticates apps, validates and queues outbound SMS, lists messages, reports and controls the modem. |
| Outbound worker | `workers::outbound` | Claims queued messages one at a time, sends them, records the outcome, queues webhooks. |
| Inbound poller | `workers::inbound` | Polls the device inbox, stores and routes new messages, deletes them from the device. |
| Webhook dispatcher | `webhooks` | Delivers queued events, signs them, retries failures. |
| Status refresher | `workers` | Reads radio status (signal, operator) every `modem.status_interval_secs`. |
| Stats | `workers` | Publishes queue depth gauges every 15 s. |
| Retention job | `workers` | Purges old texts, messages and webhook deliveries. |

None of these tasks is expected to end before shutdown. If one does, by
panicking or returning, `serve` logs it at `error` level with its name,
shuts the others down as on `SIGTERM` (within
`server.shutdown_timeout_secs`), and returns an error: the process exits
with a non-zero status and the container runtime restarts it, instead of
answering `/healthz` while, for instance, no SMS is sent any more. A
requested shutdown (`SIGTERM`, Ctrl-C) exits with status 0.

Every piece of state lives in PostgreSQL, apart from the in-memory session
health and the cached radio status. The gateway can be restarted at any
time; see below for what happens to a send interrupted by a crash.

Run a **single gateway instance** per device. The queue claims use
`FOR UPDATE SKIP LOCKED`, but two instances would each open their own
device session and keep logging each other out.

## Device access

`ModemHandle` (`modem_ctl.rs`) is the only path to the device:

- **Serialization.** A device call requires a `ModemSession`, which holds an
  async mutex for its lifetime; waiting tasks get it in the order they
  asked. The outbound worker holds it for one send, the inbound poller for
  the unread count and the inbox listing, then again for each deletion, the
  status refresher for one status read. A send thus waits for one of these
  at most, never for a whole poll cycle.
- **Pause.** A session cannot be obtained while the modem is paused.
- **Safety timeout.** Every call is wrapped in `modem.op_timeout_secs`. A
  send that exceeds it ends as `unknown`; a read that exceeds it is a plain
  `Unavailable` error.
- **Health.** The result of each call updates the session state reported by
  `GET /v1/modem` and `/readyz` (`idle`, `ok`, `error`, `paused`) and the
  `sms_modem_errors_total` metric.

Below it, `TplinkModem` keeps one `tplink_ex::Client` behind its own mutex.
The client logs in lazily on the first call, detects the cipher variant,
and logs in again once, transparently, when the device rejects the session
*before* executing a request (HTTP 401/403, a redirect, or a reply not
encrypted with the session key). It never re-sends a non-idempotent act (SMS
submission, delete) whose outcome is unknown.

When the device refuses a login (wrong password, or another refusal code),
the client holds back the logins that the next device calls would make:
for 60 s, then twice as long after each consecutive refusal, up to 30
minutes. Meanwhile, these calls fail at once with `Unavailable` (`login
failed: previous login refused, not retrying for N s: ...`) without
contacting the device, so that a wrong password is not tried again at every
poll, which could lock the device account. Each refusal is logged once, as
a warning with the next delay. A successful login ends the delay, and so
does a [pause](#pause): once the cause is fixed on the device (password
changed back, account unlocked), pausing and resuming the modem makes the
gateway log in at once. A restart, needed to change the configured
password, starts without delay. Transport failures (device unreachable,
timeouts) do not hold logins back.

The device can keep a copy of every SMS it sends in a sent box that nothing
empties. The gateway stores sent messages itself, so unless
`modem.tplink.keep_sent_messages` is set, the client turns that setting
(`saveSentMsg`) off once per session: after the first successful status
read (unread count or radio status), it reads the setting, writes it only
when it is on, and reads it again to confirm. A session where it is already
off costs one extra read, and a setting turned back on through the web UI
is turned off again by the next session. The check is best effort: its
failures are logged (a refusal or a missing setting with a single warning),
never returned, and a transient failure leaves it to the next status read.
Sends never trigger it, so it cannot change a send's outcome.

### Error model

`SmsModem` methods return a `ModemError` with four kinds. The kind, not
the message, drives every retry decision:

| Kind | Meaning | Examples with the TP-Link backend |
|---|---|---|
| `Unavailable` | Nothing was executed; retrying is safe. | Device unreachable, login failed (including a wrong password) or held back after a refused one, session rejected twice, pre-send session check failed, device modem busy (`sendResult` 2 for this send). |
| `Unknown` | The request may have been executed. | Transport error or timeout after the send request left, HTTP 5xx or an unreadable reply to the send act, gateway safety timeout during a send. |
| `Rejected` | The device refused the request; retrying will not help. | `errorcode` on the send act, `sendResult` 0 (failed). |
| `Protocol` | The device answered something the driver does not understand. | Unexpected HTTP status, malformed JSON. |

Read-only operations (unread count, inbox listing, status) map an unknown
outcome to `Unavailable`: repeating a read is always safe.

Error messages reach apps, through the `last_error` of messages, webhook
payloads and `GET /v1/modem`, so the driver keeps the device URL and
address out of them, causes included (for instance a TLS certificate not
valid for the device's host name). The URL is logged once at startup.

## Outbound messages

`POST /v1/messages` validates the request (E.164 normalization,
destination policy, text length in SMS segments, idempotency key), checks
the app's daily quota, stores the message as `queued` and wakes the
outbound worker. It returns `202 Accepted`
immediately; the send itself is asynchronous.

### Daily quota

The quota (`outbound.daily_quota`, or `apps.daily_quota`) is checked when a
message is stored, in one transaction:

1. Lock the app row with `SELECT ... FOR NO KEY UPDATE` and check that the
   app is still enabled. The stores of one app thus run one after the
   other, and wait for `app disable`, which takes the same lock: a request
   authenticated just before the disable gets the same `403` as the
   authentication. `FOR UPDATE` would also block the foreign key checks of
   the other rows referencing the app (inbound messages, webhook
   deliveries).
2. Insert the message, `ON CONFLICT DO NOTHING` on the idempotency key. A
   replay creates no row: the existing message is returned without
   counting.
3. If a row was created, count the app's outbound messages created over
   the last 24 hours, this one included, newest first through the
   `(app_id, created_at, id)` index, stopping at quota + 1. Over the
   quota, roll back, which also frees the idempotency key, and answer
   `429` with the time until the message whose departure makes room
   leaves the window.

Concurrent requests of one app cannot exceed the quota, since each one
counts after the previous one committed. Every outbound message counts,
whatever its status, so that failing sends cannot be used to get around
the quota.

### State machine

```mermaid
stateDiagram-v2
    [*] --> queued: POST /v1/messages
    queued --> sending: claimed (attempts + 1)
    sending --> sent: device confirmed the send
    sending --> submitted: device accepted, no confirmation
    sending --> queued: Unavailable and attempts < max_attempts
    sending --> failed: Rejected / Protocol, or Unavailable on the last attempt
    queued --> failed: app disabled
    sending --> unknown: Unknown, or stuck in sending (gateway crash)
    sent --> [*]
    submitted --> [*]
    failed --> [*]
    unknown --> [*]
```

| Status | Meaning | Webhook |
|---|---|---|
| `queued` | Waiting for its first attempt or for a scheduled retry (`next_attempt_at`). | none |
| `sending` | Claimed by the worker; the device call is in progress. | none |
| `sent` | The device reported the message as sent (`sendResult` 1). | `message.sent` |
| `submitted` | The device accepted the message but gave no usable result within the polling window (about 20 s): none at all, or only one that cannot be told apart from the result of a previous send. | `message.sent` |
| `failed` | The device refused it, every attempt found the device unavailable, or its app was disabled before the send. | `message.failed`, none when the app was disabled |
| `unknown` | The outcome cannot be known. Never re-sent automatically. | `message.unknown` |

Neither `sent` nor `submitted` is a delivery report: they only describe what
the device said about the message leaving it. Delivery reports are not
implemented.

### Claiming and pacing

The worker claims the oldest due message (`status = 'queued' AND
next_attempt_at <= now()`, ordered by `next_attempt_at, created_at`) whose
app is not disabled, and moves it to `sending` with `attempts + 1` in a
single statement. It waits at
least `outbound.min_interval_ms` between two attempts, because operators
dislike bursts. When idle it sleeps until woken by a new message or for
`outbound.idle_poll_ms`. While the modem is paused it claims nothing.

### Retries

Retries happen in exactly one case: the send failed with `Unavailable`
(nothing reached the device) and the message has made fewer than
`outbound.max_attempts` attempts. The message goes back to `queued` with
`next_attempt_at = now + min(retry_base_secs * 2^(attempts - 1),
retry_max_secs)`. With the defaults (10 s base, 120 s cap, 12 attempts) the
delays are 10, 20, 40 and 80 s, then 120 s seven times: the twelfth attempt
comes at least 990 s (16.5 minutes) after the first, and its failure ends
in `failed`. A device that reboots or updates its firmware is unreachable
for a few minutes, an `Unavailable` error that is always safe to retry:
the messages are sent once it is back instead of failing.

On top of the per-message backoff, consecutive `Unavailable` errors slow
the worker itself down with the same formula, so that a device outage does
not burn the attempts of every queued message in a few seconds. With the
120 s cap, the worker resumes sending at most 2 minutes after the device is
back.

`Rejected` and `Protocol` end in `failed` at once. `Unknown` ends in
`unknown` at once.

### Disabled apps

Disabling an app (`sms-gateway app disable`) stops its messages, not only
its API key: in the same transaction, its `queued` messages move to
`failed` with the error `app disabled before the send`, and the worker
never claims a message of a disabled app. A message already in `sending`
is not interrupted. If that attempt ends in a retry, the message is back in
`queued`; the worker cancels such messages every minute, together with the
check for stale sends. Enabling the app again first cancels whatever is
still queued, so nothing queued while the app was disabled is sent
afterwards; cancelled messages are not restored. These messages get no
webhook, since a disabled app receives none.

### Why `unknown` is never re-sent

An `Unknown` error means the send request may have been executed: for
example the HTTP request reached the device, then the connection broke or
timed out before the answer. The device offers no way to ask "did message X
leave?" (the outbox has no correlation id), and SMS has no idempotency key.
Re-sending could deliver the SMS twice, which for a one-time code, an alert
or a payment notification is worse than not sending it. The gateway records
the message as `unknown`, fires `message.unknown`, and leaves the decision
to the application, which can send a new message (with a new
`Idempotency-Key`) if a duplicate is acceptable.

The same reasoning applies to a crash. A message found in `sending` for
longer than `outbound.sending_stale_secs` (checked every minute) belongs to
a gateway that died during the device call. It is moved to `unknown` with
the error `gateway interrupted during the send`. The configuration requires
`sending_stale_secs` to exceed `modem.op_timeout_secs`, so a send still in
progress is never reaped.

### Send confirmation

After the `so DEV2_LTE_SMS_SENDNEWMSG` act, the driver polls
`DEV2_LTE_SMS_SENDNEWMSG.sendResult` every 500 ms for up to 20 s, as the web
UI does: `3` means sending, `1` sent, `2` modem busy (the message was not
sent, which maps to `Unavailable` and is retried), `0` failed.

The attribute keeps the last result until the firmware picks up the new
message, so the first reads may show the result of the previous send. A
value only counts once it can be attributed to this send: `sendResult` was
seen to change from a settled value (the pre-send read, or an earlier poll).
Otherwise a `2` left by a previous busy attempt would requeue a message that
is being sent, and the retry would deliver it twice. If the attribute is
missing, no attributable value shows up in time, or polling fails, the
message is `submitted`, which is never retried. See
[ne200-protocol.md](ne200-protocol.md#sending-an-sms).

## Inbound messages

The inbound poller runs every `inbound.poll_interval_secs`:

1. **Check.** Read `smsUnreadCount`, the cheapest call. Scan the inbox if
   there are unread messages, or if `inbound.full_scan_interval_secs` has
   elapsed since the last scan (a safety net for messages already marked as
   read on the device, for instance through the web UI). The first poll
   after start-up, after a [pause](#pause), after a deletion the device
   did not confirm, or after a message that could not be stored always
   scans. With `delete_after_ingest = false`, an unchanged unread count
   does not trigger a new scan.
2. **List.** Read every inbox page. The NE200 reassembles long
   (concatenated) SMS itself, so each entry is a whole message. The poller
   then releases the device: storing needs none.
3. **Dedup and store.** In one transaction, insert each message with
   `ON CONFLICT DO NOTHING` on the dedup key: the sender as normalized by
   the gateway, the reception time reported by the device, the SHA-256 of
   the text, and an occurrence number. Identical entries of one scan are
   numbered 1, 2, … so that each of them is stored. Device inbox indexes
   are reused after deletion, so they cannot serve as a key. The
   `message.received` webhook deliveries are inserted in the same
   transaction, which also releases the keys of
   [undated messages](#messages-without-a-readable-time) no longer listed.
   Each message is inserted in its own savepoint: one that cannot be
   stored is logged (`cannot store inbound message`) and left on the
   device, together with the entries identical to it, while the others
   proceed; the next poll scans the inbox again to retry it.
4. **Wake** the webhook dispatcher after the transaction commits.
5. **Delete from the device** (when `inbound.delete_after_ingest` is true,
   the default), from the last listed message backwards, taking the device
   again for each one: sends, a pause or a status read waiting for the
   device run between two deletions, and a pause stops them. The TP-Link
   driver reloads the box, selects the page where the listing saw the
   message and rereads it to confirm the message's index, sender, text and
   raw reception time, then deletes it with the stack from that read. On this device a
   deletion only moves the entries listed after it, so going backwards
   keeps every remaining message on its page; a message no longer found
   there (already gone, or moved by a newly arrived SMS) is left for the
   next scan. Confirmation and deletion are separate device requests, so
   an inbox change in between can still make the deletion hit another
   entry. A deletion is confirmed when the backend reports that it removed
   the message; any other outcome (message not found, error, timeout,
   even one reported as unavailable, or a pause) makes the next poll scan
   the inbox. A device connection failure stops the loop until the next
   scan.

A message left on the device after a crash is matched by its dedup key
when the next scan reads it again.

With the TP-Link backend, a poll costs these device requests, for `n`
messages in the inbox (see [ne200-protocol.md](ne200-protocol.md#reading-the-inbox)):

| Step | Requests |
|---|---|
| Check | 1 |
| List | 2 + 2 × ⌈n / 8⌉: reload the box and read its size, then select and read each page of 8 |
| Delete | 4 per stored message: reload the box, select its page, read it, delete |

A scan that stores and deletes 50 messages thus takes 3 + 14 + 200 = 217
requests, plus 3 for a login when the session has to be renewed. Only the
check and the listing (17 requests here) are made in one go.

The device reports a naive local time (`YYYY-MM-DD HH:MM:SS`). The gateway
keeps it as `device_received_at` (part of the dedup key) and converts it to
UTC with `modem.timezone` for `received_at`. During the autumn DST overlap
the earliest instant is chosen; a time inside the spring gap is shifted by
one hour.

### Messages without a readable time

When the reception time cannot be parsed, `device_received_at` is `NULL`,
`received_at` is the UTC ingestion time, and the dedup key uses the raw
value the device reported (`unparsed_device_time`) instead: sender, raw
value and text hash form the fingerprint of the message. The raw value
does not tell a later identical SMS from a stored one (it may well be
empty for every message), so such a key is only held while its message is
in the device inbox. It is released (`inbox_removed_at`):

- at once when the device confirms a deletion: the highest occurrence of
  the fingerprint;
- by every scan: per fingerprint, the occurrences numbered above the count
  the scan lists, which is all of them for a fingerprint it no longer
  lists. This covers deletions whose outcome was not confirmed (timeout,
  lost reply, crash or database error right after the deletion), messages
  deleted through the web UI, and `delete_after_ingest = false`.

This relies on the inbox listing being complete. The TP-Link driver fails
a listing when the device reports no inbox size, or no readable entry for
a non-empty inbox; it only logs a listing whose length differs from the
reported size. The limits:

- If such a message leaves the inbox and an identical one arrives before
  a scan has seen the inbox without it, the new message is taken for the
  stored one: it is not stored, no webhook is sent, and it is deleted
  from the device like the others.
  After an unconfirmed deletion, the window is one poll interval; after a
  deletion in the web UI, it lasts until the end of the pause (or the next
  scan, without a pause).
- If the device deleted another entry than the one it confirmed (see step
  5), or if a scan missed an entry, that message is stored again at the
  next scan.

Messages with a readable time keep their dedup key for as long as the row
exists.

Senders are normalized to E.164 when they parse as phone numbers
(national numbers use `validation.default_region`). Alphanumeric senders and
short codes are kept as reported. PostgreSQL refuses the NUL character
(U+0000) in text, which binary or padded UCS-2 content can decode to: it is
replaced with U+FFFD in the sender, the text and the raw device time before
they are stored or hashed.

### Routing

One SIM serves several applications. Each inbound message is routed to at
most one app, by the first rule that matches:

1. **Keyword.** The first word of the text, upper-cased, equals one of an
   enabled app's keywords (`RDV tomorrow 10am` goes to the app owning
   `RDV`). Keywords are exact words, not prefixes, and are stored
   upper-case. The CLI refuses a keyword containing whitespace or used by
   another app, enabled or not; it locks the `apps` table against
   concurrent writes while it checks, so that two commands cannot give
   the same keyword to two apps. Earlier versions accepted both: when
   several apps own a keyword, the oldest enabled one (by creation time,
   then id) gets the messages, and `serve` logs a warning at start-up
   naming the keywords owned by several apps or impossible to match,
   with their apps.
2. **Reply correlation.** Find the most recent attempt to send to this
   number from an enabled app, within `inbound.reply_window_hours` before
   the inbound SMS arrived (outbound status `sending`, `sent`,
   `submitted` or `unknown`). Historical rows without an attempt time
   use `sent_at` if available. A current attempt begins when the worker
   claims it, before the modem call. This is a timing heuristic for
   routing. An attempt later than the device timestamp
   is ineligible, including one in the same second when the device reports
   whole seconds. A device timestamp later than the scan that lists the
   message means that the device clock runs ahead of the gateway's: the
   scan time is used instead, since the message was received before it.
   An attempt made between the real reception and the scan can then be
   taken for the one the message answers. A device clock running behind
   the gateway's is not compensated: the attempts made within that lag
   before the reception look later than the message and are ineligible.
   A missing or ambiguous reception time skips this rule. The stored
   `received_at` is not clamped: it is the device time, as reported.
3. **Default.** `inbound.default_app`, if set and enabled. A name that
   matches no app, or a disabled app, is reported by a warning at
   start-up (the gateway still starts: the app may be created later)
   and by a warning at each scan that stores a message without an app
   because of it.

The rule that matched is stored in `routed_by` (`keyword`, `reply`,
`default`, or `none`). A message routed to no app is only stored: no
webhook is sent for it, and only admin apps can read it, texts included,
through `GET /v1/messages/unrouted` (see
[api.md](api.md#list-unrouted-messages)).

## Webhooks

Events are rows of `webhook_deliveries`. They are created in the same
transaction as the state change they describe, so an event is never lost
and never sent for a change that was rolled back. The row id is the event
id that receivers use for deduplication. An event is only created when the
app is enabled and has a webhook URL at that moment; its payload is a
snapshot of the message at that time.

The dispatcher keeps up to `webhooks.concurrency` deliveries in flight and
claims a new one as soon as a slot frees up, so a slow request only holds
its own slot. It claims no more deliveries than it has free slots, and
leases them by pushing `next_attempt_at` forward (HTTP timeouts plus 30 s),
so a delivery claimed by a process that dies becomes due again. Claims are
fair across apps: an app never has more than half of the slots (rounded up)
in flight, and the oldest due delivery of each app goes before the second
one of any app. A receiver that hangs or times out therefore slows down its
own app's events, not those of the other apps. On shutdown, the dispatcher
stops claiming and waits for the requests in flight, within
`server.shutdown_timeout_secs`. Each HTTP attempt is logged in
`webhook_attempts`. A failed attempt
schedules the next one following `webhooks.retry_schedule_secs` (the last
delay repeats); a delivery that would be retried after
`created_at + webhooks.max_age_secs` is abandoned as `failed`. Deliveries
whose app was disabled or whose webhook was removed in the meantime are
dropped (marked `failed` without an HTTP call).

The wire format and signature are described in [api.md](api.md#webhooks).

## Pause

`POST /v1/modem/pause` (admin apps) lets a human use the device web UI
without fighting the gateway over the single session:

1. It waits for the in-flight device call, if any, to finish.
2. It marks the modem paused, so no new device call starts.
3. It logs out from the device, freeing the session.

While paused, the outbound worker claims nothing (queued messages wait), the
inbound poller and the status refresher skip their cycles, and `/readyz`
still reports ready. Inbound SMS accumulate in the device inbox, so keep
pauses short. The pause is stored in `gateway_settings` (key
`modem_pause`) and survives restarts. `?duration_secs=N` makes it expire on
its own; otherwise `POST /v1/modem/resume` ends it. The next device call
logs in again, at once even after a refused login, and the first inbox poll
scans the whole inbox, since messages may have been deleted through the web
UI.

## Retention

The retention job runs every `retention.interval_secs` (at least 60 s).
Messages in `queued` or `sending` are never touched.

| Setting | Effect |
|---|---|
| `message_body_days` | Sets `body` to `NULL` and records `body_purged_at` (exposed as `text: null` and `text_purged_at`). Also clears `data.text` in the stored payload of finished webhook deliveries. |
| `message_days` | Deletes messages. Their webhook deliveries keep existing with `message_id = NULL`. |
| `webhook_days` | Deletes finished (`delivered` or `failed`) webhook deliveries and their attempt log. |

`0` disables a rule. Each rule works through the old rows in batches of
at most 1000, oldest first, each batch committed on its own: a large purge
(after lowering a setting) does not hold locks for long. With
`inbound.delete_after_ingest = false`, keep
`message_days` longer than messages stay on the device: once a message row
is deleted, its dedup key is gone and the next scan would ingest the
message again.

## Data model

The schema is created by `crates/gateway/migrations/` (applied by
`sms-gateway migrate`, or on start with `database.migrate_on_start`). Ids
are UUIDv7, generated by the gateway.

### `apps`

Client applications.

| Column | Notes |
|---|---|
| `name` | Unique, used by the CLI. |
| `key_prefix` | Public lookup part of the API key (12 hex characters), unique. |
| `key_hash` | SHA-256 of the full API key. The key itself is never stored. |
| `admin` | May list the inbound messages routed to no app, pause/resume the modem, read `/metrics` on the main listener, and use the dev routes. |
| `enabled` | A disabled app's key is refused (`403`), its queued messages are cancelled, and it receives no webhooks or inbound routing. |
| `webhook_url`, `webhook_secret` | Webhook target and HMAC secret (stored in clear: it is needed to sign). |
| `inbound_keywords` | Upper-case keywords for inbound routing, single words. The CLI keeps them unique across apps. |
| `daily_quota` | Messages the app may have accepted over the last 24 hours. `NULL` follows `outbound.daily_quota`, `0` is unlimited. |

### `messages`

Outbound and inbound SMS in one table.

| Column | Notes |
|---|---|
| `app_id` | Sending app (outbound) or routed app (inbound, `NULL` when routed to none). `ON DELETE SET NULL`. |
| `direction` | `outbound` or `inbound`. |
| `status` | Outbound: `queued`, `sending`, `sent`, `submitted`, `failed`, `unknown`. Inbound: always `received`. Enforced by `CHECK` constraints. |
| `peer` | Recipient (outbound) or sender (inbound), E.164 when possible. |
| `body`, `body_sha256` | Text (`NULL` once purged) and its SHA-256 (kept for dedup). |
| `client_ref` | Free-form reference supplied by the app. |
| `idempotency_key`, `request_hash` | Unique per app; the hash of `[to, text, client_ref]` detects a key reused for a different request. |
| `attempts`, `last_error`, `next_attempt_at` | Outbound retry state. |
| `send_attempted_at` | Outbound: when the worker claimed the latest attempt. |
| `device_received_at`, `received_at` | Inbound: naive device time when available, and its UTC conversion or the UTC ingestion time. |
| `unparsed_device_time`, `inbox_occurrence`, `inbox_removed_at` | Inbound deduplication: raw device time when it cannot be parsed (empty otherwise), occurrence number among identical entries of a scan, and when the dedup key of a message without a readable time was released. |
| `routed_by` | Inbound: `keyword`, `reply`, `default` or `none`. |
| `sent_at` | Outbound: when the device sent or accepted the message. |
| `body_purged_at` | Set by the retention job. |

Notable indexes: the idempotency key (unique, per app), the inbound dedup
key (unique, inbound only, excluding released keys), inbound messages
without a readable time whose key is held (partial), the outbound queue
(partial, `queued`), stale sends (partial, `sending`), per-app listing
`(app_id, created_at, id)` (also serving the listing of messages without
an app), reply correlation by peer and attempt time
on outbound rows, and creation time (all rows, and partial on rows whose
text is not purged yet, for the retention job).

### `webhook_deliveries` and `webhook_attempts`

One delivery row per event (`pending`, `delivered`, `failed`) with its JSON
payload, attempt count, next attempt time and last result; one attempt row
per HTTP request with the status code, error and duration. Deleting an app
cascades to its deliveries. Deliveries are indexed by message, so that
deleting a message (which sets their `message_id` to `NULL`) does not scan
the table, and by creation time for the retention job.

### `gateway_settings`

Small key/value store (`jsonb`). Holds the persistent pause state.

## Limitations and possible extensions

- **Delivery reports.** The firmware has an `INCLUDE_SMS_RECEIPT` feature
  flag; reading delivery reports is not implemented, so `sent` stops at the
  device.
- **One device.** The gateway drives a single modem. Several SIMs would need
  one gateway per device, or a multi-device `ModemHandle`.
- **Other hardware.** A USB LTE modem driven by AT commands or ModemManager
  would only need a new `SmsModem` implementation; see
  [CONTRIBUTING.md](../CONTRIBUTING.md#adding-a-modem-backend).
- **Firmware updates.** The protocol is unofficial and may change with a
  firmware update. The driver is isolated behind `SmsModem` and its
  behaviour is covered by tests against an in-process fake device.
