# Configuration

`sms-gateway` reads a TOML file, then applies environment variable
overrides. [`config.example.toml`](../config.example.toml) lists every key
with its default and is a good starting point.

- [Loading](#loading)
- [Environment overrides](#environment-overrides)
- [Sections](#sections): [server](#server), [metrics](#metrics),
  [log](#log), [database](#database), [modem](#modem),
  [modem.tplink](#modemtplink), [outbound](#outbound),
  [inbound](#inbound), [validation](#validation), [webhooks](#webhooks),
  [retention](#retention)
- [Validation rules](#validation-rules)
- [SMS length](#sms-length)

## Loading

| Source | Notes |
|---|---|
| `--config <path>` / `-c <path>` | Explicit file; an error if it does not exist. |
| `SMS_GATEWAY_CONFIG=<path>` | Same, from the environment (single underscore). |
| `./config.toml` | Loaded when present and no path was given. |
| `SMS_GATEWAY__*` variables | Applied on top of the file. |

A file is optional: the whole configuration can come from the environment.
Unknown keys are rejected at start-up, which catches typos. The configuration is
validated before anything starts; see [validation rules](#validation-rules).

Only `database.url` is always required. `[modem]` is required by `serve`,
not by `migrate` or `app`.

## Environment overrides

Every key can be set with a variable named
`SMS_GATEWAY__<SECTION>__<KEY>` (upper case, double underscores between
levels).

```sh
SMS_GATEWAY__DATABASE__URL=postgres://sms:secret@db:5432/sms
SMS_GATEWAY__MODEM__KIND=tplink
SMS_GATEWAY__MODEM__TPLINK__URL=http://192.168.254.1
SMS_GATEWAY__MODEM__TPLINK__PASSWORD=secret
SMS_GATEWAY__MODEM__TPLINK__KEEP_SENT_MESSAGES=true
SMS_GATEWAY__OUTBOUND__MAX_ATTEMPTS=3
SMS_GATEWAY__INBOUND__DELETE_AFTER_INGEST=false
SMS_GATEWAY__VALIDATION__ALLOWED_PREFIXES='["+33", "+32"]'
SMS_GATEWAY__WEBHOOKS__RETRY_SCHEDULE_SECS='[10, 60, 600]'
```

Values are parsed: numbers, `true`/`false` and arrays (`[a, b]`) get their
type. These keys are always read verbatim as strings, so that for example
a numeric password is not turned into a number: `database.url`,
`modem.timezone`, `modem.tplink.url`, `modem.tplink.username`,
`modem.tplink.password`, `inbound.default_app`, `log.filter`,
`validation.default_region`.

Keep secrets (database URL, device password) in the environment or a
secret store rather than in the file.

## Sections

### `[server]`

| Key | Default | Description |
|---|---|---|
| `listen` | `"0.0.0.0:8080"` | Address of the API listener. |
| `request_timeout_secs` | `30` | Maximum processing time of an API request (`408` beyond). |
| `header_timeout_secs` | `30` | Time a client has to send the headers of a request before its connection is closed, also between two requests on a kept-alive connection (see below). |
| `body_limit_bytes` | `65536` | Maximum request body size (`413` beyond). |
| `swagger_ui` | `true` | Serve Swagger UI at `/docs`. `/openapi.json` is always served. |
| `shutdown_timeout_secs` | `30` | Grace period for in-flight work on `SIGTERM` / Ctrl-C. |

The header timeout applies to both listeners (API and metrics), and keeps
clients from holding connections, and file descriptors, without completing
a request: `request_timeout_secs` only starts once the headers are read.
The timer starts whenever the gateway waits for a request: when a
connection opens, and after each response on a kept-alive connection. A
kept-alive connection on which the headers of a new request do not arrive
within `header_timeout_secs` is therefore closed. A reverse proxy that
reuses connections to the gateway should close idle ones sooner (for
example after 20 s with the default of 30 s): otherwise it may send a
request on a connection that the gateway is closing at that moment, and
the request fails (usually with a `502`).

The gateway speaks plain HTTP; put it behind a TLS reverse proxy when the
API crosses an untrusted network.

### `[metrics]`

| Key | Default | Description |
|---|---|---|
| `listen` | unset | Dedicated listener for `/metrics`, without authentication (e.g. `"127.0.0.1:9100"`). When unset, `/metrics` is served on the main listener to admin apps only. |

### `[log]`

| Key | Default | Description |
|---|---|---|
| `format` | `"text"` | `text` or `json` (one JSON object per line, on stderr). |
| `filter` | `"info,sqlx=warn,tower_http=info"` | [`tracing` `EnvFilter`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) directives. `RUST_LOG`, when set, takes precedence. |

SMS texts are not logged and phone numbers are masked, with one exception:
at `trace` level the `tplink_ex` driver logs decrypted device replies,
which contain SMS texts and numbers. Do not enable `tplink_ex=trace` in
production.

### `[database]`

| Key | Default | Description |
|---|---|---|
| `url` | required | PostgreSQL connection URL. Prefer `SMS_GATEWAY__DATABASE__URL`. |
| `max_connections` | `10` | Pool size. |
| `connect_timeout_secs` | `10` | Timeout to acquire a connection. |
| `migrate_on_start` | `true` | Apply pending migrations when `serve` starts. `sms-gateway migrate` does it explicitly. |

### `[modem]`

| Key | Default | Description |
|---|---|---|
| `kind` | required | `tplink` (TP-Link NE200-Outdoor and other EX-family CPEs) or `mock` (in-memory device for development; also enables the [development routes](api.md#development-routes)). |
| `timezone` | `"Europe/Paris"` | IANA time zone of the device clock, used to convert the naive reception time of inbound SMS to UTC. |
| `status_interval_secs` | `60` | Radio status refresh interval (minimum 5). |
| `op_timeout_secs` | `120` | Safety timeout around each device call. A send exceeding it ends in `unknown` and is never re-sent. |

### `[modem.tplink]`

Required when `kind = "tplink"`.

| Key | Default | Description |
|---|---|---|
| `url` | required | Base URL of the device web UI, e.g. `"http://192.168.254.1"`. |
| `username` | `"user"` | Web UI user. EX firmwares, including the NE200, use `user` with a password-only login page; MR-style firmwares use `admin`. |
| `password` | required | Web UI password. Prefer `SMS_GATEWAY__MODEM__TPLINK__PASSWORD`. |
| `variant` | `"auto"` | Session cipher: `auto` (detect at login), `cbc`, `gcm` or `gcm_oaep`. The NE200-Outdoor v1 uses `cbc`; setting it skips detection. |
| `timeout_secs` | `30` | HTTP request timeout (connect timeout: the same, capped at 10 s). |
| `accept_invalid_certs` | `false` | Accept a self-signed certificate when `url` is `https`. |
| `keep_sent_messages` | `false` | Leave the device's "save sent messages" setting as it is. By default the gateway turns it off; see below. |

When its "save sent messages" setting (`saveSentMsg`) is on, the device
keeps a copy of every SMS it sends in its sent box, which nothing empties:
the copies fill the device's message storage over time. The gateway already
stores every sent message in PostgreSQL, so it turns the setting off at the
start of each device session, on its first status read (unread count or
radio status). That costs one extra request per session when the setting is
already off, and turns it off again if someone turned it back on in the web
UI. A device that refuses the change or does not have the setting gets a
single warning in the logs; sending and receiving are not affected. Set
`keep_sent_messages = true`
(`SMS_GATEWAY__MODEM__TPLINK__KEEP_SENT_MESSAGES=true`) to leave the
setting untouched.

Messages already in the sent box are not deleted: delete them once from the
web UI, with the gateway [paused](api.md#pause-and-resume). The setting is
not verified on hardware yet; see
[ne200-protocol.md](ne200-protocol.md#sms-settings).

### `[outbound]`

| Key | Default | Description |
|---|---|---|
| `min_interval_ms` | `3000` | Minimum delay between two send attempts. |
| `max_attempts` | `12` | Attempts for a message failing with a retryable error (nothing reached the device). Other errors are never retried. |
| `retry_base_secs` | `10` | Backoff base: the delay after attempt *n* is `retry_base_secs * 2^(n-1)`... |
| `retry_max_secs` | `120` | ...capped at this value. |
| `sending_stale_secs` | `600` | A message left in `sending` longer than this (gateway crash during a send) is moved to `unknown`. Must exceed `modem.op_timeout_secs`. |
| `idle_poll_ms` | `1000` | Queue polling interval when idle (minimum 100). New messages wake the worker anyway. |
| `daily_quota` | `1000` | Messages one app may have accepted over the last 24 hours; `0` = unlimited. See below. |

With the default retry settings, the delays between the attempts of a
message are 10, 20, 40, 80, then 120 s: its 12 attempts span about 16
minutes, so a device that reboots or updates its firmware for a few
minutes does not make messages fail. While the device is unreachable, the
worker itself also waits up to `retry_max_secs` between two attempts, so
it resumes sending at most 2 minutes after the device is back. Version 0.2
defaulted to 5 attempts and a 600 s cap, which gave up after 150 s; a
configuration that sets these keys keeps its values.

`daily_quota` bounds what a leaked API key can send. `POST /v1/messages`
counts the outbound messages the app created over the last 24 hours (a
sliding window), whatever became of them: failed (including those
cancelled by `app disable`) and `unknown` messages count too. Beyond the quota it answers
[`429 quota_exceeded`](api.md#daily-quota) with a `Retry-After` header. A
replay of an `Idempotency-Key` creates nothing, so it does not count and is
still answered. The quota counts messages, not SMS: a message can take up
to `validation.max_segments` segments, each billed as one SMS, so the
defaults allow up to 5000 billed SMS per app and per day. An app's own
quota, set with `sms-gateway app create` or `app update --daily-quota N`
(`0` = unlimited), replaces this value; `app update --default-daily-quota`
goes back to it.

### `[inbound]`

| Key | Default | Description |
|---|---|---|
| `poll_interval_secs` | `15` | Interval between two unread-count checks. |
| `full_scan_interval_secs` | `600` | Full inbox scan even when the device reports no unread message. |
| `delete_after_ingest` | `true` | Delete messages from the device once stored. The device inbox is small and new SMS are lost when it is full. |
| `reply_window_hours` | `72` | Reply correlation: an inbound SMS matching no keyword goes to the app that last sent to the same number within this window. `0` disables reply correlation. |
| `default_app` | unset | Name of the app receiving inbound SMS that match no keyword nor reply. Unset: such messages are only stored, and admin apps can list them with [`GET /v1/messages/unrouted`](api.md#list-unrouted-messages). They are also only stored while no app has this name or the app is disabled: the gateway then logs a warning at start-up, without refusing to start, and at each scan that stores such a message. |

### `[validation]`

| Key | Default | Description |
|---|---|---|
| `default_region` | `"FR"` | ISO 3166 region used to parse national numbers (recipients and senders without a leading `+`). |
| `max_segments` | `5` | Maximum SMS segments per outbound message (1 to 255). See [SMS length](#sms-length). |
| `allowed_prefixes` | `[]` | Accepted recipients, as E.164 prefixes (e.g. `["+33", "+32"]`). Empty: only the country calling code of `default_region`. `["+"]` accepts every country. |
| `denied_prefixes` | `[]` | Recipients starting with one of these E.164 prefixes are refused, even if also allowed. |
| `allow_premium_rate` | `false` | Accept premium-rate and shared-cost numbers, refused by default even when `allowed_prefixes` matches them. |

Prefixes are compared with the normalized E.164 recipient. A recipient is
refused with `422 destination_not_allowed` when it matches a denied
prefix, when it is not allowed, or when it is a premium-rate or
shared-cost number and `allow_premium_rate` is `false`. `serve` logs the
resulting policy at start-up (`outbound destination policy`).

With `allowed_prefixes = []`, only numbers with the country calling code of
`default_region` are accepted: `+33` for `FR`. Some codes are shared by
several countries (`+1` covers the United States, Canada and most of the
Caribbean), and some territories have their own code: the French overseas
departments use `+262`, `+590`, `+594` and `+596`, which `FR` does not
include. List every code to accept in `allowed_prefixes`; `["+"]` (a bare
`+`, which every number starts with) is the explicit opt-in for every
country.

`allow_premium_rate = false` refuses the numbers that the libphonenumber
metadata (bundled with the `phonenumber` crate, which the gateway uses for
parsing) classifies as premium rate or shared cost, in every country. In
France, that is every `08` number except `0800` to `0809` (free, or charged
as a normal call): shared cost for `0810`, `0811`, `0820`, `0821`, `0825`,
`0826`, `0840`, `0842`, `0844` and `0884`, premium rate for the other
`081`, `082`, `083`, `085`, `086`, `088` and `089` numbers. The rest of
`08` (`0841`, `0843`, `0845` to `0849`, `087` and a few `0836` numbers) is
not valid and refused as such. Short codes (such as the 5-digit French
SMS+ numbers) are not valid E.164 numbers either and are always refused.
Not covered: ranges that the metadata does not classify as premium rate or
shared cost, and services billed through an ordinary mobile or fixed
number; refuse them with `denied_prefixes`.

Version 0.2 accepted every valid number and had no daily quota. To restore
that behaviour:

```toml
[outbound]
daily_quota = 0

[validation]
allowed_prefixes = ["+"]
allow_premium_rate = true
```

### `[webhooks]`

| Key | Default | Description |
|---|---|---|
| `timeout_secs` | `10` | Timeout of a whole webhook request. |
| `connect_timeout_secs` | `5` | Connect timeout. |
| `retry_schedule_secs` | `[10, 60, 600, 3600]` | Delays between attempts; the last one repeats until `max_age_secs`. |
| `max_age_secs` | `86400` | A delivery still failing this long after the event was created is abandoned. |
| `concurrency` | `8` | Deliveries attempted in parallel (1 to 1000). One app gets at most half of them (rounded up), so that a slow receiver does not hold up the other apps. |
| `poll_interval_ms` | `2000` | Interval between two checks for due deliveries when idle (minimum 100). |

### `[retention]`

| Key | Default | Description |
|---|---|---|
| `interval_secs` | `3600` | Retention job period (minimum 60). |
| `message_body_days` | `30` | Erase message texts (and the texts in finished webhook payloads) older than this. `0` keeps them. |
| `message_days` | `365` | Delete messages older than this. `0` keeps them. |
| `webhook_days` | `30` | Delete finished webhook deliveries and their attempt log older than this. `0` keeps them. |

Messages still `queued` or `sending` are never purged. With
`inbound.delete_after_ingest = false`, keep `message_days` longer than
messages stay on the device, or they would be ingested again once their row
is deleted.

## Validation rules

Start-up fails when:

- `modem.kind = "tplink"` has no `[modem.tplink]` section;
- `modem.timezone` is not a known IANA time zone;
- `outbound.sending_stale_secs` is not greater than `modem.op_timeout_secs`;
- `validation.default_region` is not a known region;
- a prefix in `allowed_prefixes` / `denied_prefixes` is not `+` followed by
  digits;
- `webhooks.retry_schedule_secs` is empty;
- a number is outside its range:

| Keys | Accepted values |
|---|---|
| `server.request_timeout_secs`, `server.body_limit_bytes`, `database.max_connections`, `outbound.max_attempts` | 1 or more |
| `outbound.daily_quota` | 0 to 2147483647 |
| `outbound.idle_poll_ms`, `webhooks.poll_interval_ms` | 100 or more |
| `server.header_timeout_secs`, `database.connect_timeout_secs`, `modem.op_timeout_secs`, `webhooks.timeout_secs`, `webhooks.connect_timeout_secs`, each delay of `webhooks.retry_schedule_secs` | 1 to 31536000 (one year) |
| `modem.status_interval_secs`, `outbound.retry_base_secs`, `outbound.retry_max_secs`, `outbound.sending_stale_secs`, `inbound.poll_interval_secs`, `retention.interval_secs` | 0 to 31536000 (one year) |
| `inbound.reply_window_hours` | 0 to 8760 (one year) |
| `validation.max_segments` | 1 to 255 |
| `webhooks.concurrency` | 1 to 1000 |
| `retention.message_body_days`, `retention.message_days`, `retention.webhook_days` | 0 to 36500 (about 100 years) |

A value of 0 where it is refused would make every request or device call
time out or an idle worker poll the database in a loop. The upper limits
keep durations within what timers, dates and database intervals can
represent. Where `0` disables a feature (retention rules, reply
correlation, daily quota), it remains accepted.

## SMS length

The gateway counts SMS segments the way the NE200 web UI does (3GPP TS
23.038 / 23.040) and refuses texts longer than `validation.max_segments`
with `422 validation_failed`.

- A text made only of characters of the GSM-7 default alphabet is sent as
  **GSM-7**. The alphabet covers ASCII letters and digits, common
  punctuation, line breaks, `@£$¥èéùìòÇØøÅåÄÖÑÜäöñüàßÉÆæ`, a few Greek
  capitals, and more. Characters of the extension table, `€ [ ] { } ^ ~ | \`
  and form feed, take two septets each.
- Any other character (`ç`, `ê`, `á`, Cyrillic, CJK, emoji...) switches the
  **whole text** to **UCS-2**, counted in UTF-16 code units: characters
  outside the Basic Multilingual Plane, such as most emoji, count twice.

| Encoding | Single SMS | Per segment of a long SMS | 5 segments (default) |
|---|---|---|---|
| GSM-7 | 160 septets | 153 septets | 765 septets |
| UCS-2 | 70 units | 67 units | 335 units |

A long message is sent by the device as several concatenated segments,
each billed as one SMS by most operators. The NE200 web UI allows at most 5
segments, hence the default; longer texts are untested with this device.
Outbound messages report the computed `encoding` (`gsm7` or `ucs2`) and
`segments`.
