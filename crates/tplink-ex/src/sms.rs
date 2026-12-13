//! SMS operations (`DEV2_LTE_SMS_*`).

use std::time::Duration;

use chrono::{DateTime, NaiveDateTime};
use serde_json::{Map, Value};
use tracing::{debug, warn};

use crate::act::{Act, as_list, int_attr, str_attr};
use crate::client::{Client, Session, run_session};
use crate::error::{Error, ErrorKind, Result};

/// Messages per inbox page (fixed by the firmware).
pub const INBOX_PAGE_SIZE: u32 = 8;
/// Upper bound on pages read, against a bogus `totalNumber`.
const MAX_PAGES: u32 = 64;

const SEND_OID: &str = "DEV2_LTE_SMS_SENDNEWMSG";
pub(crate) const NET_STATUS_OID: &str = "DEV2_LTE_NET_STATUS";
pub(crate) const LTE_STACK: &str = "1,0,0,0,0,0";

/// Where a box entry lives: the page to select, then the object stack.
///
/// Only valid until the box changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryLocation {
    pub page: u32,
    pub stack: String,
}

/// A received message.
#[derive(Clone, PartialEq, Eq)]
pub struct InboxEntry {
    /// Device-side index (reused after deletion).
    pub index: u32,
    pub from: String,
    pub content: String,
    /// `receivedTime` as sent by the device.
    pub received_time: String,
    /// `receivedTime` parsed as device-local time, when recognized.
    pub received_at: Option<NaiveDateTime>,
    pub unread: bool,
    pub location: EntryLocation,
}

impl InboxEntry {
    /// Whether `other` is the same message at the same index: same sender,
    /// text and raw reception time. The location is not compared.
    pub fn same_entry(&self, other: &InboxEntry) -> bool {
        self.index == other.index
            && self.from == other.from
            && self.content == other.content
            && self.received_time == other.received_time
    }
}

/// Entry of a paged message box (`DEV2_LTE_SMS_*MSGBOX`).
///
/// A box lists its entries newest first, [`INBOX_PAGE_SIZE`] per page.
/// `so <box>` with `PageNumber` selects a page (0 reloads the box and its
/// `totalNumber`), `gl <entry>` lists the entries of the selected page, each
/// with its own stack, and `do <entry>` on such a stack deletes the entry.
///
/// Only the inbox is implemented. The sent-messages box
/// (`DEV2_LTE_SMS_SENDMSGBOX` / `DEV2_LTE_SMS_SENDMSGENTRY`) is presumably
/// paged the same way, which is not verified on hardware; supporting it
/// would take an entry type implementing this trait with its own fields.
pub(crate) trait BoxEntry: Sized {
    const BOX_OID: &'static str;
    const ENTRY_OID: &'static str;
    /// Attributes requested for each entry (the stack always comes along).
    const FIELDS: &'static [&'static str];

    /// Builds an entry from a listed object, whose index and stack are
    /// already parsed.
    fn from_listing(obj: &Map<String, Value>, index: u32, location: EntryLocation) -> Self;
    fn index(&self) -> u32;
    fn location(&self) -> &EntryLocation;
}

impl BoxEntry for InboxEntry {
    const BOX_OID: &'static str = "DEV2_LTE_SMS_RECVMSGBOX";
    const ENTRY_OID: &'static str = "DEV2_LTE_SMS_RECVMSGENTRY";
    const FIELDS: &'static [&'static str] = &["index", "from", "content", "receivedTime", "unread"];

    fn from_listing(obj: &Map<String, Value>, index: u32, location: EntryLocation) -> Self {
        let received_time = str_attr(obj, "receivedTime").unwrap_or_default().to_owned();
        InboxEntry {
            index,
            from: str_attr(obj, "from").unwrap_or_default().to_owned(),
            content: decode_sms_text(str_attr(obj, "content").unwrap_or_default()),
            received_at: parse_device_time(&received_time),
            received_time,
            unread: str_attr(obj, "unread") == Some("1"),
            location,
        }
    }

    fn index(&self) -> u32 {
        self.index
    }

    fn location(&self) -> &EntryLocation {
        &self.location
    }
}

