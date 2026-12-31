# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-31

This release limits what a leaked API key can send, keeps messages from
failing during a short device outage, and makes misrouted inbound SMS
visible. Database migration 0005 is applied automatically at startup.

**Breaking:** by default, an app can now send 1000 messages per 24 hours,
only to the country of `validation.default_region`, and not to premium-rate
numbers. Check the configuration before upgrading;
[docs/configuration.md](docs/configuration.md) gives the settings that
restore the behaviour of 0.2. A reverse proxy in front of the gateway also
needs an upstream idle timeout below `server.header_timeout_secs`.

### Added

- `outbound.daily_quota` (default 1000, `0` = unlimited): messages an app
  can have accepted over the last 24 hours, whatever became of them.
  `app create` and `app update` take `--daily-quota N` to override it for
  one app, and `app update --default-daily-quota` removes the override.
  Beyond the quota, `POST /v1/messages` answers `429 quota_exceeded` with a
  `Retry-After` header. Replays of an `Idempotency-Key` do not count.
- `validation.allow_premium_rate` (default `false`).
- `GET /v1/messages/unrouted`, for admin apps: lists the inbound messages
  stored without an app, with the pagination of `GET /v1/messages`. Admin
  keys can thereby read the sender and text of these messages.
- `server.header_timeout_secs` (default 30), see Security.
- Warnings when `inbound.default_app` names no app or a disabled one: at
  startup (the gateway still starts), and at each scan that stores messages
  without an app because of it.
- `serve` logs the outbound destination policy at startup.
- `tplink-ex`: `LoginError::Backoff`, `ClientConfig::login_backoff` and
  `ClientConfig::login_backoff_max`.

### Changed

- **Breaking:** an empty `validation.allowed_prefixes` (the default) only
  accepts the country calling code of `validation.default_region` (`+33` for
  `FR`, which does not include the French overseas departments), instead of
  every country. `["+"]` accepts every country.
- **Breaking:** premium-rate and shared-cost numbers are refused unless
  `validation.allow_premium_rate` is `true`, even when `allowed_prefixes`
  matches them.
- `outbound.max_attempts` defaults to 12 instead of 5, and
  `outbound.retry_max_secs` to 120 instead of 600: retries span about 16
  minutes instead of 150 seconds. Configurations setting these keys keep
  their values.
- `app create` and `app update` refuse a keyword containing whitespace,
  which could never match, and a keyword already used by another app,
  enabled or not. `app update` only checks the keywords the app does not
  have yet.
- When several apps own a keyword, which earlier versions accepted, the
  oldest enabled one gets the messages. `serve` logs a warning at startup
  naming such keywords, and those that cannot match, with their apps.
- `app disable` cancels the queued messages of the app and prints how many.
  They are not restored by `app enable`.
- `tplink-ex`: `Error` variants hold an `HttpError` instead of a
  `reqwest::Error`.

### Fixed

- The queued SMS of a disabled app were still sent. They now end as
  `failed`, with the error `app disabled before the send` and no webhook. A
  request authenticated just before the disable gets `403` instead of
  queuing a message.
- A device unreachable for about 3 minutes, during a reboot for instance,
  made the messages queued at that moment fail.
- With a wrong device password, the gateway logged in about five times a
  minute, indefinitely, which can lock the device account. After a refused
  login, it now waits 60 seconds before the next one, doubled at each
  refusal up to 30 minutes. Pausing then resuming the modem ends the delay.
- When a background task or an HTTP server died, the process kept running
  and answering `/healthz` with `200`. The gateway now logs its name, shuts
  down gracefully and exits with a non-zero status, for the container
  runtime to restart it.
- When the device clock ran ahead of the gateway's by more than the polling
  delay, replies to a recent SMS went to the default app or to no app.

### Security

- Connections that never complete the headers of a request, or stay idle,
  are closed after `server.header_timeout_secs`. They used to stay open
  indefinitely, so any client reaching the port could exhaust the file
  descriptors of the process.
- Device errors no longer contain the device URL. It was visible to every
  app in `GET /v1/modem`, in the `error` of messages and in webhooks.
- Updated serde_json (RUSTSEC-2026-0650) and cookie (GHSA-8wcq-xq25-7fhm).

