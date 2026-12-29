//! End-to-end tests against an in-process fake device speaking the
//! `/cgi_gdpr` protocol (raw-RSA variants; OAEP is covered by the
//! known-answer tests of the crypto module). The fake models the
//! NE200-Outdoor v1 firmware: send result in
//! `DEV2_LTE_SMS_SENDNEWMSG.sendResult`, `smsSendResult` refused on
//! `DEV2_LTE_NET_STATUS`, and headerless replies to logins sealed with the
//! wrong variant in CBC mode. Its `DEV2_LTE_SMS_CFG.saveSentMsg` setting
//! (root stack, `"0"` / `"1"`) is not verified on hardware yet.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use num_bigint::BigUint;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tplink_ex::crypto::{SessionCipher, SessionMode, credentials_hash};
use tplink_ex::{
    Client, ClientConfig, Error, ErrorKind, InboxEntry, LoginError, SendStatus, Variant,
};

/// Firmware error code for an unknown object or attribute.
const UNSUPPORTED: &str = r#"{"success":false,"errorcode":9003}"#;

/// Test-only 512-bit key pair.
const NN: &str = concat!(
    "808a338df1ae2de086ee020dca55c7134206a0aa1dd261ab28afd8c328ab1e7c",
    "506e32a08c3917f74561265e4075aa4ef72a6b1818e6f08fab97d2400988ae65"
);
const DD: &str = concat!(
    "711bab73fb383f0c750f18e593a7596f3bc963356eda82b13f3345b5ada2ae46",
    "7c6af5c0f00aa0322a4f64efcf772137becc0c9b7716a926718b02699be441c1"
);
const SEQ: u64 = 424_242;
const USER: &str = "user";
const PASSWORD: &str = "secret";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Failure {
    /// Reject the session with HTTP 403, without executing the act.
    Forbidden,
    /// Drop the session and answer bytes nobody can decrypt, without
    /// executing the act.
    Garbage,
    /// Another client logged in just before this act: the session is gone and
    /// the connection is closed without any reply.
    Replaced,
    /// Answer a body larger than any legitimate reply, without executing the
    /// act.
    Oversized,
}

#[derive(Clone)]
struct Sms {
    index: u32,
    from: String,
    /// Raw device content: line breaks are stored as 0x12.
    content: String,
    unread: bool,
}

struct Session {
    cipher: SessionCipher,
    cookie: String,
    token: String,
}

#[derive(Default)]
struct Device {
    mode: Option<SessionMode>,
    session: Option<Session>,
    inbox: Vec<Sms>,
    /// Whether `totalNumber` is filled: only after a `PageNumber=0`
    /// selection, on the current session.
    box_loaded: bool,
    /// `totalNumber` reported instead of the inbox size, once loaded.
    reported_total: Option<u32>,
    /// Inbox as of the last `PageNumber=0` selection.
    loaded_inbox: Vec<Sms>,
    /// Page listings show `loaded_inbox` while entry acts address the
    /// current inbox: the worst case for a stale page view, not observed on
    /// the NE200.
    stale_view: bool,
    page: u32,
    page_read_since_selection: bool,
    deletes_after_page_read: u32,
    /// Current `DEV2_LTE_SMS_SENDNEWMSG.sendResult`: the last result at
    /// rest; after a send, unchanged for `stale_polls` reads, then 3 for
    /// `sending_polls` reads, then `send_outcome`.
    send_result: &'static str,
    /// Final `sendResult` of a send: 1 = sent, 2 = modem busy, 0 = failed.
    send_outcome: &'static str,
    /// Reads after a send still answering the previous result, before the
    /// firmware picks up the new message.
    stale_polls: u32,
    /// Reads answering "3" after a send before `send_outcome` shows up.
    sending_polls: u32,
    /// `sendResult` reads since the last send, until its outcome shows up.
    polls_since_send: Option<u32>,
    /// Firmware without a `sendResult` attribute.
    no_send_result: bool,
    /// Sent messages: recipient and `textContent` as received on the wire.
    sent: Vec<(String, String)>,
    /// `DEV2_LTE_SMS_CFG.saveSentMsg`; `None` on a firmware without it.
    save_sent: Option<String>,
    /// Refuse writes to `DEV2_LTE_SMS_CFG`.
    sms_cfg_read_only: bool,
    /// `/js/tpEncrypt.js`, when served.
    encrypt_js: Option<&'static str>,
    /// Return code of logins with valid credentials, instead of logging in
    /// (e.g. 71234).
    login_refusal: Option<i64>,
    /// Close the connection without a reply to the key exchange, the first
    /// login step.
    key_exchange_closed: bool,
    /// HTTP requests received.
    requests: u32,
    /// Requests to `/cgi_gdpr` carrying a login signature.
    login_requests: u32,
    /// Login replies sent without status line nor headers.
    headerless_replies: u32,
    /// Logins whose credentials were actually checked.
    credential_checks: u32,
    logins_ok: u32,
    /// One-shot failure injected on the first act matching (op, oid).
    fail_on: Option<(&'static str, &'static str, Failure)>,
    /// Every act received on a valid session, as `"<op> <oid>"`, followed
    /// by ` PageNumber=<n>` for a page selection.
    acts: Vec<String>,
}

type Shared = Arc<Mutex<Device>>;

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Response {
    status: u16,
    body: String,
    set_cookie: Option<String>,
    /// Write `body` as is, without status line nor headers.
    bare: bool,
}

impl Response {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            set_cookie: None,
            bare: false,
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            body: format!("<html><title>{status}</title></html>"),
            ..Self::ok("")
        }
    }

    /// What the NE200 does with any request of a session it no longer knows
    /// (replaced by another login): it closes the connection without a reply.
    fn closed() -> Self {
        Self {
            bare: true,
            ..Self::ok("")
        }
    }

    /// What the NE200 sends back to a login it cannot decrypt: a lone
    /// chunked body, then it closes the connection.
    fn headerless() -> Self {
        Self {
            bare: true,
            ..Self::ok(format!("40\r\n{}\r\n0\r\n\r\n", B64.encode([0x5au8; 48])))
        }
    }
}

