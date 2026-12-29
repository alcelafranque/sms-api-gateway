//! Client applications and their API keys.

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::messages;

const KEY_TAG: &str = "sgw_";
const PREFIX_LEN: usize = 12;

#[derive(Clone, sqlx::FromRow)]
pub struct App {
    pub id: Uuid,
    pub name: String,
    pub key_prefix: String,
    pub key_hash: Vec<u8>,
    pub admin: bool,
    pub enabled: bool,
    pub webhook_url: Option<String>,
    pub webhook_secret: Option<String>,
    pub inbound_keywords: Vec<String>,
    /// Messages accepted per 24 hours; `None` follows
    /// `outbound.daily_quota`, `0` is unlimited.
    pub daily_quota: Option<i32>,
    pub created_at: DateTime<Utc>,
}

/// A freshly generated API key, shown once.
pub struct NewKey {
    pub key: String,
    pub prefix: String,
    pub hash: Vec<u8>,
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    rand::rng().fill_bytes(&mut buf);
    buf
}

/// `sgw_<12 hex chars, public lookup id>_<256-bit secret, base64url>`.
pub fn generate_key() -> NewKey {
    let prefix = hex::encode(random_bytes::<{ PREFIX_LEN / 2 }>());
    let secret = URL_SAFE_NO_PAD.encode(random_bytes::<32>());
    let key = format!("{KEY_TAG}{prefix}_{secret}");
    let hash = Sha256::digest(key.as_bytes()).to_vec();
    NewKey { key, prefix, hash }
}

pub fn generate_webhook_secret() -> String {
    format!("whsec_{}", hex::encode(random_bytes::<32>()))
}

/// Extracts the lookup prefix of a presented key.
pub fn key_prefix(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(KEY_TAG)?;
    let prefix = rest.get(..PREFIX_LEN)?;
    (rest.as_bytes().get(PREFIX_LEN) == Some(&b'_')).then_some(prefix)
}

pub fn key_matches(app: &App, key: &str) -> bool {
    let hash = Sha256::digest(key.as_bytes());
    hash.as_slice().ct_eq(&app.key_hash).into()
}

