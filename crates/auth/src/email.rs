use std::fmt;
use std::str::FromStr;

use lettre::Address;

/// RFC 5321 caps a forward path at 256 octets including the angle brackets.
const MAX_LEN: usize = 254;

/// A syntactically valid email address, trimmed and lowercased so one inbox maps to one account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Email(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not a valid email address")]
pub struct InvalidEmail;

impl Email {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Email {
    type Err = InvalidEmail;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let email = raw.trim().to_lowercase();
        if email.len() > MAX_LEN || !email.is_ascii() {
            return Err(InvalidEmail);
        }
        let address = Address::from_str(&email).map_err(|_| InvalidEmail)?;
        if !address.domain().contains('.') {
            return Err(InvalidEmail);
        }
        Ok(Self(email))
    }
}

impl fmt::Display for Email {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_case_and_whitespace() {
        let email: Email = "  Mario.Rossi@Example.IT \n".parse().expect("valid");
        assert_eq!(email.as_str(), "mario.rossi@example.it");
        assert_eq!(email.to_string(), "mario.rossi@example.it");
    }

    #[test]
    fn keeps_plus_addressing() {
        let email: Email = "mario+fanta@example.it".parse().expect("valid");
        assert_eq!(email.as_str(), "mario+fanta@example.it");
    }

    #[test]
    fn rejects_malformed_addresses() {
        for raw in [
            "",
            "mario",
            "@example.it",
            "mario@",
            "mario@localhost",
            "ma rio@example.it",
            "mario@exa mple.it",
            "mario@@example.it",
            "màrio@example.it",
            "mario@example.it\r\nBcc: victim@example.it",
        ] {
            assert_eq!(raw.parse::<Email>(), Err(InvalidEmail), "{raw:?}");
        }
    }

    #[test]
    fn rejects_overlong_addresses() {
        let raw = format!("{}@example.it", "a".repeat(MAX_LEN));
        assert_eq!(raw.parse::<Email>(), Err(InvalidEmail));
    }
}