async fn spawn(device: Device) -> (String, Shared) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let shared: Shared = Arc::new(Mutex::new(device));
    let state = shared.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let state = state.clone();
            tokio::spawn(async move { serve(stream, state).await });
        }
    });
    (url, shared)
}

async fn serve(mut stream: TcpStream, state: Shared) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap().split(' ');
    let (method, path) = (
        first.next().unwrap().to_owned(),
        first.next().unwrap().to_owned(),
    );
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut chunk).await.unwrap();
        body.extend_from_slice(&chunk[..n]);
    }
    let req = Request {
        method,
        path,
        headers,
        body: String::from_utf8(body).unwrap(),
    };
    let resp = handle(&mut state.lock().unwrap(), &req);
    // The client may hang up first, for instance on an oversized reply.
    if resp.bare {
        let _ = stream.write_all(resp.body.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    let mut out = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.body.len()
    );
    if let Some(c) = resp.set_cookie {
        out.push_str(&format!("Set-Cookie: JSESSIONID={c}; Path=/\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&resp.body);
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn handle(dev: &mut Device, req: &Request) -> Response {
    dev.requests += 1;
    let cookie_ok = || {
        let sent = req.header("Cookie").unwrap_or_default();
        dev.session
            .as_ref()
            .is_some_and(|s| sent.contains(&format!("JSESSIONID={}", s.cookie)))
    };
    match (req.method.as_str(), req.path.split('?').next().unwrap()) {
        ("POST", "/cgi/getGDPRParm") if dev.key_exchange_closed => Response::closed(),
        ("POST", "/cgi/getGDPRParm") => Response::ok(format!(
            "var ee=\"010001\";\nvar nn=\"{NN}\";\nvar seq=\"{SEQ}\";\n$.ret=0;\n"
        )),
        ("GET", "/") => {
            let token = if cookie_ok() {
                dev.session.as_ref().unwrap().token.clone()
            } else {
                String::new()
            };
            Response::ok(format!("<script>var token=\"{token}\";</script>"))
        }
        ("GET", "/js/tpEncrypt.js") => match dev.encrypt_js {
            // Like the NE200 httpd.
            Some(_) if req.header("Referer").is_none() => Response::status(406),
            Some(js) => Response::ok(js),
            None => Response::status(404),
        },
        ("POST", "/cgi_gdpr") if req.path.ends_with("?9") => gdpr(dev, req, cookie_ok()),
        _ => Response::status(404),
    }
}

fn fields(body: &str) -> Vec<(&str, &str)> {
    body.split("\r\n")
        .filter_map(|l| l.split_once('='))
        .collect()
}

fn field<'a>(f: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    f.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

/// Raw RSA decryption of the hex `sign` blocks.
fn decrypt_sign(sign: &str) -> Option<String> {
    let n = BigUint::parse_bytes(NN.as_bytes(), 16).unwrap();
    let d = BigUint::parse_bytes(DD.as_bytes(), 16).unwrap();
    let mut out = Vec::new();
    for block in sign.as_bytes().chunks(128) {
        let c = BigUint::parse_bytes(block, 16)?;
        let mut m = c.modpow(&d, &n).to_bytes_be();
        while m.last() == Some(&0) {
            m.pop();
        }
        out.extend(m);
    }
    String::from_utf8(out).ok()
}

fn garbage() -> Response {
    Response::ok(B64.encode([0x5au8; 48]))
}

fn seal(cipher: &SessionCipher, text: &str) -> String {
    let sealed = cipher.seal(text);
    sealed.data + sealed.tag.as_deref().unwrap_or("")
}

/// Reply to a login sealed with another variant.
fn login_mismatch(dev: &mut Device) -> Response {
    match dev.mode.unwrap() {
        SessionMode::Cbc => {
            dev.headerless_replies += 1;
            Response::headerless()
        }
        SessionMode::Gcm => garbage(),
    }
}

fn gdpr(dev: &mut Device, req: &Request, cookie_ok: bool) -> Response {
    let f = fields(&req.body);
    let mode = dev.mode.unwrap();
    let Some(sign) = field(&f, "sign").and_then(decrypt_sign) else {
        // Not understood (e.g. an OAEP signature): treated as a login attempt.
        dev.login_requests += 1;
        return login_mismatch(dev);
    };
    let params: Vec<(&str, &str)> = sign.split('&').filter_map(|p| p.split_once('=')).collect();
    let data = field(&f, "data").unwrap();
    let ciphertext = format!("{data}{}", field(&f, "tag").unwrap_or_default());
    let s: u64 = field(&params, "s").unwrap().parse().unwrap();
    assert_eq!(s, SEQ + data.len() as u64, "signature sequence number");
    let hash_ok = field(&params, "h") == Some(credentials_hash(USER, PASSWORD).as_str());

    if let (Some(key), Some(iv)) = (field(&params, "key"), field(&params, "iv")) {
        dev.login_requests += 1;
        let material = match mode {
            SessionMode::Cbc => Some((key.to_owned(), iv.to_owned())),
            SessionMode::Gcm => B64
                .decode(key)
                .ok()
                .zip(B64.decode(iv).ok())
                .and_then(|(k, i)| String::from_utf8(k).ok().zip(String::from_utf8(i).ok())),
        };
        let Some(cipher) = material.and_then(|(k, i)| SessionCipher::from_parts(mode, &k, &i).ok())
        else {
            return login_mismatch(dev);
        };
        if (mode == SessionMode::Gcm) != field(&f, "tag").is_some() {
            return login_mismatch(dev);
        }
        let Ok(login) = cipher.open(&ciphertext) else {
            return login_mismatch(dev);
        };
        let login: Value = serde_json::from_str(&login).unwrap();
        dev.credential_checks += 1;
        let decode = |k: &str| {
            String::from_utf8(B64.decode(login["data"][k].as_str().unwrap()).unwrap()).unwrap()
        };
        if !hash_ok || decode("UserName") != USER || decode("Passwd") != PASSWORD {
            return Response::ok(seal(&cipher, "$.ret=71233;\n"));
        }
        if let Some(code) = dev.login_refusal {
            return Response::ok(seal(&cipher, &format!("$.ret={code};\n")));
        }
        let n = dev.logins_ok;
        dev.logins_ok += 1;
        let body = seal(&cipher, "$.ret=0;\n");
        dev.box_loaded = false;
        dev.session = Some(Session {
            cipher,
            cookie: format!("cookie{n}"),
            token: format!("token{n}"),
        });
        let mut resp = Response::ok(body);
        resp.set_cookie = Some(format!("cookie{n}"));
        return resp;
    }

    assert!(hash_ok, "act signed with a wrong hash");
    let token_ok = dev.session.as_ref().map(|s| s.token.as_str()) == req.header("TokenID");
    if !cookie_ok || !token_ok {
        return Response::closed();
    }
    let cipher = dev.session.as_ref().unwrap().cipher.clone();
    let act: Value = serde_json::from_str(&cipher.open(&ciphertext).unwrap()).unwrap();
    let (op, oid) = (
        act["operation"].as_str().unwrap(),
        act["oid"].as_str().unwrap(),
    );
    dev.acts.push(match act["data"].get("PageNumber") {
        Some(page) => format!("{op} {oid} PageNumber={}", page.as_str().unwrap()),
        None => format!("{op} {oid}"),
    });
    if let Some((_, _, failure)) = dev
        .fail_on
        .filter(|(fop, foid, _)| *fop == op && *foid == oid)
    {
        dev.fail_on = None;
        if failure != Failure::Oversized {
            dev.session = None;
        }
        return match failure {
            Failure::Forbidden => Response::status(403),
            Failure::Garbage => garbage(),
            Failure::Replaced => Response::closed(),
            Failure::Oversized => Response::ok("A".repeat(5 << 20)),
        };
    }
    let reply = execute(dev, op, oid, &act["data"]);
    Response::ok(if reply.is_empty() {
        reply
    } else {
        seal(&cipher, &reply)
    })
}

fn execute(dev: &mut Device, op: &str, oid: &str, data: &Value) -> String {
    let ok = r#"{"success":true,"errorcode":0}"#.to_owned();
    let wrap =
        |d: Value| json!({"data": d, "operation": op, "oid": oid, "success": true}).to_string();
    match (op, oid) {
        ("cgi", "/cgi/logout") => {
            dev.session = None;
            String::new()
        }
        // The NE200 refuses the whole act when it names the MR-style send
        // result attributes.
        ("go", "DEV2_LTE_NET_STATUS")
            if ["smsSendResult", "smsSendCause"]
                .iter()
                .any(|a| data.get(a).is_some()) =>
        {
            UNSUPPORTED.into()
        }
        ("go", "DEV2_LTE_NET_STATUS") => wrap(json!({
            "smsUnreadCount": dev.inbox.len().to_string(),
            "sigLevel": "3",
            "rfInfoRsrp": "-97",
            "stack": "1,0,0,0,0,0"
        })),
        ("go", "DEV2_LTE_SMS_SENDNEWMSG") => {
            if let Some(n) = dev.polls_since_send {
                if n >= dev.stale_polls + dev.sending_polls {
                    dev.send_result = dev.send_outcome;
                    dev.polls_since_send = None;
                } else {
                    if n >= dev.stale_polls {
                        dev.send_result = "3";
                    }
                    dev.polls_since_send = Some(n + 1);
                }
            }
            let (to, text) = dev.sent.last().cloned().unwrap_or_default();
            let mut obj = json!({
                "index": "1",
                "to": to,
                "textContent": text,
                "sendResult": dev.send_result,
                "sendTime": "2026-11-21 10:00:00",
                "stack": "0,0,0,0,0,0"
            });
            if dev.no_send_result {
                obj.as_object_mut().unwrap().remove("sendResult");
            }
            wrap(obj)
        }
        ("go", "DEV2_LTE_SMS_RECVMSGBOX") => {
            let total = match dev.reported_total {
                _ if !dev.box_loaded => 0,
                Some(total) => total as usize,
                None => dev.inbox.len(),
            };
            wrap(json!({
                "amountPerPage": "0",
                "pageNumber": dev.page.to_string(),
                "stack": "0,0,0,0,0,0",
                "totalNumber": total.to_string(),
                "unreadNumber": dev.inbox.iter().filter(|m| m.unread).count().to_string()
            }))
        }
        ("so", "DEV2_LTE_SMS_RECVMSGBOX") => {
            // Any other spelling (e.g. `pageNumber`) is silently ignored.
            if let Some(page) = data.get("PageNumber") {
                dev.page = page.as_str().unwrap().parse().unwrap();
                if dev.page == 0 {
                    dev.box_loaded = true;
                    dev.loaded_inbox = dev.inbox.clone();
                }
                dev.page_read_since_selection = false;
            }
            ok
        }
        ("gl", "DEV2_LTE_SMS_RECVMSGENTRY") => {
            dev.page_read_since_selection = true;
            let listed = if dev.stale_view {
                &dev.loaded_inbox
            } else {
                &dev.inbox
            };
            let entries: Vec<String> = page_entries(listed, dev.page)
                .into_iter()
                .enumerate()
                .map(|(pos, m)| {
                    // Firmware-style raw control characters inside strings.
                    let content = serde_json::to_string(&m.content)
                        .unwrap()
                        .replace("\\u0012", "\u{12}");
                    format!(
                        r#"{{"index":"{}","from":"{}","content":{content},"receivedTime":"2026-11-0{} 16:04:2{}","unread":"{}","stack":"{},0,0,0,0,0"}}"#,
                        m.index,
                        m.from,
                        m.index % 9 + 1,
                        m.index % 10,
                        u8::from(m.unread),
                        pos + 1
                    )
                })
                .collect();
            format!(
                r#"{{"data":[{}],"operation":"gl","oid":"{oid}","success":true}}"#,
                entries.join(",")
            )
        }
        ("so", "DEV2_LTE_SMS_RECVMSGENTRY") => match entry_at(dev, data) {
            Some(index) => {
                let m = dev.inbox.iter_mut().find(|m| m.index == index).unwrap();
                m.unread = data["unread"].as_str().unwrap() == "1";
                ok
            }
            None => r#"{"success":false,"errorcode":9203}"#.into(),
        },
        ("do", "DEV2_LTE_SMS_RECVMSGENTRY") => match entry_at(dev, data) {
            Some(index) => {
                if dev.page_read_since_selection {
                    dev.deletes_after_page_read += 1;
                }
                dev.inbox.retain(|m| m.index != index);
                ok
            }
            None => r#"{"success":false,"errorcode":9203}"#.into(),
        },
        ("go", "DEV2_LTE_SMS_CFG") => match &dev.save_sent {
            Some(save) => wrap(json!({"saveSentMsg": save, "stack": "0,0,0,0,0,0"})),
            None => UNSUPPORTED.into(),
        },
        ("so", "DEV2_LTE_SMS_CFG") => match data["saveSentMsg"].as_str() {
            Some(save @ ("0" | "1")) if dev.save_sent.is_some() && !dev.sms_cfg_read_only => {
                dev.save_sent = Some(save.to_owned());
                ok
            }
            _ => UNSUPPORTED.into(),
        },
        ("so", "DEV2_LTE_SMS_SENDNEWMSG") => {
            let to = data["to"].as_str().unwrap().to_owned();
            dev.sent
                .push((to, data["textContent"].as_str().unwrap().to_owned()));
            dev.polls_since_send = Some(0);
            ok
        }
        _ => UNSUPPORTED.into(),
    }
}

/// Entries of a page of `inbox`, newest (highest index) first.
fn page_entries(inbox: &[Sms], page: u32) -> Vec<Sms> {
    let mut sorted = inbox.to_vec();
    sorted.sort_by_key(|m| std::cmp::Reverse(m.index));
    let start = ((page.max(1) - 1) * 8) as usize;
    sorted.into_iter().skip(start).take(8).collect()
}

/// Index of the message an entry act targets: its stack is the 1-based
/// position on the selected page (an NE200 page lists index 8 at stack 1).
fn entry_at(dev: &Device, data: &Value) -> Option<u32> {
    let stack = data["stack"].as_str().unwrap();
    let pos: usize = stack.split(',').next().unwrap().parse().unwrap();
    page_entries(&dev.inbox, dev.page)
        .get(pos.checked_sub(1)?)
        .map(|m| m.index)
}

fn inbox(messages: &[(u32, &str)]) -> Vec<Sms> {
    messages
        .iter()
        .map(|&(index, content)| Sms {
            index,
            from: format!("+3361234{index:04}"),
            content: content.to_owned(),
            unread: true,
        })
        .collect()
}

fn device(mode: SessionMode, messages: u32) -> Device {
    Device {
        mode: Some(mode),
        send_result: "1",
        send_outcome: "1",
        sending_polls: 2,
        inbox: (1..=messages)
            .map(|i| Sms {
                index: i,
                from: format!("+3361234{i:04}"),
                content: if i == 2 {
                    "two\u{12}lines é😀".to_owned()
                } else {
                    format!("message {i}")
                },
                unread: true,
            })
            .collect(),
        ..Default::default()
    }
}

fn client(url: &str, password: &str) -> Client {
    let mut cfg = ClientConfig::new(url, USER, password);
    cfg.timeout = Duration::from_secs(5);
    cfg.send_result_timeout = Duration::from_secs(2);
    cfg.send_result_interval = Duration::from_millis(100);
    Client::new(cfg).unwrap()
}

/// A client keeping the device from saving sent SMS, as the gateway does.
fn client_without_saved_sent(url: &str) -> Client {
    let mut cfg = client(url, PASSWORD).config().clone();
    cfg.save_sent_messages = Some(false);
    Client::new(cfg).unwrap()
}

/// `saveSentMsg`, and the number of reads and writes of `DEV2_LTE_SMS_CFG`.
fn sms_cfg(dev: &Shared) -> (Option<String>, usize, usize) {
    let d = dev.lock().unwrap();
    let count = |act: &str| d.acts.iter().filter(|a| *a == act).count();
    (
        d.save_sent.clone(),
        count("go DEV2_LTE_SMS_CFG"),
        count("so DEV2_LTE_SMS_CFG"),
    )
}

#[tokio::test]
async fn auto_probe_reaches_cbc_without_extra_credential_checks() {
    let (url, dev) = spawn(device(SessionMode::Cbc, 0)).await;
    let mut c = client(&url, PASSWORD);
    assert_eq!(c.login().await.unwrap(), Variant::Cbc);
    assert_eq!(c.variant(), Some(Variant::Cbc));
    let d = dev.lock().unwrap();
    // GCM and GCM-OAEP got the headerless reply, then CBC was understood.
    assert_eq!(
        (
            d.login_requests,
            d.headerless_replies,
            d.credential_checks,
            d.logins_ok
        ),
        (3, 2, 1, 1)
    );
}

#[tokio::test]
async fn ui_script_hint_selects_cbc_first() {
    let mut d = device(SessionMode::Cbc, 0);
    d.encrypt_js = Some("var aes = CryptoJS.AES.encrypt(s, k, {mode: CryptoJS.mode.CBC});");
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    assert_eq!(c.login().await.unwrap(), Variant::Cbc);
    let d = dev.lock().unwrap();
    assert_eq!((d.login_requests, d.headerless_replies), (1, 0));
}

#[tokio::test]
async fn wrong_password_costs_a_single_credential_check() {
    let (url, dev) = spawn(device(SessionMode::Gcm, 0)).await;
    let mut c = client(&url, "wrong");
    let err = c.unread_count().await.unwrap_err();
    assert!(
        matches!(err, Error::Login(LoginError::BadCredentials)),
        "{err:?}"
    );
    assert_eq!(err.kind(), ErrorKind::NotExecuted);
    let d = dev.lock().unwrap();
    assert_eq!((d.login_requests, d.credential_checks), (1, 1));
}

/// Time left before the client logs in again, from the error of a call
/// held back after a refused login.
fn held_back_for(err: &Error) -> Duration {
    match err {
        Error::Login(LoginError::Backoff { retry_in, .. }) => *retry_in,
        other => panic!("not held back: {other:?}"),
    }
}

#[tokio::test]
async fn refused_logins_are_retried_after_a_doubling_delay() {
    let (url, dev) = spawn(device(SessionMode::Gcm, 0)).await;
    let mut cfg = client(&url, "wrong").config().clone();
    cfg.login_backoff_max = Duration::from_secs(150);
    let mut c = Client::new(cfg).unwrap();
    for (refusals, delay) in [(1, 60), (2, 120), (3, 150), (4, 150)] {
        let err = c.unread_count().await.unwrap_err();
        assert!(
            matches!(err, Error::Login(LoginError::BadCredentials)),
            "{err:?}"
        );
        let requests = {
            let d = dev.lock().unwrap();
            assert_eq!(d.credential_checks, refusals);
            d.requests
        };
        // The clock only moves when told to, and nothing below waits for
        // the device: calls held back fail at once.
        tokio::time::pause();
        let delay = Duration::from_secs(delay);
        let margin = Duration::from_secs(10);
        let err = c.unread_count().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotExecuted);
        let detailed = err.detailed();
        assert!(
            detailed.contains("not retrying for")
                && detailed.contains("wrong username or password"),
            "{detailed}"
        );
        let left = held_back_for(&err);
        assert!(left <= delay && left > delay - margin, "{left:?}");
        tokio::time::advance(delay - margin).await;
        held_back_for(&c.inbox().await.unwrap_err());
        held_back_for(&c.send_sms("+33612345678", "hi").await.unwrap_err());
        assert_eq!(dev.lock().unwrap().requests, requests);
        tokio::time::advance(margin).await;
        tokio::time::resume();
    }
    let err = c.unread_count().await.unwrap_err();
    assert!(
        matches!(err, Error::Login(LoginError::BadCredentials)),
        "{err:?}"
    );
    let d = dev.lock().unwrap();
    assert_eq!((d.credential_checks, d.logins_ok), (5, 0));
    assert!(d.sent.is_empty());
}

#[tokio::test]
async fn explicit_login_success_and_logout_end_the_delay() {
    let mut d = device(SessionMode::Gcm, 0);
    d.login_refusal = Some(71234);
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let err = c.unread_count().await.unwrap_err();
    assert!(
        matches!(err, Error::Login(LoginError::Refused(71234))),
        "{err:?}"
    );
    assert!(held_back_for(&c.unread_count().await.unwrap_err()) <= Duration::from_secs(60));
    // An explicit login always reaches the device; a refusal doubles the
    // delay.
    let err = c.login().await.unwrap_err();
    assert!(
        matches!(err, Error::Login(LoginError::Refused(71234))),
        "{err:?}"
    );
    assert!(held_back_for(&c.unread_count().await.unwrap_err()) > Duration::from_secs(60));
    // A successful login resets it.
    dev.lock().unwrap().login_refusal = None;
    c.login().await.unwrap();
    dev.lock().unwrap().login_refusal = Some(71234);
    c.drop_session();
    c.unread_count().await.unwrap_err();
    assert!(held_back_for(&c.unread_count().await.unwrap_err()) <= Duration::from_secs(60));
    assert_eq!(dev.lock().unwrap().credential_checks, 4);

    // Logging out, which a pause of the gateway does, ends the delay even
    // without a session: the next request logs in at once.
    dev.lock().unwrap().login_refusal = None;
    held_back_for(&c.unread_count().await.unwrap_err());
    let requests = dev.lock().unwrap().requests;
    c.logout().await.unwrap();
    assert_eq!(dev.lock().unwrap().requests, requests);
    assert_eq!(c.unread_count().await.unwrap(), 0);
    let d = dev.lock().unwrap();
    assert_eq!((d.credential_checks, d.logins_ok), (5, 2));
}

/// A URL where nothing listens: connections are refused.
async fn unreachable_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[tokio::test]
async fn unreachable_device_does_not_hold_back_logins() {
    let mut c = client(&unreachable_url().await, PASSWORD);
    // Each call tries again: only a refusal by the device holds logins back.
    for _ in 0..2 {
        let err = c.unread_count().await.unwrap_err();
        assert!(matches!(err, Error::Unreachable(_)), "{err:?}");
    }
}

/// Asserts that nothing in `err` (messages, sources, debug output) tells
/// where the device at `url` is: neither its address nor a requested path.
fn assert_no_device_address(err: &Error, url: &str) {
    let (host, port) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once(':')
        .unwrap();
    let mut texts = vec![err.to_string(), err.detailed(), format!("{err:?}")];
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        texts.push(s.to_string());
        texts.push(format!("{s:?}"));
        source = s.source();
    }
    for text in texts {
        for needle in [host, port, "http://", "/cgi", "getGDPRParm"] {
            assert!(!text.contains(needle), "{needle:?} in {text:?}");
        }
    }
}

#[tokio::test]
async fn transport_errors_do_not_reveal_the_device_address() {
    // Unreachable device. The cause is kept.
    let url = unreachable_url().await;
    let err = client(&url, PASSWORD).unread_count().await.unwrap_err();
    assert!(matches!(err, Error::Unreachable(_)), "{err:?}");
    assert!(err.detailed().starts_with("device unreachable: "), "{err}");
    assert_no_device_address(&err, &url);

    // Connection closed during the login.
    let mut d = device(SessionMode::Gcm, 0);
    d.key_exchange_closed = true;
    let (url, _) = spawn(d).await;
    let err = client(&url, PASSWORD).unread_count().await.unwrap_err();
    assert!(
        matches!(err, Error::Login(LoginError::Transport(_))),
        "{err:?}"
    );
    assert_no_device_address(&err, &url);

    // Connection closed after a send left: the error a message keeps.
    let mut d = device(SessionMode::Gcm, 0);
    d.fail_on = Some(("so", "DEV2_LTE_SMS_SENDNEWMSG", Failure::Replaced));
    let (url, _) = spawn(d).await;
    let err = client(&url, PASSWORD)
        .send_sms("+33612345678", "hi")
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutcomeUnknown, "{err:?}");
    assert_no_device_address(&err, &url);
}

#[tokio::test]
async fn inbox_spans_pages_and_survives_session_expiry() {
    let mut d = device(SessionMode::Gcm, 11);
    // Expire the session in the middle of the page reads.
    d.fail_on = Some(("gl", "DEV2_LTE_SMS_RECVMSGENTRY", Failure::Forbidden));
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let inbox = c.inbox().await.unwrap();
    assert_eq!(inbox.len(), 11);
    assert_eq!(inbox.iter().filter(|e| e.location.page == 2).count(), 3);
    let two = inbox.iter().find(|e| e.index == 2).unwrap();
    assert_eq!(two.content, "two\nlines é😀");
    assert!(two.received_at.is_some());
    assert_eq!(dev.lock().unwrap().logins_ok, 2);
}

#[tokio::test]
async fn inbox_is_loaded_before_listing_and_marked_read_in_place() {
    let mut d = device(SessionMode::Cbc, 0);
    d.inbox = inbox(&[
        (4, "first"),
        (7, "second"),
        (
            8,
            "accents éèàçù €, emoji 📡\u{12}ligne 2\u{11}\u{12}ligne 3",
        ),
    ]);
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    assert_eq!(c.unread_count().await.unwrap(), 3);
    assert_eq!(c.inbox_total().await.unwrap(), 3);
    let entries = c.inbox().await.unwrap();
    let listed: Vec<(u32, &str)> = entries
        .iter()
        .map(|e| (e.index, e.location.stack.as_str()))
        .collect();
    assert_eq!(
        listed,
        [(8, "1,0,0,0,0,0"), (7, "2,0,0,0,0,0"), (4, "3,0,0,0,0,0")]
    );
    assert_eq!(
        entries[0].content,
        "accents éèàçù €, emoji 📡\nligne 2\r\nligne 3"
    );
    c.mark_read(&entries[1].location).await.unwrap();
    let unread: Vec<u32> = dev
        .lock()
        .unwrap()
        .inbox
        .iter()
        .filter(|m| m.unread)
        .map(|m| m.index)
        .collect();
    assert_eq!(unread, [4, 8]);
}

#[tokio::test]
async fn inbox_listing_is_bounded_whatever_the_reported_total() {
    let mut d = device(SessionMode::Gcm, 3);
    // The "not available" filler of the firmware.
    d.reported_total = Some(268_435_455);
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    assert_eq!(c.inbox().await.unwrap().len(), 3);
    // Box reload and size, then 64 pages of selection and listing.
    assert_eq!(dev.lock().unwrap().acts.len(), 2 + 2 * 64);
}

#[tokio::test]
async fn oversized_reply_is_refused() {
    let mut d = device(SessionMode::Gcm, 0);
    d.fail_on = Some(("go", "DEV2_LTE_NET_STATUS", Failure::Oversized));
    let (url, _) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let err = c.unread_count().await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Protocol, "{err:?}");
    assert_eq!(c.unread_count().await.unwrap(), 0);
}

