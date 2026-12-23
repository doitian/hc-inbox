//! Channels and how each one verifies the webhooks posted to it.

use std::collections::BTreeMap;

use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

/// How far a signed request's timestamp may be from the worker's clock, in seconds.
pub const MAX_SKEW: i64 = 5 * 60;

pub const DEFAULT_SIGNATURE_HEADER: &str = "X-Webhook-Signature";
pub const DEFAULT_TIMESTAMP_HEADER: &str = "X-Webhook-Timestamp";
pub const DEFAULT_LINEAR_SIGNATURE_HEADER: &str = "Linear-Signature";

/// The `CHANNELS` setting: channel name → its verification.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct Channels(BTreeMap<String, Channel>);

impl Channels {
    pub fn parse(json: &str) -> Result<Self, String> {
        let channels: Self = serde_json::from_str(json).map_err(|err| err.to_string())?;
        channels.check()?;
        Ok(channels)
    }

    pub fn check(&self) -> Result<(), String> {
        for name in self.0.keys() {
            if !valid_name(name) {
                return Err(format!(
                    "channel {name:?}: use 1 to 64 letters, digits, '.', '_' or '-'"
                ));
            }
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Channel> {
        self.0.get(name)
    }
}

/// The `CHANNELS` binding as the Worker finds it.
pub enum Binding {
    Unset,
    Json(String),
    /// An object from `[vars]`, already deserialized.
    Object(Result<Channels, String>),
}

impl Binding {
    pub fn channels(self) -> Result<Channels, String> {
        match self {
            Self::Unset => Err("CHANNELS is not set".to_string()),
            Self::Json(json) => Channels::parse(&json),
            Self::Object(channels) => {
                let channels = channels?;
                channels.check()?;
                Ok(channels)
            }
        }
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `secret` names the Worker secret that holds the token or key, never the value itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "verify", rename_all = "lowercase", deny_unknown_fields)]
pub enum Channel {
    /// The token in `header`. In `Authorization` it follows `Bearer `; any other header holds
    /// it alone.
    Bearer {
        secret: String,
        #[serde(default = "authorization")]
        header: String,
    },
    /// A hex HMAC-SHA256 of `timestamp + "." + body` in `signature_header`, optionally after a
    /// `name=` prefix such as `v1=` or `sha256=`, and the Unix time in seconds in
    /// `timestamp_header`.
    Hmac {
        secret: String,
        #[serde(default = "signature_header")]
        signature_header: String,
        #[serde(default = "timestamp_header")]
        timestamp_header: String,
    },
    /// Linear's hex HMAC-SHA256 of the raw body in `signature_header`, with the Unix time in
    /// milliseconds in the JSON body's `webhookTimestamp` field.
    Linear {
        secret: String,
        #[serde(default = "linear_signature_header")]
        signature_header: String,
    },
}

fn authorization() -> String {
    "Authorization".to_string()
}

fn signature_header() -> String {
    DEFAULT_SIGNATURE_HEADER.to_string()
}

fn timestamp_header() -> String {
    DEFAULT_TIMESTAMP_HEADER.to_string()
}

fn linear_signature_header() -> String {
    DEFAULT_LINEAR_SIGNATURE_HEADER.to_string()
}

/// Why a webhook was refused, said to its sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    MissingCredentials,
    BadToken,
    BadTimestamp,
    StaleTimestamp,
    BadSignature,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingCredentials => "missing credentials",
            Self::BadToken => "bad token",
            Self::BadTimestamp => "bad timestamp",
            Self::StaleTimestamp => "timestamp outside the allowed clock skew",
            Self::BadSignature => "bad signature",
        }
    }
}

impl Channel {
    pub fn secret_name(&self) -> &str {
        match self {
            Self::Bearer { secret, .. }
            | Self::Hmac { secret, .. }
            | Self::Linear { secret, .. } => secret,
        }
    }

