//! SMS settings (`DEV2_LTE_SMS_CFG`).
//!
//! Not verified on hardware yet: the object and its `saveSentMsg` attribute
//! were seen in the web UI, and the root stack and the `"0"` / `"1"` values
//! are assumed from the other SMS objects.

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::act::{Act, as_list};
use crate::client::{Client, Session, run_session};
use crate::error::{ErrorKind, Result};

const SMS_CFG_OID: &str = "DEV2_LTE_SMS_CFG";
const SAVE_SENT_ATTR: &str = "saveSentMsg";

/// Reads an on/off value: `"1"` / `"0"`, tolerating `"true"` / `"false"`
/// and JSON numbers or booleans.
fn parse_switch(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// What applying the wanted value of `saveSentMsg` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The setting already had the wanted value.
    Unchanged,
    /// The setting was changed, and the device confirmed it.
    Changed,
    /// The device does not report the setting.
    Unsupported,
    /// The device accepted the change but still reports the other value.
    NotConfirmed,
}

impl Session {
    /// Reads `saveSentMsg`; `None` when the device does not report it (act
    /// refused, attribute absent or of unknown value).
    async fn save_sent_messages(&mut self) -> Result<Option<bool>> {
        let data = self
            .optional(Act::get(SMS_CFG_OID, &[SAVE_SENT_ATTR]))
            .await?;
        let obj = as_list(data).into_iter().next().unwrap_or_default();
        let value = obj.get(SAVE_SENT_ATTR);
        let save = value.and_then(parse_switch);
        if save.is_none() {
            debug!(?value, "saveSentMsg not reported or not understood");
        }
        Ok(save)
    }

    async fn set_save_sent_messages(&mut self, save: bool) -> Result<()> {
        // Setting a value is idempotent: safe to send again.
        let act = Act::set(SMS_CFG_OID)
            .attr(SAVE_SENT_ATTR, if save { "1" } else { "0" })
            .replay_safe(true);
        self.act(&act).await.map(|_| ())
    }

    /// Reads the setting, changes it only when it differs from `wanted`,
    /// then reads it again to confirm.
    async fn apply_save_sent_messages(&mut self, wanted: bool) -> Result<Applied> {
        match self.save_sent_messages().await? {
            None => return Ok(Applied::Unsupported),
            Some(save) if save == wanted => return Ok(Applied::Unchanged),
            Some(_) => {}
        }
        self.set_save_sent_messages(wanted).await?;
        Ok(match self.save_sent_messages().await? {
            Some(save) if save == wanted => Applied::Changed,
            _ => Applied::NotConfirmed,
        })
    }
}

impl Client {
    /// Whether the device keeps a copy of every sent SMS in its sent box
    /// (`DEV2_LTE_SMS_CFG.saveSentMsg`). `None` when the device does not
    /// report the setting. Not verified on hardware yet.
    pub async fn save_sent_messages(&mut self) -> Result<Option<bool>> {
        run_session!(self, s => s.save_sent_messages().await)
    }

    /// Turns the device setting that keeps a copy of every sent SMS on or
    /// off (`so DEV2_LTE_SMS_CFG` with `saveSentMsg` `"1"` / `"0"`). Messages
    /// already in the sent box stay there. Not verified on hardware yet.
    pub async fn set_save_sent_messages(&mut self, save: bool) -> Result<()> {
        run_session!(self, s => s.set_save_sent_messages(save).await)
    }

    /// Applies [`ClientConfig::save_sent_messages`](crate::ClientConfig) to
    /// the current session, once. Called after a successful status read,
    /// never during a send. Best effort: nothing is returned, the session is
    /// not renewed, and a transient failure (session lost, device
    /// unreachable, timeout) leaves the check to the next status read.
    pub(crate) async fn apply_session_settings(&mut self) {
        let Some(wanted) = self.config().save_sent_messages else {
            return;
        };
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| !s.poisoned && !s.settings_applied)
        else {
            return;
        };
        let result = session.apply_save_sent_messages(wanted).await;
        let problem = match result {
            Ok(Applied::Unchanged) => {
                debug!(
                    save = wanted,
                    "device saveSentMsg setting already as wanted"
                );
                None
            }
            Ok(Applied::Changed) => {
                info!(
                    save = wanted,
                    "changed the device setting that keeps a copy of sent SMS (saveSentMsg)"
                );
                None
            }
            Ok(Applied::Unsupported) => Some("the device does not report it".to_owned()),
            Ok(Applied::NotConfirmed) => {
                Some("the device accepted the change but still reports the other value".into())
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotExecuted | ErrorKind::OutcomeUnknown) => {
                debug!(error = %e.detailed(), "cannot check the device saveSentMsg setting now");
                self.discard_poisoned();
                return;
            }
            Err(e) => Some(e.detailed()),
        };
        session.settings_applied = true;
        let Some(reason) = problem else {
            return;
        };
        if self.settings_warned {
            debug!(save = wanted, %reason, "cannot apply the device saveSentMsg setting");
        } else {
            self.settings_warned = true;
            warn!(
                save = wanted,
                %reason,
                "cannot apply the device setting that keeps a copy of sent SMS \
                 (DEV2_LTE_SMS_CFG.saveSentMsg); later failures are logged at debug level"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_values_tolerate_device_formats() {
        for (raw, expected) in [
            (r#""1""#, Some(true)),
            (r#""0""#, Some(false)),
            (r#"" TRUE ""#, Some(true)),
            (r#""false""#, Some(false)),
            ("1", Some(true)),
            ("false", Some(false)),
            (r#""2""#, None),
            (r#""""#, None),
            ("null", None),
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(parse_switch(&value), expected, "{raw}");
        }
    }
}