#[tokio::test]
async fn send_rejected_before_execution_is_submitted_once_after_relogin() {
    let mut d = device(SessionMode::Gcm, 0);
    d.fail_on = Some(("so", "DEV2_LTE_SMS_SENDNEWMSG", Failure::Forbidden));
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let report = c
        .send_sms("+33612345678", "hello\r\nworld\n€")
        .await
        .unwrap();
    assert_eq!(report.status, SendStatus::Sent);
    assert_eq!(report.source, Some("DEV2_LTE_SMS_SENDNEWMSG.sendResult"));
    assert_eq!(report.baseline.as_deref(), Some("1"));
    assert_eq!(report.observed, ["3", "3", "1"]);
    let d = dev.lock().unwrap();
    // Line breaks are escaped like the web UI does.
    assert_eq!(
        d.sent,
        vec![(
            "+33612345678".to_owned(),
            "hello\u{11}\u{12}world\u{12}€".to_owned()
        )]
    );
    assert_eq!(d.logins_ok, 2);
}

#[tokio::test]
async fn send_status_follows_the_first_result_attributable_to_the_send() {
    // (sendResult at rest, stale reads, "3" reads, outcome, status, observed)
    let cases = [
        ("1", 0, 1, "1", SendStatus::Sent, &["3", "1"][..]),
        ("1", 0, 2, "2", SendStatus::Busy, &["3", "3", "2"][..]),
        // Already final at the first read, which comes right after the send:
        // it differs from the value at rest, so it belongs to this send.
        ("1", 0, 0, "0", SendStatus::Failed, &["0"][..]),
        ("2", 0, 0, "1", SendStatus::Sent, &["1"][..]),
        // The first reads still show the result of the previous send.
        ("1", 1, 1, "1", SendStatus::Sent, &["1", "3", "1"][..]),
        ("2", 1, 1, "1", SendStatus::Sent, &["2", "3", "1"][..]),
        ("0", 2, 1, "1", SendStatus::Sent, &["0", "0", "3", "1"][..]),
        ("2", 1, 0, "1", SendStatus::Sent, &["2", "1"][..]),
    ];
    for (rest, stale_polls, sending_polls, outcome, status, observed) in cases {
        let mut d = device(SessionMode::Gcm, 0);
        d.send_result = rest;
        d.stale_polls = stale_polls;
        d.sending_polls = sending_polls;
        d.send_outcome = outcome;
        let (url, dev) = spawn(d).await;
        let mut c = client(&url, PASSWORD);
        let report = c.send_sms("+33612345678", "hi").await.unwrap();
        assert_eq!(report.status, status, "{rest} {observed:?}");
        assert_eq!(report.baseline.as_deref(), Some(rest));
        assert_eq!(report.observed, observed);
        let d = dev.lock().unwrap();
        assert_eq!((d.sent.len(), d.send_result), (1, outcome));
    }
}

