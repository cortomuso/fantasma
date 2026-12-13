use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::keys::{SigningKey, VerifyingKey};

/// RFC 9068 access tokens.
pub const ACCESS_TOKEN: &str = "at+jwt";
/// ID tokens.
pub const ID_TOKEN: &str = "JWT";

#[derive(Debug, Serialize, Deserialize)]
struct Header<'a> {
    alg: &'a str,
    typ: &'a str,
    kid: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid token")]
pub struct InvalidJwt;

/// A compact JWS signed with ES256.
///
/// # Panics
/// When the claims fail to serialize, which a plain claims struct never does.
#[must_use]
pub fn sign(key: &SigningKey, typ: &str, claims: &impl Serialize) -> String {
    let header = Header {
        alg: "ES256",
        typ,
        kid: key.kid(),
    };
    let mut token = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("header serializes"));
    token.push('.');
    token.push_str(&URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).expect("claims serialize")));
    let signature = key.sign(token.as_bytes());
    token.push('.');
    token.push_str(&URL_SAFE_NO_PAD.encode(signature));
    token
}

/// Checks the signature and `typ`, then decodes the claims. Expiry, issuer and audience are the caller's to check.
pub fn verify<'k, C: DeserializeOwned>(
    token: &str,
    typ: &str,
    key: impl FnOnce(&str) -> Option<&'k VerifyingKey>,
) -> Result<C, InvalidJwt> {
    let mut parts = token.splitn(3, '.');
    let (Some(header), Some(claims), Some(signature)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(InvalidJwt);
    };
    let header_json = URL_SAFE_NO_PAD.decode(header).map_err(|_| InvalidJwt)?;
    let parsed: Header<'_> = serde_json::from_slice(&header_json).map_err(|_| InvalidJwt)?;
    if parsed.alg != "ES256" || parsed.typ != typ {
        return Err(InvalidJwt);
    }
    let key = key(parsed.kid).ok_or(InvalidJwt)?;
    let signature = URL_SAFE_NO_PAD.decode(signature).map_err(|_| InvalidJwt)?;
    let signed = &token[..header.len() + 1 + claims.len()];
    if !key.verify(signed.as_bytes(), &signature) {
        return Err(InvalidJwt);
    }
    let claims = URL_SAFE_NO_PAD.decode(claims).map_err(|_| InvalidJwt)?;
    serde_json::from_slice(&claims).map_err(|_| InvalidJwt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Claims {
        sub: String,
    }

    fn claims() -> Claims {
        Claims {
            sub: "mario".into(),
        }
    }

    #[test]
    fn round_trips() {
        let (key, _) = SigningKey::generate();
        let token = sign(&key, ACCESS_TOKEN, &claims());
        let header: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(token.split('.').next().expect("header"))
                .expect("b64"),
        )
        .expect("json");
        assert_eq!(
            header,
            serde_json::json!({ "alg": "ES256", "typ": "at+jwt", "kid": key.kid() })
        );
        let decoded: Claims = verify(&token, ACCESS_TOKEN, |kid| {
            (kid == key.kid()).then(|| key.verifying_key())
        })
        .expect("valid");
        assert_eq!(decoded, claims());
    }

    #[test]
    fn rejects_the_wrong_type_key_or_signature() {
        let (key, _) = SigningKey::generate();
        let (other, _) = SigningKey::generate();
        let token = sign(&key, ACCESS_TOKEN, &claims());
        let find = |kid: &str| (kid == key.kid()).then(|| key.verifying_key());

        assert_eq!(
            verify::<Claims>(&token, ID_TOKEN, find),
            Err(InvalidJwt),
            "an access token is not an ID token"
        );
        assert_eq!(
            verify::<Claims>(&token, ACCESS_TOKEN, |_| None),
            Err(InvalidJwt),
            "unknown kid"
        );
        assert_eq!(
            verify::<Claims>(&token, ACCESS_TOKEN, |_| Some(other.verifying_key())),
            Err(InvalidJwt),
            "signed by someone else"
        );

        let (head, rest) = token.split_once('.').expect("parts");
        let (_, signature) = rest.split_once('.').expect("parts");
        let forged_claims = URL_SAFE_NO_PAD.encode(br#"{"sub":"luigi"}"#);
        let forged = format!("{head}.{forged_claims}.{signature}");
        assert_eq!(
            verify::<Claims>(&forged, ACCESS_TOKEN, find),
            Err(InvalidJwt),
            "claims swapped"
        );

        let none_header = URL_SAFE_NO_PAD.encode(format!(
            r#"{{"alg":"none","typ":"at+jwt","kid":"{}"}}"#,
            key.kid()
        ));
        let unsigned = format!(
            "{none_header}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"sub":"mario"}"#)
        );
        assert_eq!(
            verify::<Claims>(&unsigned, ACCESS_TOKEN, find),
            Err(InvalidJwt),
            "alg none"
        );

        for junk in [
            "",
            "a.b",
            "a.b.c",
            "!!.!!.!!",
            &format!("{head}.!!.{signature}"),
            &format!("{head}.{rest}x"),
        ] {
            assert_eq!(
                verify::<Claims>(junk, ACCESS_TOKEN, find),
                Err(InvalidJwt),
                "{junk:?}"
            );
        }
    }

    #[test]
    fn rejects_claims_of_the_wrong_shape() {
        let (key, _) = SigningKey::generate();
        let token = sign(&key, ACCESS_TOKEN, &serde_json::json!({ "nope": 1 }));
        let result = verify::<Claims>(&token, ACCESS_TOKEN, |_| Some(key.verifying_key()));
        assert_eq!(result, Err(InvalidJwt));
    }
}
