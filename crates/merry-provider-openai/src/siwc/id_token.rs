//! Strict OIDC ID token RS256 JWKS verification using `aws-lc-rs`.

use super::SiwcError;
use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Deserializer, de};
use std::time::{SystemTime, UNIX_EPOCH};

const CLOCK_SKEW_SECS: u64 = 60;
const MIN_RSA_MODULUS_BITS: usize = 2048;
const MAX_RSA_MODULUS_BITS: usize = 8192;

/// Parsed JWKS document returned by `jwks_uri`.
#[derive(Debug, Clone, Deserialize)]
pub struct JwksDocument {
    pub keys: Vec<JwkKey>,
}

/// Individual JWK entry in a [`JwksDocument`].
#[derive(Debug, Clone, Deserialize)]
pub struct JwkKey {
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(rename = "use", default)]
    pub key_use: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
}

/// Verified OIDC identity claims extracted from an RS256 `id_token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedIdTokenClaims {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

#[derive(Deserialize)]
struct JwtPayload {
    iss: String,
    sub: String,
    #[serde(deserialize_with = "deserialize_audience")]
    aud: Vec<String>,
    #[serde(default)]
    azp: Option<String>,
    exp: u64,
    #[serde(default)]
    nbf: Option<u64>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn deserialize_audience<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Audience {
        Single(String),
        Multiple(Vec<String>),
    }

    match Audience::deserialize(deserializer)? {
        Audience::Single(single) => Ok(vec![single]),
        Audience::Multiple(values) => {
            if values.is_empty() {
                return Err(de::Error::custom("aud array must not be empty"));
            }
            Ok(values)
        }
    }
}

/// Verifies an OIDC `id_token` using RS256 against `jwks` at the current system time.
pub fn verify_id_token(
    id_token: &str,
    jwks: &JwksDocument,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
) -> Result<VerifiedIdTokenClaims, SiwcError> {
    verify_id_token_at(
        id_token,
        jwks,
        expected_issuer,
        expected_client_id,
        expected_nonce,
        current_unix_secs()?,
    )
}

pub(crate) fn verify_id_token_at(
    id_token: &str,
    jwks: &JwksDocument,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
    now_unix_secs: u64,
) -> Result<VerifiedIdTokenClaims, SiwcError> {
    if id_token
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT must not contain whitespace or control characters".to_owned(),
        });
    }
    let mut parts = id_token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT must have exactly three dot-separated segments".to_owned(),
        });
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT segments must not be empty".to_owned(),
        });
    }

    let header_bytes =
        URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|_| SiwcError::InvalidIdToken {
                reason: "JWT header is not valid base64url".to_owned(),
            })?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| SiwcError::InvalidIdToken {
            reason: "JWT header is not valid JSON".to_owned(),
        })?;
    if header.alg != "RS256" {
        return Err(SiwcError::InvalidIdToken {
            reason: "unsupported JWT alg (expected RS256)".to_owned(),
        });
    }

    let jwk = select_rsa_key(jwks, header.kid.as_deref())?;
    let (n_bytes, e_bytes) = decode_rsa_components(jwk)?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| SiwcError::InvalidIdToken {
            reason: "JWT signature is not valid base64url".to_owned(),
        })?;

    let signing_input = format!("{header_b64}.{payload_b64}");
    let key = RsaPublicKeyComponents {
        n: n_bytes.as_slice(),
        e: e_bytes.as_slice(),
    };
    key.verify(
        &RSA_PKCS1_2048_8192_SHA256,
        signing_input.as_bytes(),
        &sig_bytes,
    )
    .map_err(|_| SiwcError::InvalidIdToken {
        reason: "RS256 signature verification failed".to_owned(),
    })?;

    let payload_bytes =
        URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| SiwcError::InvalidIdToken {
                reason: "JWT payload is not valid base64url".to_owned(),
            })?;
    let payload: JwtPayload =
        serde_json::from_slice(&payload_bytes).map_err(|_| SiwcError::InvalidIdToken {
            reason: "JWT payload is missing required OIDC claims".to_owned(),
        })?;

    validate_claims(
        payload,
        expected_issuer,
        expected_client_id,
        expected_nonce,
        now_unix_secs,
    )
}