#[tokio::test]
async fn busy_result_left_by_a_previous_send_is_not_reported_again() {
    let mut d = device(SessionMode::Gcm, 0);
    d.sending_polls = 1;
    d.send_outcome = "2";
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let first = c.send_sms("+33612345678", "hi").await.unwrap();
    assert_eq!(first.status, SendStatus::Busy);
    assert_eq!(first.observed, ["3", "2"]);
    // The next submission is accepted, but `sendResult` still reads the "2"
    // left by the first one for the whole polling window. Reporting it as
    // busy would make the caller submit the message again, although it may
    // have been sent.
    dev.lock().unwrap().stale_polls = u32::MAX / 2;
    let second = c.send_sms("+33612345678", "hi").await.unwrap();
    assert_eq!(second.status, SendStatus::Submitted);
    assert_eq!(second.baseline.as_deref(), Some("2"));
    assert!(second.observed.len() > 1, "{:?}", second.observed);
    assert!(second.observed.iter().all(|v| v == "2"));
    assert_eq!(dev.lock().unwrap().sent.len(), 2);
}

#[tokio::test]
async fn send_without_result_attribute_is_reported_submitted() {
    let mut d = device(SessionMode::Gcm, 0);
    d.no_send_result = true;
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    // The DEV2_LTE_NET_STATUS fallback is refused (9003): still sent once.
    for _ in 0..2 {
        let report = c.send_sms("+33612345678", "hi").await.unwrap();
        assert_eq!(
            (report.status, report.source),
            (SendStatus::Submitted, None)
        );
    }
    let d = dev.lock().unwrap();
    assert_eq!((d.sent.len(), d.logins_ok), (2, 1));
}