    /// Checks a request against `secret`, the value of [`Self::secret_name`], which must not be
    /// empty. `header` looks a request header up by name, ignoring case.
    pub fn verify(
        &self,
        secret: &str,
        header: impl Fn(&str) -> Option<String>,
        body: &[u8],
        now: i64,
    ) -> Result<(), Refusal> {
        debug_assert!(!secret.is_empty());
        match self {
            Self::Bearer { header: name, .. } => {
                let value = header(name).ok_or(Refusal::MissingCredentials)?;
                let token = if name.eq_ignore_ascii_case("authorization") {
                    bearer(&value).ok_or(Refusal::MissingCredentials)?
                } else {
                    value.trim()
                };
                if same_secret(token, secret) {
                    Ok(())
                } else {
                    Err(Refusal::BadToken)
                }
            }
            Self::Hmac {
                signature_header,
                timestamp_header,
                ..
            } => {
                let timestamp = header(timestamp_header).ok_or(Refusal::MissingCredentials)?;
                let signature = header(signature_header).ok_or(Refusal::MissingCredentials)?;
                let timestamp = timestamp.trim();
                if timestamp.is_empty()
                    || timestamp.len() > 12
                    || !timestamp.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(Refusal::BadTimestamp);
                }
                let seconds: i64 = timestamp.parse().map_err(|_| Refusal::BadTimestamp)?;
                if (now - seconds).abs() > MAX_SKEW {
                    return Err(Refusal::StaleTimestamp);
                }
                let signature = signature.trim();
                let hex = signature.split_once('=').map_or(signature, |(_, hex)| hex);
                let expected = decode_hex(hex).ok_or(Refusal::BadSignature)?;
                let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
                    .expect("HMAC takes a key of any length");
                mac.update(timestamp.as_bytes());
                mac.update(b".");
                mac.update(body);
                mac.verify_slice(&expected)
                    .map_err(|_| Refusal::BadSignature)
            }
            Self::Linear {
                signature_header, ..
            } => {
                let signature = header(signature_header).ok_or(Refusal::MissingCredentials)?;
                let signature = signature.trim();
                let hex = signature.split_once('=').map_or(signature, |(_, hex)| hex);
                let expected = decode_hex(hex).ok_or(Refusal::BadSignature)?;
                let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
                    .expect("HMAC takes a key of any length");
                mac.update(body);
                mac.verify_slice(&expected)
                    .map_err(|_| Refusal::BadSignature)?;

                #[derive(Deserialize)]
                struct Envelope {
                    #[serde(rename = "webhookTimestamp")]
                    webhook_timestamp: i64,
                }
                let envelope: Envelope =
                    serde_json::from_slice(body).map_err(|_| Refusal::BadTimestamp)?;
                if envelope.webhook_timestamp <= 0 {
                    return Err(Refusal::BadTimestamp);
                }
                if (now.saturating_mul(1000) - envelope.webhook_timestamp).abs() > MAX_SKEW * 1000 {
                    return Err(Refusal::StaleTimestamp);
                }
                Ok(())
            }
        }
    }
}