fn select_rsa_key<'a>(jwks: &'a JwksDocument, kid: Option<&str>) -> Result<&'a JwkKey, SiwcError> {
    let candidates = jwks
        .keys
        .iter()
        .filter(|key| {
            key.kty == "RSA"
                && key.key_use.as_deref().is_none_or(|value| value == "sig")
                && key.alg.as_deref().is_none_or(|value| value == "RS256")
        })
        .collect::<Vec<_>>();

    match kid {
        Some(expected_kid) => {
            let matches = candidates
                .into_iter()
                .filter(|key| key.kid.as_deref() == Some(expected_kid))
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [single] => Ok(*single),
                [] => Err(SiwcError::InvalidIdToken {
                    reason: "JWKS does not contain a matching RSA key for kid".to_owned(),
                }),
                _ => Err(SiwcError::InvalidIdToken {
                    reason: "JWKS contains ambiguous RSA keys for kid".to_owned(),
                }),
            }
        }
        None => match candidates.as_slice() {
            [single] => Ok(*single),
            [] => Err(SiwcError::InvalidIdToken {
                reason: "JWKS does not contain a usable RSA signing key".to_owned(),
            }),
            _ => Err(SiwcError::InvalidIdToken {
                reason: "JWT omits kid and JWKS contains multiple RSA signing keys".to_owned(),
            }),
        },
    }
}

fn decode_rsa_components(jwk: &JwkKey) -> Result<(Vec<u8>, Vec<u8>), SiwcError> {
    let n_b64 = jwk.n.as_deref().ok_or_else(|| SiwcError::InvalidIdToken {
        reason: "matching RSA JWK is missing modulus `n`".to_owned(),
    })?;
    let e_b64 = jwk.e.as_deref().ok_or_else(|| SiwcError::InvalidIdToken {
        reason: "matching RSA JWK is missing exponent `e`".to_owned(),
    })?;

    let n = decode_big_endian_unsigned("n", n_b64)?;
    let e = decode_big_endian_unsigned("e", e_b64)?;

    let modulus_bits = (n.len() - 1) * 8 + (8 - n[0].leading_zeros() as usize);
    if !(MIN_RSA_MODULUS_BITS..=MAX_RSA_MODULUS_BITS).contains(&modulus_bits) {
        return Err(SiwcError::InvalidIdToken {
            reason: format!(
                "RSA modulus length {modulus_bits} bits is outside {MIN_RSA_MODULUS_BITS}..={MAX_RSA_MODULUS_BITS}"
            ),
        });
    }

    let Some(&last_e) = e.last() else {
        return Err(SiwcError::InvalidIdToken {
            reason: "RSA public exponent must be non-empty".to_owned(),
        });
    };
    if last_e & 1 == 0 || (e.len() == 1 && e[0] < 3) {
        return Err(SiwcError::InvalidIdToken {
            reason: "RSA public exponent must be an odd integer >= 3".to_owned(),
        });
    }

    Ok((n, e))
}

fn decode_big_endian_unsigned(label: &str, encoded: &str) -> Result<Vec<u8>, SiwcError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| SiwcError::InvalidIdToken {
            reason: format!("JWK parameter `{label}` is not valid base64url"),
        })?;
    if bytes.is_empty() || bytes[0] == 0 {
        return Err(SiwcError::InvalidIdToken {
            reason: format!("JWK parameter `{label}` must be non-empty without leading zero bytes"),
        });
    }
    Ok(bytes)
}

fn validate_claims(
    payload: JwtPayload,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: Option<&str>,
    now_unix_secs: u64,
) -> Result<VerifiedIdTokenClaims, SiwcError> {
    if payload.iss != expected_issuer {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT issuer does not match configured issuer".to_owned(),
        });
    }
    if !payload.aud.iter().any(|aud| aud == expected_client_id) {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT audience does not contain expected client_id".to_owned(),
        });
    }
    if let Some(azp) = payload.azp.as_deref()
        && azp != expected_client_id
    {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT azp does not match expected client_id".to_owned(),
        });
    }
    if payload.aud.len() > 1 && payload.azp.is_none() {
        return Err(SiwcError::InvalidIdToken {
            reason: "multi-audience JWT requires azp matching client_id".to_owned(),
        });
    }
    if now_unix_secs > payload.exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT is expired".to_owned(),
        });
    }
    if let Some(nbf) = payload.nbf
        && nbf > now_unix_secs.saturating_add(CLOCK_SKEW_SECS)
    {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT is not valid yet (nbf in future)".to_owned(),
        });
    }
    if let Some(expected_nonce) = expected_nonce
        && payload.nonce.as_deref() != Some(expected_nonce)
    {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT nonce mismatch".to_owned(),
        });
    }
    if payload.sub.trim().is_empty() || payload.sub.chars().any(char::is_control) {
        return Err(SiwcError::InvalidIdToken {
            reason: "JWT subject (`sub`) is missing or contains control characters".to_owned(),
        });
    }
    let email = payload
        .email
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control));
    let name = payload
        .name
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control));

    Ok(VerifiedIdTokenClaims {
        issuer: payload.iss,
        subject: payload.sub,
        email,
        name,
    })
}

pub(crate) fn current_unix_secs() -> Result<u64, SiwcError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| SiwcError::Transient {
            message: "system clock precedes UNIX epoch".to_owned(),
        })
}