#[tokio::test]
async fn ambiguous_send_reply_is_never_resent() {
    let mut d = device(SessionMode::Cbc, 0);
    d.fail_on = Some(("so", "DEV2_LTE_SMS_SENDNEWMSG", Failure::Garbage));
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let err = c.send_sms("+33612345678", "hi").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutcomeUnknown, "{err:?}");
    assert!(!c.is_logged_in());
    {
        let d = dev.lock().unwrap();
        assert!(d.sent.is_empty());
        assert_eq!(d.logins_ok, 1);
    }
    // The next call logs in again transparently.
    assert_eq!(c.unread_count().await.unwrap(), 0);
    let d = dev.lock().unwrap();
    assert_eq!(d.logins_ok, 2);
    assert!(d.sent.is_empty());
}

#[tokio::test]
async fn replaced_session_is_renewed_transparently_on_reads() {
    let mut d = device(SessionMode::Cbc, 0);
    d.fail_on = Some(("go", "DEV2_LTE_NET_STATUS", Failure::Replaced));
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    assert_eq!(c.unread_count().await.unwrap(), 0);
    assert_eq!(dev.lock().unwrap().logins_ok, 2);
}

#[tokio::test]
async fn send_on_a_replaced_session_is_unknown_and_never_resent() {
    let mut d = device(SessionMode::Cbc, 0);
    d.fail_on = Some(("so", "DEV2_LTE_SMS_SENDNEWMSG", Failure::Replaced));
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let err = c.send_sms("+33612345678", "hi").await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::OutcomeUnknown, "{err:?}");
    assert!(!c.is_logged_in());
    assert!(dev.lock().unwrap().sent.is_empty());
    // The dead session is not reused: the next call logs in again.
    assert_eq!(c.unread_count().await.unwrap(), 0);
    let d = dev.lock().unwrap();
    assert_eq!(d.logins_ok, 2);
    assert!(d.sent.is_empty());
}