## [0.2.0] - 2026-12-13

This release fixes several ways the gateway could lose, duplicate or block
SMS, hardens the TP-Link driver and reduces the number of requests the
gateway sends to the device. Database migrations 0002 to 0004 are applied
automatically at startup. Some configuration values that used to be
accepted are now refused at startup; check the configuration against
[docs/configuration.md](docs/configuration.md) before upgrading.

Two changes rely on device behaviour not verified on hardware yet: turning
off the device's copy of sent SMS, and deleting inbox entries without
re-listing the inbox. [docs/ne200-protocol.md](docs/ne200-protocol.md)
lists the `probe` commands to check them.

### Added

- `modem.tplink.keep_sent_messages` (default `false`). The gateway now turns
  off the device's `saveSentMsg` setting at the start of each device
  session, and again if it is switched back on in the web UI, so that
  copies of sent SMS no longer fill the device's SMS storage. Messages
  already in the device's sent box are not deleted: delete them once from
  the web UI, with the gateway paused. If the device refuses the change,
  the gateway logs one warning; sending and receiving are not affected.
- `tplink-ex`: `Client::save_sent_messages`,
  `Client::set_save_sent_messages`, `ClientConfig::save_sent_messages` and
  the `probe save-sent` command.

### Changed

- Deleting a stored SMS from the device takes 4 requests instead of
  re-listing the whole inbox each time: about 217 requests instead of 630
  for 50 messages. The inbound poller holds the device only for the
  listing and for each deletion, so sends, pause requests and status reads
  wait for at most one deletion instead of a whole poll cycle. A deletion
  interrupted by a pause resumes at the next scan.
- The webhook dispatcher refills a slot as soon as a delivery finishes, and
  one app gets at most half of `webhooks.concurrency` (rounded up), so that
  a slow or unreachable receiver no longer delays the events of other apps.
  A receiver now gets at most 4 concurrent requests with the default
  settings, and one app with a backlog drains with half the previous
  parallelism.
- The retention job deletes in batches of 1000 rows, oldest first, and each
  rule runs on its own, so a failing rule no longer prevents the others.
  Migration 0004 adds the indexes it needs; it briefly blocks writes to
  `messages` and `webhook_deliveries` while it runs.
- Numeric settings are range-checked at startup. The following used to be
  accepted and are now refused: zero timeouts, `outbound.idle_poll_ms` or
  `webhooks.poll_interval_ms` below 100, durations above one year,
  retention periods above 36500 days (use `0` to disable a rule),
  `webhooks.concurrency` above 1000, and a `0` entry in
  `webhooks.retry_schedule_secs`.
- An inbound SMS whose device time cannot be read gets the ingestion time as
  `received_at` and is not routed as a reply.
- NUL characters in the sender or text of an inbound SMS are stored as
  U+FFFD.
- The driver refuses device replies larger than 4 MiB.
- `modem`: `SmsModem::delete` returns whether the device confirmed the
  deletion, and `InboundSms::received_at` is optional.
- `tplink-ex`: `Client::delete_sms_resolved` is replaced by
  `Client::delete_sms_on_page` and `InboxEntry::same_entry`.
- Updated serde and pin-project-lite, whose previous releases were yanked.

### Fixed

- Two identical SMS (same sender, text and second) listed in one scan were
  stored once but both deleted from the device, losing one of them.
- An SMS whose device time could not be parsed was stored again, with a new
  webhook, at every scan.
- After a deletion the device did not confirm, or a deletion in the web UI,
  the next identical SMS without a readable device time could be taken for
  the previous one: it was not stored and was deleted. The gateway now
  scans the inbox again after any unconfirmed deletion and after a pause.
- One inbound SMS that could not be stored, for instance because it
  contained a NUL character, blocked all inbound ingestion until the device
  inbox was full. Messages are now stored one by one; a failing message is
  logged and left on the device for the next scan.
- A bogus inbox size reported by the device, such as the firmware's
  268435455 filler, made the gateway abort on every scan.
- The result of a previous send could be attributed to the next message. A
  stale "modem busy" made the gateway retry, and possibly send the message
  twice; a stale failure marked a sent message as `failed`. A result that
  cannot be attributed to the message now ends as `submitted`.