impl std::fmt::Debug for InboxEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Message bodies (OTP codes...) stay out of debug output.
        f.debug_struct("InboxEntry")
            .field("index", &self.index)
            .field("from", &self.from)
            .field("content_chars", &self.content.chars().count())
            .field("received_time", &self.received_time)
            .field("unread", &self.unread)
            .field("location", &self.location)
            .finish()
    }
}

/// What the device said about a submitted message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendStatus {
    /// The device reported the message as sent.
    Sent,
    /// The device reported a send failure.
    Failed,
    /// The device reported its modem busy: the message was not sent and can
    /// be submitted again later.
    Busy,
    /// The device accepted the message but gave no usable result (no result
    /// attribute, no result attributable to this send within the polling
    /// window, or polling failed).
    Submitted,
}

/// Result of [`Client::send_sms`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReport {
    pub status: SendStatus,
    /// Attribute polled for the result, e.g. `DEV2_LTE_SMS_SENDNEWMSG.sendResult`.
    pub source: Option<&'static str>,
    /// Result value read just before sending.
    pub baseline: Option<String>,
    /// Values read after sending, in order.
    pub observed: Vec<String>,
    /// Failure cause reported by the device, if any.
    pub cause: Option<String>,
}

impl SendReport {
    fn submitted(source: Option<&'static str>, baseline: Option<String>) -> Self {
        Self {
            status: SendStatus::Submitted,
            source,
            baseline,
            observed: Vec::new(),
            cause: None,
        }
    }
}

/// Where the outcome of the last send can be read.
///
/// - `DEV2_LTE_SMS_SENDNEWMSG.sendResult` (EX firmwares, verified on
///   NE200-Outdoor v1): the web UI reads it right after the `so` and polls
///   every 500 ms while it is 3 (sending); 1 = sent, 2 = modem busy,
///   0 = failed.
/// - `DEV2_LTE_NET_STATUS.smsSendResult` (fallback for MR-style firmwares,
///   unverified): 1 = sent, 2 = failed, 3 = sending. The NE200 refuses this
///   attribute (errorcode 9003).
///
/// Both keep the last result at rest and are not reset by a new send, so a
/// value is only trusted once it can be attributed to our send (see
/// `Session::poll_send_result`). The web UI trusts the first value it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultSource {
    SendObject,
    NetStatus,
}

impl ResultSource {
    const ALL: [ResultSource; 2] = [ResultSource::SendObject, ResultSource::NetStatus];

    fn act(self) -> Act {
        match self {
            ResultSource::SendObject => Act::get(SEND_OID, &["sendResult"]),
            ResultSource::NetStatus => {
                Act::get(NET_STATUS_OID, &["smsSendResult", "smsSendCause"]).stack(LTE_STACK)
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            ResultSource::SendObject => "DEV2_LTE_SMS_SENDNEWMSG.sendResult",
            ResultSource::NetStatus => "DEV2_LTE_NET_STATUS.smsSendResult",
        }
    }

    /// Returns `(result, cause)`.
    fn extract(self, data: Option<Value>) -> Option<(String, Option<String>)> {
        let obj = as_list(data).into_iter().next()?;
        let (key, cause_key) = match self {
            ResultSource::SendObject => ("sendResult", "sendCause"),
            ResultSource::NetStatus => ("smsSendResult", "smsSendCause"),
        };
        let value = match obj.get(key)? {
            Value::String(s) if !s.is_empty() => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => return None,
        };
        let cause = str_attr(&obj, cause_key).map(str::to_owned);
        Some((value, cause))
    }
}

/// Per-session memory of the probed result source.
#[derive(Debug, Default)]
pub(crate) enum ResultSourceCache {
    #[default]
    Unknown,
    Unsupported,
    Known(ResultSource),
}

const RESULT_FAILED_EX: &str = "0";
const RESULT_SENT: &str = "1";
/// "Failed" on MR-style `smsSendResult`, "modem busy" on EX `sendResult`.
const RESULT_FAILED_OR_BUSY: &str = "2";
const RESULT_SENDING: &str = "3";

/// Escapes line breaks the way the device web UI does before a send: the
/// firmware expects `\n` as 0x12 and `\r` as 0x11.
fn encode_sms_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' => '\u{12}',
            '\r' => '\u{11}',
            c => c,
        })
        .collect()
}