/// Deletes a listed entry from the page where the listing saw it.
async fn delete_listed(c: &mut Client, entry: &InboxEntry) -> Option<InboxEntry> {
    c.delete_sms_on_page(entry.location.page, |e| e.same_entry(entry))
        .await
        .unwrap()
}

/// Acts received since the `from`-th one.
fn acts_since(dev: &Shared, from: usize) -> Vec<String> {
    dev.lock().unwrap().acts[from..].to_vec()
}

#[tokio::test]
async fn listed_entries_are_deleted_backwards_in_four_requests_each() {
    let (url, dev) = spawn(device(SessionMode::Gcm, 20)).await;
    let mut c = client(&url, PASSWORD);
    let listed = c.inbox().await.unwrap();
    assert_eq!(listed.last().unwrap().location.page, 3);
    for entry in listed.iter().rev() {
        let before = dev.lock().unwrap().acts.len();
        let deleted = delete_listed(&mut c, entry).await.unwrap();
        assert_eq!(deleted.index, entry.index);
        assert_eq!(
            acts_since(&dev, before),
            [
                "so DEV2_LTE_SMS_RECVMSGBOX PageNumber=0".to_owned(),
                format!(
                    "so DEV2_LTE_SMS_RECVMSGBOX PageNumber={}",
                    entry.location.page
                ),
                "gl DEV2_LTE_SMS_RECVMSGENTRY".to_owned(),
                "do DEV2_LTE_SMS_RECVMSGENTRY".to_owned(),
            ]
        );
    }
    {
        let d = dev.lock().unwrap();
        assert!(d.inbox.is_empty());
        // Each deletion used the stack of the page read just before it.
        assert_eq!((d.deletes_after_page_read, d.logins_ok), (20, 1));
    }

    c.logout().await.unwrap();
    assert!(!c.is_logged_in());
    assert!(dev.lock().unwrap().session.is_none());
}