- Inbox entries are confirmed on their page right before deletion, with the
  stack of that read.
- Reply correlation compares the reply's reception time with the start of
  the outbound attempt (migration 0002) instead of the message creation
  time.
- Pause and resume are serialized with device operations. A transition that
  was accepted completes even if the HTTP request ends, and a persisted
  pause stays consistent with the in-memory state.
- The HTTP listeners are bound before the workers start, so a bind failure
  stops the gateway before it claims any SMS.
- Webhook retries past `webhooks.max_age_secs` are abandoned instead of
  sent; the first attempt is always made.
- Deleting old messages scanned the whole `webhook_deliveries` table for
  each row, so a large retention purge could run for hours. A retention
  period of 4294967295 days deleted every finished message.
- A webhook retry delay too large to represent made the delivery task panic.
- A new migration file triggers a rebuild of the gateway, so incremental and
  cached container builds no longer ship a binary without it.

### Security

- The AES key and IV of the device session were mostly derived from the
  clock: 3 random digits in the key and none in the GCM nonce. Someone who
  captured a login on the LAN could recover them by brute force, then
  decrypt the device password and every SMS of the session. They are now
  drawn entirely from a secure random generator.

## [0.1.1] - 2026-11-21

### Fixed

- The TP-Link driver now recovers when another client (for instance the
  device web UI) takes over the single administrator session. The device
  closes the connection without a reply to every request of the replaced
  session; the driver used to keep reusing that dead session, so every poll
  failed until the gateway restarted. Any transport error now drops the
  session, and a read closed without a reply triggers a transparent re-login.
- The OpenAPI document declares the `Order` schema used by the `order`
  query parameter of `GET /v1/messages`; Swagger UI failed to resolve it.

## [0.1.0] - 2026-11-21

Initial release.

### Added

- `sms-gateway` binary with the `serve`, `migrate` and `app` commands
  (create, list, update, enable, disable, rotate-key).
- HTTP API: `POST /v1/messages` with `Idempotency-Key` support,
  `GET /v1/messages/{id}`, `GET /v1/messages` with filters and cursor
  pagination, `GET /v1/modem`, `POST /v1/modem/pause` and
  `POST /v1/modem/resume`, `/healthz`, `/readyz`, `/metrics`, an OpenAPI
  document at `/openapi.json` and Swagger UI at `/docs`.
- Per-app API keys stored as SHA-256 hashes, admin apps.
- PostgreSQL storage with embedded migrations.
- Outbound worker: pacing, retries with exponential backoff only when
  nothing reached the device, `sent` / `submitted` / `failed` / `unknown`
  outcomes, recovery of sends interrupted by a crash as `unknown`.
- Inbound poller: unread-count polling with periodic full scans,
  deduplication, deletion from the device after storage, routing by
  keyword, reply correlation and default app.
- Webhooks `message.received`, `message.sent`, `message.failed` and
  `message.unknown`, signed with HMAC-SHA256, with retries and an attempt
  log.
- Recipient validation: E.164 normalization, allowed and denied prefixes,
  GSM-7 / UCS-2 segment limits.
- Persistent modem pause, optionally timed, releasing the device session.
- Retention job for message texts, messages and webhook deliveries.
- Prometheus metrics, text or JSON logs with masked phone numbers.
- Mock modem with development routes for inbound injection and fault
  injection.
- `tplink-ex` driver for TP-Link EX-family CPEs: AES-128-CBC and
  AES-128-GCM sessions with raw or OAEP RSA signatures and automatic
  variant detection, transparent re-login, SMS sending with send-result
  polling, inbox listing, mark as read, delete, radio status, and the
  `probe` tool. Verified on a TP-Link NE200-Outdoor v1.
- `modem` crate with the `SmsModem` trait, the TP-Link backend and an
  in-memory mock.
- Container image and Compose file.

[Unreleased]: https://github.com/alcelafranque/sms-api-gateway/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/alcelafranque/sms-api-gateway/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/alcelafranque/sms-api-gateway/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/alcelafranque/sms-api-gateway/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/alcelafranque/sms-api-gateway/releases/tag/v0.1.0