/// Splits comma-separated keywords, upper-cases them and removes
/// duplicates. Routing compares keywords with the first word of an SMS, so
/// a keyword containing whitespace is refused: it could never match.
pub fn normalize_keywords(keywords: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for keyword in keywords.iter().flat_map(|k| k.split(',')).map(str::trim) {
        if keyword.contains(char::is_whitespace) {
            bail!(
                "keyword {keyword:?} contains whitespace: only the first word of an SMS \
                 is compared with keywords"
            );
        }
        if !keyword.is_empty() {
            out.push(keyword.to_uppercase());
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Whether the first word of an SMS can match `keyword` (see
/// `workers::inbound::keyword_app`).
fn keyword_can_match(keyword: &str) -> bool {
    !keyword.is_empty()
        && !keyword.contains(char::is_whitespace)
        && keyword.to_uppercase() == keyword
}

const APP_COLUMNS: &str = "id, name, key_prefix, key_hash, admin, enabled, webhook_url, \
                           webhook_secret, inbound_keywords, daily_quota, created_at";

pub async fn find_by_prefix(pool: &PgPool, prefix: &str) -> sqlx::Result<Option<App>> {
    sqlx::query_as(&format!(
        "SELECT {APP_COLUMNS} FROM apps WHERE key_prefix = $1"
    ))
    .bind(prefix)
    .fetch_optional(pool)
    .await
}

pub async fn find_by_name(pool: &PgPool, name: &str) -> sqlx::Result<Option<App>> {
    sqlx::query_as(&format!("SELECT {APP_COLUMNS} FROM apps WHERE name = $1"))
        .bind(name)
        .fetch_optional(pool)
        .await
}

pub async fn list(pool: &PgPool) -> sqlx::Result<Vec<App>> {
    sqlx::query_as(&format!("SELECT {APP_COLUMNS} FROM apps ORDER BY name"))
        .fetch_all(pool)
        .await
}

/// Enabled apps owning at least one inbound keyword, oldest first: when
/// several apps own a keyword (which earlier versions allowed), the oldest
/// one gets the messages.
pub async fn with_keywords(pool: &PgPool) -> sqlx::Result<Vec<App>> {
    sqlx::query_as(&format!(
        "SELECT {APP_COLUMNS} FROM apps WHERE enabled AND cardinality(inbound_keywords) > 0
         ORDER BY created_at, id"
    ))
    .fetch_all(pool)
    .await
}

/// Keywords that do not route as configured, left by earlier versions or
/// written to the database directly.
#[derive(Debug, Default)]
pub struct KeywordIssues {
    /// Keywords owned by several apps, enabled or not, with the app names
    /// oldest first: the oldest enabled one gets the messages.
    pub duplicated: Vec<(String, Vec<String>)>,
    /// `(keyword, app name)` pairs that no first word of an SMS can match.
    pub unusable: Vec<(String, String)>,
}

pub async fn keyword_issues(pool: &PgPool) -> sqlx::Result<KeywordIssues> {
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT k.keyword, a.name
         FROM apps a CROSS JOIN LATERAL unnest(a.inbound_keywords) AS k (keyword)
         ORDER BY k.keyword, a.created_at, a.id",
    )
    .fetch_all(pool)
    .await?;
    let mut issues = KeywordIssues::default();
    let mut by_keyword: Vec<(String, Vec<String>)> = Vec::new();
    for (keyword, app) in owners {
        if !keyword_can_match(&keyword) {
            issues.unusable.push((keyword.clone(), app.clone()));
        }
        match by_keyword.last_mut() {
            Some((last, apps)) if *last == keyword => apps.push(app),
            _ => by_keyword.push((keyword, vec![app])),
        }
    }
    issues.duplicated = by_keyword
        .into_iter()
        .filter(|(_, apps)| apps.len() > 1)
        .collect();
    Ok(issues)
}

/// Serializes the commands that set keywords, so that two of them cannot
/// give the same keyword to two apps. SHARE ROW EXCLUSIVE conflicts with
/// itself and with writes to `apps`, not with reads nor with the row locks
/// of foreign key checks: the running gateway keeps authenticating,
/// routing and storing messages meanwhile.
async fn lock_keywords(conn: &mut PgConnection) -> anyhow::Result<()> {
    sqlx::query("SELECT set_config('lock_timeout', '5s', true)")
        .execute(&mut *conn)
        .await?;
    sqlx::query("LOCK TABLE apps IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *conn)
        .await
        .context("cannot lock the apps table to check the keywords")?;
    Ok(())
}

/// Refuses `keywords` that an app other than `app_id` owns, enabled or not.
/// Must run after [`lock_keywords`].
async fn check_keywords_free(
    conn: &mut PgConnection,
    app_id: Uuid,
    keywords: &[String],
) -> anyhow::Result<()> {
    if keywords.is_empty() {
        return Ok(());
    }
    let taken: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (k.keyword) k.keyword, a.name
         FROM apps a CROSS JOIN LATERAL unnest(a.inbound_keywords) AS k (keyword)
         WHERE a.id <> $1 AND k.keyword = ANY($2)
         ORDER BY k.keyword, a.created_at, a.id",
    )
    .bind(app_id)
    .bind(keywords)
    .fetch_all(&mut *conn)
    .await?;
    if !taken.is_empty() {
        let taken: Vec<String> = taken
            .iter()
            .map(|(keyword, app)| format!("keyword {keyword:?} is already used by app {app:?}"))
            .collect();
        bail!(taken.join("; "));
    }
    Ok(())
}

pub struct CreateApp {
    pub name: String,
    pub admin: bool,
    pub webhook_url: Option<String>,
    pub keywords: Vec<String>,
    /// `None` follows `outbound.daily_quota`.
    pub daily_quota: Option<i32>,
}

/// Creates an app; returns it with its API key and webhook secret in clear.
pub async fn create(pool: &PgPool, req: CreateApp) -> anyhow::Result<(App, String)> {
    let keywords = normalize_keywords(&req.keywords)?;
    let id = Uuid::now_v7();
    let key = generate_key();
    let secret = req.webhook_url.as_ref().map(|_| generate_webhook_secret());
    let mut tx = pool.begin().await?;
    if !keywords.is_empty() {
        lock_keywords(&mut tx).await?;
        check_keywords_free(&mut tx, id, &keywords).await?;
    }
    let app = sqlx::query_as(&format!(
        "INSERT INTO apps (id, name, key_prefix, key_hash, admin, webhook_url, webhook_secret,
                           inbound_keywords, daily_quota)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING {APP_COLUMNS}"
    ))
    .bind(id)
    .bind(&req.name)
    .bind(&key.prefix)
    .bind(&key.hash)
    .bind(req.admin)
    .bind(&req.webhook_url)
    .bind(&secret)
    .bind(&keywords)
    .bind(req.daily_quota)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            anyhow::anyhow!("an app named {:?} already exists", req.name)
        }
        _ => e.into(),
    })?;
    tx.commit().await?;
    Ok((app, key.key))
}

/// Enables or disables an app and cancels the queued messages of a disabled
/// app (see [`messages::cancel_queued_of_disabled_apps`]): when disabling,
/// in the same transaction; when enabling a disabled app, before it is
/// enabled again, so that a message re-queued in the meantime is not sent.
/// Enabling an enabled app leaves its queue alone. Returns `None` when no
/// app has this name, else the number of messages cancelled.
pub async fn set_enabled(pool: &PgPool, name: &str, enabled: bool) -> sqlx::Result<Option<u64>> {
    let mut tx = pool.begin().await?;
    // Waits for the message inserts in progress, which hold the same lock
    // (see `messages::insert_outbound`): none can queue a message once the
    // app is disabled.
    let Some((id, was_enabled)): Option<(Uuid, bool)> =
        sqlx::query_as("SELECT id, enabled FROM apps WHERE name = $1 FOR NO KEY UPDATE")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(None);
    };
    let mut cancelled = 0;
    if enabled && !was_enabled {
        cancelled = messages::cancel_queued_of_disabled_apps(&mut tx, Some(id)).await?;
    }
    sqlx::query("UPDATE apps SET enabled = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(enabled)
        .execute(&mut *tx)
        .await?;
    if !enabled {
        cancelled = messages::cancel_queued_of_disabled_apps(&mut tx, Some(id)).await?;
    }
    tx.commit().await?;
    Ok(Some(cancelled))
}

