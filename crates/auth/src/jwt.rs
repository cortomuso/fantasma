use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::keys::{SigningKey, VerifyingKey};

/// RFC 9068 access tokens, which a client holds on behalf of a user.
pub const ACCESS_TOKEN: &str = "at+jwt";
/// Access tokens a client holds for itself, with no user behind them.
pub const CLIENT_TOKEN: &str = "client-at+jwt";
/// ID tokens.
pub const ID_TOKEN: &str = "JWT";

/// A claims set that travels as one kind of JWT. Its `typ` header is signed along with it, so a
/// token of one kind never verifies as another.
pub trait Claims: Serialize + DeserializeOwned {
    const TYP: &'static str;
}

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
pub fn sign<C: Claims>(key: &SigningKey, claims: &C) -> String {
    let header = Header {
        alg: "ES256",
        typ: C::TYP,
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
pub fn verify<'k, C: Claims>(
    token: &str,
    key: impl FnOnce(&str) -> Option<&'k VerifyingKey>,
) -> Result<C, InvalidJwt> {
    let mut parts = token.splitn(3, '.');
    let (Some(header), Some(claims), Some(signature)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(InvalidJwt);
    };
    let header_json = URL_SAFE_NO_PAD.decode(header).map_err(|_| InvalidJwt)?;
    let parsed: Header<'_> = serde_json::from_slice(&header_json).map_err(|_| InvalidJwt)?;
    if parsed.alg != "ES256" || parsed.typ != C::TYP {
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

    /// Three kinds of token with the same claims, told apart by `typ` alone.
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Access {
        sub: String,
    }

    impl Claims for Access {
        const TYP: &'static str = ACCESS_TOKEN;
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct ClientAccess {
        sub: String,
    }

    impl Claims for ClientAccess {
        const TYP: &'static str = CLIENT_TOKEN;
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Id {
        sub: String,
    }

    impl Claims for Id {
        const TYP: &'static str = ID_TOKEN;
    }

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Nope {
        nope: u8,
    }

    impl Claims for Nope {
        const TYP: &'static str = ACCESS_TOKEN;
    }

    fn claims() -> Access {
        Access {
            sub: "mario".into(),
        }
    }

    #[test]
    fn round_trips() {
        let (key, _) = SigningKey::generate();
        let token = sign(&key, &claims());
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
        let decoded: Access = verify(&token, |kid| {
            (kid == key.kid()).then(|| key.verifying_key())
        })
        .expect("valid");
        assert_eq!(decoded, claims());
    }

    #[test]
    fn a_token_verifies_only_as_its_own_kind() {
        let (key, _) = SigningKey::generate();
        let find = |kid: &str| (kid == key.kid()).then(|| key.verifying_key());
        let access = sign(&key, &claims());
        let client = sign(
            &key,
            &ClientAccess {
                sub: "fanta-app".into(),
            },
        );

        assert_eq!(verify::<Id>(&access, find), Err(InvalidJwt));
        assert_eq!(verify::<ClientAccess>(&access, find), Err(InvalidJwt));
        assert_eq!(verify::<Access>(&client, find), Err(InvalidJwt));
        assert_eq!(verify::<Id>(&client, find), Err(InvalidJwt));
        assert!(verify::<ClientAccess>(&client, find).is_ok());
    }

    #[test]
    fn rejects_the_wrong_key_or_signature() {
        let (key, _) = SigningKey::generate();
        let (other, _) = SigningKey::generate();
        let token = sign(&key, &claims());
        let find = |kid: &str| (kid == key.kid()).then(|| key.verifying_key());

        assert_eq!(
            verify::<Access>(&token, |_| None),
            Err(InvalidJwt),
            "unknown kid"
        );
        assert_eq!(
            verify::<Access>(&token, |_| Some(other.verifying_key())),
            Err(InvalidJwt),
            "signed by someone else"
        );

        let (head, rest) = token.split_once('.').expect("parts");
        let (_, signature) = rest.split_once('.').expect("parts");
        let forged_claims = URL_SAFE_NO_PAD.encode(br#"{"sub":"luigi"}"#);
        let forged = format!("{head}.{forged_claims}.{signature}");
        assert_eq!(
            verify::<Access>(&forged, find),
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
            verify::<Access>(&unsigned, find),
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
            assert_eq!(verify::<Access>(junk, find), Err(InvalidJwt), "{junk:?}");
        }
    }

    #[test]
    fn rejects_claims_of_the_wrong_shape() {
        let (key, _) = SigningKey::generate();
        let token = sign(&key, &Nope { nope: 1 });
        let result = verify::<Access>(&token, |_| Some(key.verifying_key()));
        assert_eq!(result, Err(InvalidJwt));
    }
}