#[tokio::test]
async fn only_the_listed_message_is_deleted_at_its_current_stack() {
    // Even if page listings lagged behind the inbox until the next reload.
    let mut d = device(SessionMode::Gcm, 9);
    d.stale_view = true;
    let (url, dev) = spawn(d).await;
    let mut c = client(&url, PASSWORD);
    let listed = c.inbox().await.unwrap();
    let at = |index: u32| listed.iter().find(|e| e.index == index).unwrap();

    // Index 1 (page 2) now holds another message: nothing is deleted.
    {
        let mut d = dev.lock().unwrap();
        d.inbox.retain(|m| m.index != 1);
        d.inbox.extend(inbox(&[(1, "reused index")]));
    }
    let before = dev.lock().unwrap().acts.len();
    assert_eq!(delete_listed(&mut c, at(1)).await, None);
    assert_eq!(
        acts_since(&dev, before),
        [
            "so DEV2_LTE_SMS_RECVMSGBOX PageNumber=0",
            "so DEV2_LTE_SMS_RECVMSGBOX PageNumber=2",
            "gl DEV2_LTE_SMS_RECVMSGENTRY"
        ]
    );

    // A new message moves every entry one place down: index 2 leaves page
    // 1, index 3 takes its stack there.
    assert_eq!(at(3).location.stack, "7,0,0,0,0,0");
    dev.lock().unwrap().inbox.extend(inbox(&[(10, "newer")]));
    assert_eq!(delete_listed(&mut c, at(2)).await, None);
    let deleted = delete_listed(&mut c, at(3)).await.unwrap();
    assert_eq!(deleted.location.stack, "8,0,0,0,0,0");

    let mut left: Vec<u32> = dev.lock().unwrap().inbox.iter().map(|m| m.index).collect();
    left.sort();
    assert_eq!(left, [1, 2, 4, 5, 6, 7, 8, 9, 10]);
}