/// Reverses [`encode_sms_text`] on inbox contents, like the web UI does when
/// displaying them (`doEscapeChar`).
fn decode_sms_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{12}' => '\n',
            '\u{11}' => '\r',
            c => c,
        })
        .collect()
}

impl Session {
    /// Reads the current send result, probing the source on first use.
    ///
    /// Also serves as a session liveness check before a send: only a
    /// session rejection or a transport failure is returned as an error.
    async fn read_send_result(&mut self) -> Result<Option<(ResultSource, String)>> {
        match self.result_source {
            ResultSourceCache::Known(src) => match self.act(&src.act()).await {
                Ok(data) => Ok(src.extract(data).map(|(v, _)| (src, v))),
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotExecuted | ErrorKind::OutcomeUnknown) =>
                {
                    Err(e)
                }
                Err(_) => Ok(None),
            },
            ResultSourceCache::Unsupported => {
                match self
                    .act(&Act::get(NET_STATUS_OID, &["smsUnreadCount"]).stack(LTE_STACK))
                    .await
                {
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::NotExecuted | ErrorKind::OutcomeUnknown
                        ) =>
                    {
                        Err(e)
                    }
                    _ => Ok(None),
                }
            }
            ResultSourceCache::Unknown => {
                for src in ResultSource::ALL {
                    match self.act(&src.act()).await {
                        Ok(data) => {
                            if let Some((v, _)) = src.extract(data) {
                                debug!(source = src.label(), "send result attribute available");
                                self.result_source = ResultSourceCache::Known(src);
                                return Ok(Some((src, v)));
                            }
                            debug!(source = src.label(), "send result attribute absent");
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                ErrorKind::NotExecuted | ErrorKind::OutcomeUnknown
                            ) =>
                        {
                            return Err(e);
                        }
                        Err(e) => {
                            debug!(source = src.label(), error = %e, "send result attribute unsupported");
                        }
                    }
                }
                self.result_source = ResultSourceCache::Unsupported;
                Ok(None)
            }
        }
    }

    async fn submit_sms(&mut self, to: &str, text: &str) -> Result<Option<(ResultSource, String)>> {
        let baseline = self
            .read_send_result()
            .await
            .map_err(|e| e.before_effect("pre-send check failed, message not sent"))?;
        let act = Act::set(SEND_OID)
            .attr("index", "1")
            .attr("to", to)
            .attr("textContent", encode_sms_text(text));
        match self.act(&act).await {
            Ok(_) => Ok(baseline),
            // The device executed something and answered garbage.
            Err(Error::Protocol(m)) => {
                Err(Error::unknown(format!("unparseable reply to send: {m}")))
            }
            Err(e) => Err(e),
        }
    }

    /// Polls the send result after the `so` act.
    ///
    /// The result attribute keeps the last result at rest, so the first reads
    /// may still show the outcome of an earlier send (a busy modem, say),
    /// until the firmware picks up the new message. A value therefore only
    /// counts once the attribute has been seen to leave a settled value (the
    /// pre-send read, then each poll), which only a new send makes it do.
    /// Leaving 3 (sending) proves nothing: an earlier send may be finishing.
    /// Without an attributable result before the deadline, the report says
    /// [`SendStatus::Submitted`], never [`SendStatus::Busy`]: retrying a
    /// message that may have been sent could deliver it twice.
    async fn poll_send_result(
        &mut self,
        baseline: Option<(ResultSource, String)>,
        timeout: Duration,
        interval: Duration,
    ) -> SendReport {
        let source = match self.result_source {
            ResultSourceCache::Known(src) => src,
            _ => return SendReport::submitted(None, None),
        };
        let baseline = baseline.filter(|(s, _)| *s == source).map(|(_, v)| v);
        let mut report = SendReport::submitted(Some(source.label()), baseline.clone());
        if timeout.is_zero() {
            return report;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut previous = baseline;
        let mut attributable = false;
        let mut first = true;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return report;
            }
            // Like the web UI, read the result right away: the device often
            // has it before the reply to the send act.
            if !first {
                tokio::time::sleep(interval.min(deadline - now)).await;
            }
            first = false;
            let (value, cause) = match self.act(&source.act()).await {
                Ok(data) => match source.extract(data) {
                    Some(v) => v,
                    None => return report,
                },
                Err(e) => {
                    debug!(error = %e, "send result polling failed");
                    return report;
                }
            };
            report.observed.push(value.clone());
            if previous
                .as_deref()
                .is_some_and(|p| p != value && p != RESULT_SENDING)
            {
                attributable = true;
            }
            previous = Some(value.clone());
            if !attributable {
                // Possibly the result of an earlier send: keep polling.
                continue;
            }
            let status = match (source, value.as_str()) {
                (_, RESULT_SENT) => SendStatus::Sent,
                (ResultSource::SendObject, RESULT_FAILED_OR_BUSY) => SendStatus::Busy,
                (ResultSource::SendObject, RESULT_FAILED_EX)
                | (ResultSource::NetStatus, RESULT_FAILED_OR_BUSY) => {
                    report.cause = cause.filter(|c| !c.is_empty());
                    SendStatus::Failed
                }
                // Sending, or a value of unknown meaning: keep polling until
                // the deadline.
                _ => continue,
            };
            report.status = status;
            return report;
        }
    }

    /// Reloads a box and returns its size (`totalNumber`).
    ///
    /// The firmware only fills the message box on a page 0 selection, as
    /// the web UI does when opening the inbox: before it, `totalNumber` reads
    /// 0 whatever the number of stored messages.
    async fn box_total<E: BoxEntry>(&mut self) -> Result<u32> {
        self.select_page::<E>(0).await?;
        let data = self.act(&Act::get(E::BOX_OID, &[])).await?;
        let obj = as_list(data).into_iter().next().unwrap_or_default();
        int_attr(&obj, "totalNumber")
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                Error::Protocol(format!("incorrect or missing {} totalNumber", E::BOX_OID))
            })
    }

    /// Selects a page of a box (1-based; 0 reloads the box). The firmware
    /// ignores the attribute unless spelled `PageNumber`, like the web UI.
    async fn select_page<E: BoxEntry>(&mut self, page: u32) -> Result<()> {
        let act = Act::set(E::BOX_OID)
            .attr("PageNumber", page.to_string())
            .replay_safe(true);
        self.act(&act).await.map(|_| ())
    }

    /// Selects a page of a box and lists its entries.
    async fn read_page<E: BoxEntry>(&mut self, page: u32) -> Result<Vec<E>> {
        self.select_page::<E>(page).await?;
        let data = self.act(&Act::get_list(E::ENTRY_OID, E::FIELDS)).await?;
        let mut entries = Vec::new();
        for obj in as_list(data) {
            let index = int_attr(&obj, "index").and_then(|i| u32::try_from(i).ok());
            let stack = str_attr(&obj, "stack");
            let (Some(index), Some(stack)) = (index, stack) else {
                warn!(
                    page,
                    oid = E::ENTRY_OID,
                    "entry without index or stack, skipped"
                );
                continue;
            };
            let location = EntryLocation {
                page,
                stack: stack.to_owned(),
            };
            entries.push(E::from_listing(&obj, index, location));
        }
        Ok(entries)
    }

    /// Lists a whole box, page by page.
    async fn list<E: BoxEntry>(&mut self) -> Result<Vec<E>> {
        let total = self.box_total::<E>().await?;
        let pages = total.div_ceil(INBOX_PAGE_SIZE).min(MAX_PAGES);
        // `total` comes from the device, which may report a filler such as
        // 268435455: size the listing by the pages actually read.
        let mut all: Vec<E> = Vec::with_capacity((pages * INBOX_PAGE_SIZE) as usize);
        for page in 1..=pages {
            for entry in self.read_page::<E>(page).await? {
                // Guard against firmwares ignoring the page selection.
                if !all.iter().any(|e| {
                    e.index() == entry.index() && e.location().stack == entry.location().stack
                }) {
                    all.push(entry);
                }
            }
        }
        if total > 0 && all.is_empty() {
            return Err(Error::Protocol(format!(
                "nonempty {} returned no readable entries",
                E::BOX_OID
            )));
        }
        if all.len() != total as usize {
            debug!(
                oid = E::BOX_OID,
                total,
                read = all.len(),
                "box size differs from totalNumber"
            );
        }
        Ok(all)
    }

    async fn mark_read(&mut self, location: &EntryLocation) -> Result<()> {
        self.select_page::<InboxEntry>(location.page).await?;
        let act = Act::set(InboxEntry::ENTRY_OID)
            .stack(location.stack.as_str())
            .attr("unread", "0")
            .replay_safe(true);
        self.act(&act).await.map(|_| ())
    }

    /// Reloads the box, reads `page`, and deletes the first entry `matches`
    /// accepts, if any.
    async fn delete_on_page<E: BoxEntry>(
        &mut self,
        page: u32,
        matches: &impl Fn(&E) -> bool,
    ) -> Result<Option<E>> {
        const NOT_CONFIRMED: &str = "cannot confirm the entry to delete, nothing deleted";
        // The page view may be a snapshot of the box taken at its last
        // reload: without a fresh one, an SMS arrived since then could sit
        // at the stack of the confirmed entry.
        self.select_page::<E>(0)
            .await
            .map_err(|e| e.before_effect(NOT_CONFIRMED))?;
        // A stack can change when selecting the page again. Use the stack
        // reported by this read, with no page selection in between.
        let entries = self
            .read_page::<E>(page)
            .await
            .map_err(|e| e.before_effect(NOT_CONFIRMED))?;
        let Some(entry) = entries.into_iter().find(|e| matches(e)) else {
            return Ok(None);
        };
        self.delete_selected::<E>(&entry.location().stack).await?;
        Ok(Some(entry))
    }

    async fn delete_at<E: BoxEntry>(&mut self, location: &EntryLocation) -> Result<()> {
        self.select_page::<E>(location.page)
            .await
            .map_err(|e| e.before_effect("cannot select the page, nothing deleted"))?;
        self.delete_selected::<E>(&location.stack).await
    }

    async fn delete_selected<E: BoxEntry>(&mut self, stack: &str) -> Result<()> {
        let act = Act::new(crate::Operation::Do, E::ENTRY_OID).stack(stack);
        self.act(&act).await.map(|_| ())
    }
}

