//! Phone number normalization, validation and log masking.

use std::fmt;

use phonenumber::country::Id;
use phonenumber::metadata::DATABASE;
use phonenumber::{Mode, PhoneNumber, Type};

use crate::config::ValidationConfig;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NumberError {
    #[error("not a valid phone number")]
    Invalid,
    #[error("destination not allowed by the gateway policy")]
    NotAllowed,
    #[error("premium-rate and shared-cost numbers are not allowed by the gateway policy")]
    PremiumRate,
}

pub struct NumberPolicy {
    region: Id,
    /// Country calling code of `region`, the only one allowed when
    /// `allowed` is empty.
    region_code: Option<u16>,
    allowed: Vec<String>,
    denied: Vec<String>,
    allow_premium_rate: bool,
}

impl NumberPolicy {
    pub fn new(config: &ValidationConfig) -> Self {
        let region = config.default_region.parse().unwrap_or(Id::FR);
        Self {
            region,
            region_code: DATABASE.by_id(region.as_ref()).map(|m| m.country_code()),
            allowed: config.allowed_prefixes.clone(),
            denied: config.denied_prefixes.clone(),
            allow_premium_rate: config.allow_premium_rate,
        }
    }

    fn parse(&self, raw: &str) -> Result<PhoneNumber, NumberError> {
        let number =
            phonenumber::parse(Some(self.region), raw.trim()).map_err(|_| NumberError::Invalid)?;
        if !phonenumber::is_valid(&number) {
            return Err(NumberError::Invalid);
        }
        Ok(number)
    }

    /// Normalizes to E.164, without applying the destination policy.
    pub fn normalize(&self, raw: &str) -> Result<String, NumberError> {
        Ok(self.parse(raw)?.format().mode(Mode::E164).to_string())
    }

    /// Normalizes an outbound destination and applies the destination
    /// policy: denied prefixes, then allowed prefixes (by default, the
    /// calling code of the default region), then the premium-rate check.
    pub fn destination(&self, raw: &str) -> Result<String, NumberError> {
        let number = self.parse(raw)?;
        let e164 = number.format().mode(Mode::E164).to_string();
        if self.denied.iter().any(|p| e164.starts_with(p.as_str())) {
            return Err(NumberError::NotAllowed);
        }
        let allowed = if self.allowed.is_empty() {
            Some(number.code().value()) == self.region_code
        } else {
            self.allowed.iter().any(|p| e164.starts_with(p.as_str()))
        };
        if !allowed {
            return Err(NumberError::NotAllowed);
        }
        if !self.allow_premium_rate
            && matches!(
                number.number_type(&DATABASE),
                Type::PremiumRate | Type::SharedCost
            )
        {
            return Err(NumberError::PremiumRate);
        }
        Ok(e164)
    }

    /// Best-effort normalization of an inbound sender: E.164 when it parses,
    /// otherwise the raw value (alphanumeric senders, short codes).
    pub fn sender(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.chars().any(|c| c.is_ascii_alphabetic()) {
            return trimmed.to_owned();
        }
        self.normalize(trimmed)
            .unwrap_or_else(|_| trimmed.to_owned())
    }
}

/// Describes the destination policy, for the start-up log.
impl fmt::Display for NumberPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let region = self.region.as_ref();
        match self.region_code {
            _ if self.allowed.iter().any(|p| p == "+") => f.write_str("every country")?,
            _ if !self.allowed.is_empty() => f.write_str(&self.allowed.join(", "))?,
            Some(code) => write!(f, "+{code} (default region {region})")?,
            None => write!(f, "none (no calling code for {region})")?,
        }
        if !self.denied.is_empty() {
            write!(f, " except {}", self.denied.join(", "))?;
        }
        let premium = if self.allow_premium_rate {
            "allowed"
        } else {
            "refused"
        };
        write!(f, "; premium-rate and shared-cost numbers {premium}")
    }
}

/// Displays a phone number with its middle digits hidden, for logs.
pub struct Masked<'a>(pub &'a str);