pub async fn rotate_key(pool: &PgPool, name: &str) -> sqlx::Result<Option<String>> {
    let key = generate_key();
    let res = sqlx::query(
        "UPDATE apps SET key_prefix = $2, key_hash = $3, updated_at = now() WHERE name = $1",
    )
    .bind(name)
    .bind(&key.prefix)
    .bind(&key.hash)
    .execute(pool)
    .await?;
    Ok((res.rows_affected() == 1).then_some(key.key))
}

#[derive(Default)]
pub struct UpdateApp {
    pub admin: Option<bool>,
    /// `Some(None)` removes the webhook.
    pub webhook_url: Option<Option<String>>,
    pub rotate_webhook_secret: bool,
    pub keywords: Option<Vec<String>>,
    /// `Some(None)` goes back to `outbound.daily_quota`.
    pub daily_quota: Option<Option<i32>>,
}

/// Applies `req`; returns the updated app and the new webhook secret when
/// one was generated.
pub async fn update(
    pool: &PgPool,
    name: &str,
    req: UpdateApp,
) -> anyhow::Result<Option<(App, Option<String>)>> {
    let keywords = req
        .keywords
        .as_deref()
        .map(normalize_keywords)
        .transpose()?;
    let mut tx = pool.begin().await?;
    if keywords.as_ref().is_some_and(|k| !k.is_empty()) {
        lock_keywords(&mut tx).await?;
    }
    let Some(app): Option<App> = sqlx::query_as(&format!(
        "SELECT {APP_COLUMNS} FROM apps WHERE name = $1 FOR UPDATE"
    ))
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let webhook_url = req.webhook_url.unwrap_or(app.webhook_url.clone());
    let mut new_secret = None;
    let webhook_secret = match &webhook_url {
        None => None,
        Some(_) if req.rotate_webhook_secret || app.webhook_secret.is_none() => {
            new_secret = Some(generate_webhook_secret());
            new_secret.clone()
        }
        Some(_) => app.webhook_secret.clone(),
    };
    if let Some(keywords) = &keywords {
        // The keywords the app already has are not checked again: an update
        // keeping them works even when an earlier version let another app
        // own them too.
        let added: Vec<String> = keywords
            .iter()
            .filter(|k| !app.inbound_keywords.contains(k))
            .cloned()
            .collect();
        check_keywords_free(&mut tx, app.id, &added).await?;
    }
    let keywords = keywords.unwrap_or(app.inbound_keywords.clone());
    let app = sqlx::query_as(&format!(
        "UPDATE apps SET admin = $2, webhook_url = $3, webhook_secret = $4,
                         inbound_keywords = $5, daily_quota = $6, updated_at = now()
         WHERE id = $1 RETURNING {APP_COLUMNS}"
    ))
    .bind(app.id)
    .bind(req.admin.unwrap_or(app.admin))
    .bind(&webhook_url)
    .bind(&webhook_secret)
    .bind(&keywords)
    .bind(req.daily_quota.unwrap_or(app.daily_quota))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((app, new_secret)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(key: &NewKey) -> App {
        App {
            id: Uuid::now_v7(),
            name: "test".into(),
            key_prefix: key.prefix.clone(),
            key_hash: key.hash.clone(),
            admin: false,
            enabled: true,
            webhook_url: None,
            webhook_secret: None,
            inbound_keywords: Vec::new(),
            daily_quota: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn generated_keys_are_found_by_prefix_and_verified_by_hash() {
        let key = generate_key();
        assert_eq!(key_prefix(&key.key), Some(key.prefix.as_str()));
        let app = app_with(&key);
        assert!(key_matches(&app, &key.key));
        // Same prefix, different secret.
        let forged = format!("{}x", &key.key[..key.key.len() - 1]);
        assert!(!key_matches(&app, &forged));
        assert!(!key_matches(&app, &generate_key().key));
    }

    #[test]
    fn malformed_keys_have_no_prefix() {
        for key in [
            "",
            "sgw_",
            "sgw_0123456789a",
            "sgw_0123456789abXsecret",
            "xyz_0123456789ab_s",
        ] {
            assert_eq!(key_prefix(key), None, "{key}");
        }
    }

    #[test]
    fn keywords_are_split_uppercased_and_deduplicated() {
        let keywords =
            normalize_keywords(&["rdv, Agenda".into(), "RDV".into(), " ".into()]).unwrap();
        assert_eq!(keywords, ["AGENDA", "RDV"]);
    }
}