impl Client {
    /// Sends an SMS.
    ///
    /// Sequence: a read of the send-result attribute (which also proves the
    /// session is alive, so that an expired session is detected and renewed
    /// *before* the message is submitted), the `so DEV2_LTE_SMS_SENDNEWMSG`
    /// act, then best-effort polling of the result for
    /// [`ClientConfig::send_result_timeout`](crate::ClientConfig).
    ///
    /// The submission is re-sent only when the device rejected the session
    /// before executing it. Once submitted, polling problems never turn into
    /// errors: the report says [`SendStatus::Submitted`]. So does a result
    /// that cannot be told apart from the one left by an earlier send (the
    /// device keeps the last result until it picks up the new message).
    ///
    /// Line breaks are escaped like the web UI does (`\n` as 0x12, `\r` as
    /// 0x11). The text length is not checked: the NE200 web UI allows up to
    /// 765 GSM-7 septets or 335 UCS-2 characters (5 concatenated parts).
    pub async fn send_sms(&mut self, to: &str, text: &str) -> Result<SendReport> {
        let to = to.trim();
        if to.is_empty() || to.contains(['\r', '\n']) {
            return Err(Error::InvalidInput("invalid recipient number".into()));
        }
        if text.is_empty() {
            return Err(Error::InvalidInput("empty message".into()));
        }
        let baseline = run_session!(self, s => s.submit_sms(to, text).await)?;
        debug!(to = %mask_number(to), "SMS accepted by the device");
        let timeout = self.config().send_result_timeout;
        let interval = self
            .config()
            .send_result_interval
            .max(Duration::from_millis(100));
        let Some(session) = self.session.as_mut() else {
            return Ok(SendReport::submitted(None, None));
        };
        let report = session.poll_send_result(baseline, timeout, interval).await;
        debug!(status = ?report.status, observed = ?report.observed, "send result");
        Ok(report)
    }