impl fmt::Display for Masked<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let chars: Vec<char> = self.0.chars().collect();
        let n = chars.len();
        if n <= 4 {
            return f.write_str(&"*".repeat(n));
        }
        let head = if n > 8 { 4 } else { 1 };
        let tail = 2;
        for (i, c) in chars.iter().enumerate() {
            if i < head || i >= n - tail {
                write!(f, "{c}")?;
            } else {
                f.write_str("*")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(allowed: &[&str], denied: &[&str]) -> NumberPolicy {
        NumberPolicy::new(&ValidationConfig {
            default_region: "FR".into(),
            allowed_prefixes: allowed.iter().map(|p| p.to_string()).collect(),
            denied_prefixes: denied.iter().map(|p| p.to_string()).collect(),
            ..ValidationConfig::default()
        })
    }

    #[test]
    fn normalizes_national_and_international_forms_to_e164() {
        let p = policy(&[], &[]);
        for raw in [
            "0612345678",
            "06 12 34 56 78",
            "+33 6 12 34 56 78",
            "0033612345678",
        ] {
            assert_eq!(p.destination(raw).as_deref(), Ok("+33612345678"), "{raw}");
        }
        assert_eq!(p.normalize("+447911123456").as_deref(), Ok("+447911123456"));
        for raw in ["12", "0612", "not a number", ""] {
            assert_eq!(p.destination(raw), Err(NumberError::Invalid), "{raw}");
        }
    }

    #[test]
    fn denied_prefixes_win_over_allowed_ones() {
        let p = policy(&["+33"], &["+3389"]);
        assert!(p.destination("0612345678").is_ok());
        assert_eq!(p.destination("0899123456"), Err(NumberError::NotAllowed));
        assert_eq!(p.destination("+447911123456"), Err(NumberError::NotAllowed));
        // Normalization happens before the policy check.
        assert_eq!(
            p.destination("+33 8 99 12 34 56"),
            Err(NumberError::NotAllowed)
        );
    }

    #[test]
    fn default_destinations_are_the_calling_code_of_the_default_region() {
        let abroad = ["+447911123456", "+262692123456", "+12025550123"];
        let p = policy(&[], &[]);
        assert_eq!(
            p.destination("06 12 34 56 78").as_deref(),
            Ok("+33612345678")
        );
        // Other countries, French overseas departments included.
        for raw in abroad {
            assert_eq!(p.destination(raw), Err(NumberError::NotAllowed), "{raw}");
        }
        let belgium = NumberPolicy::new(&ValidationConfig {
            default_region: "BE".into(),
            ..ValidationConfig::default()
        });
        assert_eq!(
            belgium.destination("038123456").as_deref(),
            Ok("+3238123456")
        );
        assert_eq!(
            belgium.destination("+33612345678"),
            Err(NumberError::NotAllowed)
        );
        // "+" is the explicit opt-in for every country.
        let anywhere = policy(&["+"], &[]);
        for raw in abroad {
            assert_eq!(anywhere.destination(raw).as_deref(), Ok(raw));
        }
    }

    #[test]
    fn premium_rate_and_shared_cost_numbers_are_refused_unless_allowed() {
        // Refused even where allowed_prefixes matches them.
        let p = policy(&["+"], &[]);
        for raw in [
            "0899123456",    // premium rate
            "0836123456",    // premium rate
            "0812123456",    // premium rate
            "0810123456",    // shared cost
            "0821123456",    // shared cost
            "0884123456",    // shared cost
            "+449012345678", // United Kingdom, premium rate
            "+19005550123",  // United States, premium rate
        ] {
            assert_eq!(p.destination(raw), Err(NumberError::PremiumRate), "{raw}");
        }
        // Freephone and standard-rate service numbers are not concerned.
        for raw in ["0800123456", "0806123456"] {
            assert!(p.destination(raw).is_ok(), "{raw}");
        }
        let allowed = NumberPolicy::new(&ValidationConfig {
            allow_premium_rate: true,
            ..ValidationConfig::default()
        });
        assert_eq!(
            allowed.destination("0899123456").as_deref(),
            Ok("+33899123456")
        );
    }

    #[test]
    fn inbound_senders_keep_non_numeric_values() {
        let p = policy(&[], &[]);
        assert_eq!(p.sender("0611111111"), "+33611111111");
        assert_eq!(p.sender(" INFO "), "INFO");
        assert_eq!(p.sender("36179"), "36179");
        // The destination policy does not apply to senders.
        assert_eq!(p.sender("+447911123456"), "+447911123456");
        assert_eq!(p.sender("0899123456"), "+33899123456");
    }

    #[test]
    fn masking_hides_the_middle_digits() {
        assert_eq!(Masked("+33612345678").to_string(), "+336******78");
        assert_eq!(Masked("36179").to_string(), "3**79");
        assert_eq!(Masked("1234").to_string(), "****");
    }
}