#[tokio::test]
async fn saving_of_sent_messages_is_turned_off_once_per_session() {
    let mut d = device(SessionMode::Gcm, 2);
    d.save_sent = Some("1".into());
    let (url, dev) = spawn(d).await;
    let mut c = client_without_saved_sent(&url);
    // Sends never check the setting, so that it cannot affect their outcome.
    let report = c.send_sms("+33612345678", "hi").await.unwrap();
    assert_eq!(report.status, SendStatus::Sent);
    assert_eq!(sms_cfg(&dev), (Some("1".into()), 0, 0));
    // The first status read of the session reads the setting, turns it off
    // and reads it again to confirm.
    let before = dev.lock().unwrap().acts.len();
    assert_eq!(c.unread_count().await.unwrap(), 2);
    assert_eq!(
        acts_since(&dev, before),
        [
            "go DEV2_LTE_NET_STATUS",
            "go DEV2_LTE_SMS_CFG",
            "so DEV2_LTE_SMS_CFG",
            "go DEV2_LTE_SMS_CFG"
        ]
    );
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 2, 1));
    c.lte_status().await.unwrap();
    c.unread_count().await.unwrap();
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 2, 1));
    // Someone turns it back on in the web UI, which takes the session over.
    {
        let mut d = dev.lock().unwrap();
        d.save_sent = Some("1".into());
        d.fail_on = Some(("go", "DEV2_LTE_NET_STATUS", Failure::Replaced));
    }
    assert_eq!(c.unread_count().await.unwrap(), 2);
    assert_eq!(dev.lock().unwrap().logins_ok, 2);
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 4, 2));
}

#[tokio::test]
async fn saving_already_off_costs_one_read_per_session() {
    let mut d = device(SessionMode::Gcm, 0);
    d.save_sent = Some("0".into());
    let (url, dev) = spawn(d).await;
    let mut c = client_without_saved_sent(&url);
    c.unread_count().await.unwrap();
    c.lte_status().await.unwrap();
    c.unread_count().await.unwrap();
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 1, 0));
    // A new session (after a pause, for instance) checks it again.
    c.logout().await.unwrap();
    c.lte_status().await.unwrap();
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 2, 0));
}

#[tokio::test]
async fn unsupported_or_refused_setting_never_fails_regular_operations() {
    // Firmware without the setting: the read is refused (9003).
    let (url, dev) = spawn(device(SessionMode::Gcm, 1)).await;
    let mut c = client_without_saved_sent(&url);
    assert_eq!(c.unread_count().await.unwrap(), 1);
    assert_eq!(c.unread_count().await.unwrap(), 1);
    assert_eq!(c.inbox().await.unwrap().len(), 1);
    assert_eq!(c.save_sent_messages().await.unwrap(), None);
    // Once by the check, once by the explicit read.
    assert_eq!(sms_cfg(&dev), (None, 2, 0));

    // The device refuses the change: tried once per session.
    let mut d = device(SessionMode::Gcm, 1);
    d.save_sent = Some("1".into());
    d.sms_cfg_read_only = true;
    let (url, dev) = spawn(d).await;
    let mut c = client_without_saved_sent(&url);
    c.lte_status().await.unwrap();
    assert_eq!(c.unread_count().await.unwrap(), 1);
    assert_eq!(c.inbox().await.unwrap().len(), 1);
    assert_eq!(sms_cfg(&dev), (Some("1".into()), 1, 1));
    let err = c.set_save_sent_messages(false).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused, "{err:?}");
}

#[tokio::test]
async fn session_lost_during_the_setting_check_does_not_fail_the_read() {
    let mut d = device(SessionMode::Gcm, 1);
    d.save_sent = Some("1".into());
    d.fail_on = Some(("go", "DEV2_LTE_SMS_CFG", Failure::Replaced));
    let (url, dev) = spawn(d).await;
    let mut c = client_without_saved_sent(&url);
    assert_eq!(c.unread_count().await.unwrap(), 1);
    assert!(!c.is_logged_in());
    // The next call logs in again and applies the setting on the new session.
    assert_eq!(c.unread_count().await.unwrap(), 1);
    assert_eq!(dev.lock().unwrap().logins_ok, 2);
    assert_eq!(sms_cfg(&dev), (Some("0".into()), 3, 1));
}