    /// Number of messages in the inbox (`totalNumber`), after reloading the
    /// box (a page 0 selection).
    pub async fn inbox_total(&mut self) -> Result<u32> {
        run_session!(self, s => s.box_total::<InboxEntry>().await)
    }

    /// Reads the whole inbox, page by page.
    pub async fn inbox(&mut self) -> Result<Vec<InboxEntry>> {
        run_session!(self, s => s.list::<InboxEntry>().await)
    }

    /// Marks an entry as read.
    pub async fn mark_read(&mut self, location: &EntryLocation) -> Result<()> {
        run_session!(self, s => s.mark_read(location).await)
    }

    /// Deletes the entry at `location`, as is. Prefer
    /// [`Client::delete_sms_on_page`] when the location may be stale.
    pub async fn delete_sms(&mut self, location: &EntryLocation) -> Result<()> {
        run_session!(self, s => s.delete_at::<InboxEntry>(location).await)
    }

    /// Deletes an inbox entry after confirming it, in four requests:
    /// reloads the box (a page 0 selection), selects `page`, lists it, and
    /// deletes the first entry that `matches` accepts, with the stack
    /// reported by that listing. Returns the deleted entry, or `None` when no
    /// entry of the page matches (gone, or moved to another page): nothing
    /// was deleted then.
    ///
    /// Confirmation and deletion are separate requests, so an inbox change
    /// between them can still make the deletion hit another entry.
    ///
    /// Entries are listed newest first, and a deletion moves the entries
    /// listed after it one place toward the first page. To delete several
    /// entries of one listing without listing the inbox again, delete them
    /// from the last one backwards: each deletion then leaves the remaining
    /// ones on their page. A message arriving in the meantime moves every
    /// entry one place toward the last page, so the last entry of a page can
    /// be missed (`None`).
    ///
    /// If the session is rejected before the delete executes, the whole
    /// sequence runs again after re-login.
    pub async fn delete_sms_on_page(
        &mut self,
        page: u32,
        matches: impl Fn(&InboxEntry) -> bool,
    ) -> Result<Option<InboxEntry>> {
        run_session!(self, s => s.delete_on_page(page, &matches).await)
    }
}