/// The token of an `Authorization: Bearer <token>` value.
pub fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Compares in constant time, also for values of different lengths.
pub fn same_secret(given: &str, secret: &str) -> bool {
    let given = Sha256::digest(given.as_bytes());
    let secret = Sha256::digest(secret.as_bytes());
    given.ct_eq(&secret).into()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if hex.len() != 64 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// The hex signature [`Channel::Hmac`] expects, for senders and tests.
pub fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The hex signature [`Channel::Linear`] expects over the raw body, for senders and tests.
pub fn sign_linear(secret: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(body);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn headers<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.to_string())
        }
    }

    fn channels() -> Channels {
        Channels::parse(
            r#"{
                "ci": { "verify": "bearer", "secret": "CI_TOKEN" },
                "forge": { "verify": "bearer", "secret": "FORGE_TOKEN", "header": "X-Forge-Token" },
                "deploys": { "verify": "hmac", "secret": "DEPLOY_KEY" },
                "alerts": { "verify": "hmac", "secret": "ALERT_KEY",
                            "signature_header": "X-Sig", "timestamp_header": "X-Time" },
                "linear": { "verify": "linear", "secret": "LINEAR_WEBHOOK_SIGNING_KEY" }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn channels_parse_with_default_headers() {
        let channels = channels();
        assert_eq!(
            channels.get("ci"),
            Some(&Channel::Bearer {
                secret: "CI_TOKEN".into(),
                header: "Authorization".into()
            })
        );
        assert_eq!(
            channels.get("deploys"),
            Some(&Channel::Hmac {
                secret: "DEPLOY_KEY".into(),
                signature_header: DEFAULT_SIGNATURE_HEADER.into(),
                timestamp_header: DEFAULT_TIMESTAMP_HEADER.into(),
            })
        );
        assert_eq!(channels.get("alerts").unwrap().secret_name(), "ALERT_KEY");
        assert_eq!(
            channels.get("linear"),
            Some(&Channel::Linear {
                secret: "LINEAR_WEBHOOK_SIGNING_KEY".into(),
                signature_header: DEFAULT_LINEAR_SIGNATURE_HEADER.into(),
            })
        );
        assert_eq!(channels.get("nope"), None);
    }

    #[test]
    fn channels_refuse_bad_names_and_shapes() {
        for json in [
            r#"{"a b": {"verify": "bearer", "secret": "S"}}"#,
            r#"{"": {"verify": "bearer", "secret": "S"}}"#,
            r#"{"a": {"verify": "none"}}"#,
            r#"{"a": {"verify": "bearer"}}"#,
            r#"{"a": {"verify": "bearer", "secret": "S", "token": "inline"}}"#,
            r#"["a"]"#,
        ] {
            assert!(Channels::parse(json).is_err(), "{json}");
        }
    }

    #[test]
    fn an_unset_or_invalid_binding_is_an_error_not_an_empty_map() {
        assert!(Binding::Unset.channels().is_err());
        assert!(Binding::Json("{".into()).channels().is_err());
        assert!(
            Binding::Object(Err("missing field `secret`".into()))
                .channels()
                .is_err()
        );
        let bad_name = Channels::parse(r#"{"a": {"verify": "bearer", "secret": "S"}}"#).map(
            |Channels(map)| Channels(map.into_values().map(|c| ("a b".to_string(), c)).collect()),
        );
        assert!(Binding::Object(bad_name).channels().is_err());
        let empty = Binding::Json("{}".into()).channels().unwrap();
        assert_eq!(empty.get("ci"), None);
        let ok = Binding::Object(Channels::parse(
            r#"{"ci": {"verify": "bearer", "secret": "S"}}"#,
        ))
        .channels()
        .unwrap();
        assert_eq!(ok.get("ci").unwrap().secret_name(), "S");
    }

    #[test]
    fn bearer_checks_the_authorization_token() {
        let ci = channels().get("ci").unwrap().clone();
        let check = |pairs: &[(&str, &str)]| ci.verify("s3cret", headers(pairs), b"{}", NOW);
        assert_eq!(check(&[("authorization", "Bearer s3cret")]), Ok(()));
        assert_eq!(check(&[("Authorization", "bearer  s3cret ")]), Ok(()));
        assert_eq!(
            check(&[("Authorization", "Bearer wrong")]),
            Err(Refusal::BadToken)
        );
        assert_eq!(
            check(&[("Authorization", "Bearer s3cre")]),
            Err(Refusal::BadToken)
        );
        assert_eq!(
            check(&[("Authorization", "s3cret")]),
            Err(Refusal::MissingCredentials)
        );
        assert_eq!(
            check(&[("Authorization", "Bearer ")]),
            Err(Refusal::MissingCredentials)
        );
        assert_eq!(check(&[]), Err(Refusal::MissingCredentials));
    }

    #[test]
    fn bearer_in_another_header_is_the_whole_value() {
        let forge = channels().get("forge").unwrap().clone();
        let check = |pairs: &[(&str, &str)]| forge.verify("s3cret", headers(pairs), b"", NOW);
        assert_eq!(check(&[("x-forge-token", "s3cret")]), Ok(()));
        assert_eq!(
            check(&[("X-Forge-Token", "Bearer s3cret")]),
            Err(Refusal::BadToken)
        );
        assert_eq!(
            check(&[("Authorization", "Bearer s3cret")]),
            Err(Refusal::MissingCredentials)
        );
    }

    #[test]
    fn hmac_checks_timestamp_and_body() {
        let deploys = channels().get("deploys").unwrap().clone();
        let body = br#"{"deploy":"failed"}"#;
        let time = NOW.to_string();
        let signature = sign("key", &time, body);
        let check = |time: &str, signature: &str, body: &[u8]| {
            deploys.verify(
                "key",
                headers(&[
                    ("x-webhook-timestamp", time),
                    ("x-webhook-signature", signature),
                ]),
                body,
                NOW,
            )
        };
        assert_eq!(check(&time, &signature, body), Ok(()));
        assert_eq!(check(&time, &signature.to_uppercase(), body), Ok(()));
        assert_eq!(check(&time, &format!("v1={signature}"), body), Ok(()));
        assert_eq!(check(&time, &format!("sha256={signature}"), body), Ok(()));
        assert_eq!(
            check(&time, &signature, b"{\"deploy\":\"fixed\"}"),
            Err(Refusal::BadSignature)
        );
        assert_eq!(
            check(&time, &signature[..62], body),
            Err(Refusal::BadSignature)
        );
        assert_eq!(check(&time, "zz", body), Err(Refusal::BadSignature));
        let other = (NOW + 1).to_string();
        assert_eq!(check(&other, &signature, body), Err(Refusal::BadSignature));
        assert_eq!(
            deploys.verify(
                "other key",
                headers(&[
                    ("X-Webhook-Timestamp", &time),
                    ("X-Webhook-Signature", &signature)
                ]),
                body,
                NOW
            ),
            Err(Refusal::BadSignature)
        );
    }

    #[test]
    fn hmac_allows_five_minutes_of_skew() {
        let alerts = channels().get("alerts").unwrap().clone();
        let check = |seconds: i64| {
            let time = seconds.to_string();
            let signature = sign("key", &time, b"x");
            alerts.verify(
                "key",
                headers(&[("X-Time", &time), ("X-Sig", &signature)]),
                b"x",
                NOW,
            )
        };
        assert_eq!(check(NOW - MAX_SKEW), Ok(()));
        assert_eq!(check(NOW + MAX_SKEW), Ok(()));
        assert_eq!(check(NOW - MAX_SKEW - 1), Err(Refusal::StaleTimestamp));
        assert_eq!(check(NOW + MAX_SKEW + 1), Err(Refusal::StaleTimestamp));
    }

    #[test]
    fn hmac_refuses_malformed_or_missing_headers() {
        let deploys = channels().get("deploys").unwrap().clone();
        let signature = sign("key", &NOW.to_string(), b"");
        for time in ["", "-1", "1e9", "1800000000.5", "9999999999999"] {
            assert_eq!(
                deploys.verify(
                    "key",
                    headers(&[
                        ("X-Webhook-Timestamp", time),
                        ("X-Webhook-Signature", &signature)
                    ]),
                    b"",
                    NOW
                ),
                Err(Refusal::BadTimestamp),
                "{time:?}"
            );
        }
        assert_eq!(
            deploys.verify(
                "key",
                headers(&[("X-Webhook-Signature", &signature)]),
                b"",
                NOW
            ),
            Err(Refusal::MissingCredentials)
        );
        assert_eq!(
            deploys.verify(
                "key",
                headers(&[("X-Webhook-Timestamp", &NOW.to_string())]),
                b"",
                NOW
            ),
            Err(Refusal::MissingCredentials)
        );
    }

    #[test]
    fn same_secret_compares_whole_values() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abcd"));
        assert!(!same_secret("", "abc"));
    }

    #[test]
    fn linear_checks_raw_body_signature_and_webhook_timestamp() {
        let linear = channels().get("linear").unwrap().clone();
        let payload = |ms: i64| {
            format!(r#"{{"action":"update","type":"Issue","webhookTimestamp":{ms}}}"#).into_bytes()
        };
        let now_ms = NOW * 1000;
        let body = payload(now_ms);
        let sig = sign_linear("lin-secret", &body);
        let check = |pairs: &[(&str, &str)], body: &[u8]| {
            linear.verify("lin-secret", headers(pairs), body, NOW)
        };
        assert_eq!(check(&[("linear-signature", &sig)], &body), Ok(()));
        assert_eq!(
            check(&[("Linear-Signature", &sig.to_uppercase())], &body),
            Ok(())
        );
        assert_eq!(check(&[], &body), Err(Refusal::MissingCredentials));
        assert_eq!(
            check(&[("Linear-Signature", "zz")], &body),
            Err(Refusal::BadSignature)
        );
        assert_eq!(
            linear.verify("wrong", headers(&[("Linear-Signature", &sig)]), &body, NOW),
            Err(Refusal::BadSignature)
        );

        let edge_ok = payload(now_ms - MAX_SKEW * 1000);
        let edge_sig = sign_linear("lin-secret", &edge_ok);
        assert_eq!(check(&[("Linear-Signature", &edge_sig)], &edge_ok), Ok(()));

        let stale = payload(now_ms - MAX_SKEW * 1000 - 1);
        let stale_sig = sign_linear("lin-secret", &stale);
        assert_eq!(
            check(&[("Linear-Signature", &stale_sig)], &stale),
            Err(Refusal::StaleTimestamp)
        );

        for bad_body in [
            b"{}".as_slice(),
            br#"{"webhookTimestamp":"nope"}"#.as_slice(),
            br#"{"webhookTimestamp":0}"#.as_slice(),
            b"not json".as_slice(),
        ] {
            let bad_sig = sign_linear("lin-secret", bad_body);
            assert_eq!(
                check(&[("Linear-Signature", &bad_sig)], bad_body),
                Err(Refusal::BadTimestamp)
            );
        }
    }
}
