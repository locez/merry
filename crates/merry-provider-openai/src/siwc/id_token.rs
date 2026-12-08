//! Strict OIDC ID token RS256 JWKS verification using `aws-lc-rs`.

use super::SiwcError;
use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Deserializer, de};
use std::time::{SystemTime, UNIX_EPOCH};

const CLOCK_SKEW_SECS: u64 = 60;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JwksDocument {
    pub keys: Vec<JwkKey>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct JwkKey {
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

fn err(msg: impl Into<String>) -> SiwcError {
    SiwcError::InvalidIdToken(msg.into())
}

fn deserialize_audience<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Aud {
        One(String),
        Many(Vec<String>),
    }
    match Aud::deserialize(d)? {
        Aud::One(s) => Ok(vec![s]),
        Aud::Many(v) if !v.is_empty() => Ok(v),
        Aud::Many(_) => Err(de::Error::custom("aud array must not be empty")),
    }
}

pub(crate) fn verify_id_token(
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
    now: u64,
) -> Result<VerifiedIdTokenClaims, SiwcError> {
    if id_token
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(err("JWT contains whitespace or control characters"));
    }
    let mut parts = id_token.split('.');
    let (Some(h_b64), Some(p_b64), Some(s_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(err("JWT must have three dot-separated segments"));
    };
    if h_b64.is_empty() || p_b64.is_empty() || s_b64.is_empty() {
        return Err(err("JWT segments must not be empty"));
    }
    let hdr_bytes = URL_SAFE_NO_PAD
        .decode(h_b64)
        .map_err(|_| err("invalid JWT header base64url"))?;
    let hdr: JwtHeader =
        serde_json::from_slice(&hdr_bytes).map_err(|_| err("invalid JWT header JSON"))?;
    if hdr.alg != "RS256" {
        return Err(err("unsupported JWT alg (expected RS256)"));
    }

    let matches: Vec<&JwkKey> = jwks
        .keys
        .iter()
        .filter(|k| {
            k.kty == "RSA"
                && k.key_use.as_deref().is_none_or(|v| v == "sig")
                && k.alg.as_deref().is_none_or(|v| v == "RS256")
                && hdr
                    .kid
                    .as_deref()
                    .is_none_or(|kid| k.kid.as_deref() == Some(kid))
        })
        .collect();
    let [jwk] = matches.as_slice() else {
        return Err(err(
            "JWKS must contain exactly one matching RSA signing key",
        ));
    };
    let decode_uint = |raw: Option<&str>| -> Result<Vec<u8>, SiwcError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(raw.ok_or_else(|| err("JWK missing n/e"))?)
            .map_err(|_| err("invalid JWK base64url"))?;
        if bytes.is_empty() || bytes[0] == 0 {
            return Err(err("invalid JWK integer encoding"));
        }
        Ok(bytes)
    };
    let (n, e) = (
        decode_uint(jwk.n.as_deref())?,
        decode_uint(jwk.e.as_deref())?,
    );
    let bits = (n.len() - 1) * 8 + (8 - n[0].leading_zeros() as usize);
    if !(2048..=8192).contains(&bits)
        || e.last().is_none_or(|&b| b & 1 == 0)
        || (e.len() == 1 && e[0] < 3)
    {
        return Err(err("invalid RSA public key parameters"));
    }

    let sig = URL_SAFE_NO_PAD
        .decode(s_b64)
        .map_err(|_| err("invalid JWT signature base64url"))?;
    RsaPublicKeyComponents {
        n: n.as_slice(),
        e: e.as_slice(),
    }
    .verify(
        &RSA_PKCS1_2048_8192_SHA256,
        format!("{h_b64}.{p_b64}").as_bytes(),
        &sig,
    )
    .map_err(|_| err("RS256 signature verification failed"))?;

    let pay_bytes = URL_SAFE_NO_PAD
        .decode(p_b64)
        .map_err(|_| err("invalid JWT payload base64url"))?;
    let pay: JwtPayload = serde_json::from_slice(&pay_bytes)
        .map_err(|_| err("JWT payload missing required OIDC claims"))?;
    if pay.iss != expected_issuer
        || !pay.aud.iter().any(|a| a == expected_client_id)
        || pay.azp.as_deref().is_some_and(|a| a != expected_client_id)
        || (pay.aud.len() > 1 && pay.azp.is_none())
        || now > pay.exp.saturating_add(CLOCK_SKEW_SECS)
        || pay
            .nbf
            .is_some_and(|nbf| nbf > now.saturating_add(CLOCK_SKEW_SECS))
        || expected_nonce.is_some_and(|n| pay.nonce.as_deref() != Some(n))
        || pay.sub.trim().is_empty()
        || pay.sub.chars().any(char::is_control)
    {
        return Err(err("JWT claims validation failed"));
    }
    let clean = |opt: Option<String>| {
        opt.map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
    };
    Ok(VerifiedIdTokenClaims {
        issuer: pay.iss,
        subject: pay.sub,
        email: clean(pay.email),
        name: clean(pay.name),
    })
}

pub(crate) fn current_unix_secs() -> Result<u64, SiwcError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| SiwcError::Transient("system clock precedes UNIX epoch".to_owned()))
}