/// Parses the device time format (`2024-11-15 22:23:59`, device-local time),
/// tolerating the other ISO 8601 shapes Python's `fromisoformat` accepts.
pub fn parse_device_time(s: &str) -> Option<NaiveDateTime> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    const NAIVE: [&str; 6] = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
    ];
    if let Some(t) = NAIVE
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
    {
        return Some(t);
    }
    // With an explicit offset: keep the wall-clock time.
    [
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%dT%H:%M:%S%#z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
    ]
    .iter()
    .find_map(|f| DateTime::parse_from_str(s, f).ok())
    .map(|t| t.naive_local())
}

/// Keeps the last digits of a number for logs.
pub(crate) fn mask_number(n: &str) -> String {
    let chars: Vec<char> = n.chars().collect();
    let keep = chars.len().min(3);
    let mut out = "*".repeat(chars.len() - keep);
    out.extend(&chars[chars.len() - keep..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_times_parse() {
        let expected = chrono::NaiveDate::from_ymd_opt(2024, 11, 15)
            .unwrap()
            .and_hms_opt(22, 23, 59)
            .unwrap();
        for s in [
            "2024-11-15 22:23:59",
            "2024-11-15T22:23:59",
            " 2024-11-15 22:23:59.000 ",
            "2024/11/15 22:23:59",
            "2024-11-15T22:23:59+01:00",
        ] {
            assert_eq!(parse_device_time(s), Some(expected), "{s}");
        }
        assert_eq!(parse_device_time(""), None);
        assert_eq!(parse_device_time("15/11/2024"), None);
    }

    #[test]
    fn send_result_is_read_from_net_status_sample() {
        let data: Value = serde_json::from_str(concat!(
            r#"{"ussdSessionStatus":"0","ussdStatus":"0","smsUnreadCount":"0","smsSendCause":"0","#,
            r#""smsSendResult":"3","rfSwitch":"1","sigLevel":"0","stack":"1,0,0,0,0,0"}"#
        ))
        .unwrap();
        assert_eq!(
            ResultSource::NetStatus.extract(Some(data.clone())),
            Some(("3".to_owned(), Some("0".to_owned())))
        );
        assert_eq!(ResultSource::SendObject.extract(Some(data)), None);
        assert_eq!(ResultSource::NetStatus.extract(None), None);
    }

    #[test]
    fn numbers_are_masked_in_logs() {
        assert_eq!(mask_number("+33612345678"), "*********678");
        assert_eq!(mask_number("12"), "12");
    }
}
