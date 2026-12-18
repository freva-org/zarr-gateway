//! Signed links: a URL that grants read access to one file until it expires.
//!
//! A link is `<payload>.<signature>`, both base64url without padding. The
//! payload is a small JSON object with the file's canonical path, when the
//! link was made and when it expires; the signature is HMAC-SHA256 over the
//! encoded payload with the gateway's link key. Nothing is stored on the
//! server, so any instance with the same key can check a link, and links
//! survive restarts. The price: a single link cannot be revoked before it
//! expires. Rotating the key revokes all of them at once.
//!
//! Two versions. v1 (local mode) names only the file. v2 (service mode)
//! also names the caller that made the link and, where the caller works
//! for users, the user it was made for, so a link can be traced. Each
//! version is signed under a domain of its own, so a v1 signature can
//! never pass for a v2 link or the other way round.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Signing keys shorter than this are refused.
pub const MIN_KEY_BYTES: usize = 32;

/// Prepended to every signed payload, so a signature cannot be reused for
/// another purpose (or another link version) should the key ever sign
/// something else.
const DOMAIN_V1: &[u8] = b"zarr-gateway/link/v1\0";
const DOMAIN_V2: &[u8] = b"zarr-gateway/link/v2\0";

fn domain(version: u8) -> Option<&'static [u8]> {
    match version {
        1 => Some(DOMAIN_V1),
        2 => Some(DOMAIN_V2),
        _ => None,
    }
}

/// How long something stays valid: a number of days, or forever.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Expiry {
    Days(f64),
    Never,
}

impl Expiry {
    /// From days as written in the config or on the command line: `-1`
    /// means never, anything else must be positive.
    pub fn from_days(days: f64) -> Result<Self, String> {
        if days == -1.0 {
            Ok(Self::Never)
        } else if days.is_finite() && days > 0.0 {
            Ok(Self::Days(days))
        } else {
            Err(format!(
                "expiry must be a positive number of days, or -1 for never (got {days})"
            ))
        }
    }

    pub fn as_days(self) -> f64 {
        match self {
            Self::Days(d) => d,
            Self::Never => -1.0,
        }
    }

    pub fn seconds(self) -> Option<u64> {
        match self {
            Self::Days(d) => Some((d * 86_400.0).round().max(1.0) as u64),
            Self::Never => None,
        }
    }

    /// Whether a link valid for `self` stays within `max`.
    pub fn within(self, max: Expiry) -> bool {
        match (self, max) {
            (_, Self::Never) => true,
            (Self::Never, Self::Days(_)) => false,
            (Self::Days(d), Self::Days(m)) => d <= m,
        }
    }
}

impl std::fmt::Display for Expiry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Days(d) => write!(f, "{d} d"),
            Self::Never => f.write_str("never"),
        }
    }
}

/// What a link says. Field names are short because they end up in URLs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Claims {
    /// Format version.
    pub v: u8,
    /// Canonical path of the file.
    pub p: String,
    /// Created, seconds since the Unix epoch.
    pub c: u64,
    /// Expires, seconds since the Unix epoch; absent for links that never expire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e: Option<u64>,
    /// v2: the caller that made the link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<String>,
    /// v2: the user the link was made for, if the caller names users.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub u: Option<String>,
    /// v2: a shared link (checked against the caller's shared lifetimes).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub s: bool,
}

impl Claims {
    pub fn new(path: &Path, now: u64, expiry: Expiry) -> Self {
        Self {
            v: 1,
            p: path.to_string_lossy().into_owned(),
            c: now,
            e: expiry.seconds().map(|s| now.saturating_add(s)),
            k: None,
            u: None,
            s: false,
        }
    }

    /// The v2 link a caller makes, for `user` if it names one.
    pub fn for_caller(mut self, caller: &str, user: Option<&str>, shared: bool) -> Self {
        self.v = 2;
        self.k = Some(caller.to_string());
        self.u = user.map(str::to_string);
        self.s = shared;
        self
    }

    /// Whether the fields fit the version: v1 names no caller or user, v2
    /// always names its caller.
    fn consistent(&self) -> bool {
        match self.v {
            1 => self.k.is_none() && self.u.is_none() && !self.s,
            2 => self.k.is_some(),
            _ => false,
        }
    }

    pub fn expired(&self, now: u64) -> bool {
        self.e.is_some_and(|e| now >= e)
    }

    /// Whether the link's lifetime is allowed by `max`. Checked on every
    /// request, so lowering `max_expiry` in the config also cuts off links
    /// that were made under a more generous setting.
    pub fn lifetime_within(&self, max: Expiry) -> bool {
        match (self.e, max) {
            (_, Expiry::Never) => true,
            (None, Expiry::Days(_)) => false,
            (Some(e), Expiry::Days(m)) => {
                e.saturating_sub(self.c) <= (m * 86_400.0).round() as u64 + 1
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum LinkError {
    Malformed,
    BadSignature,
}

pub struct LinkKey(Vec<u8>);

impl LinkKey {
    pub fn new(key: Vec<u8>) -> Result<Self, String> {
        if key.len() < MIN_KEY_BYTES {
            return Err(format!(
                "the link key must be at least {MIN_KEY_BYTES} bytes long (got {})",
                key.len()
            ));
        }
        Ok(Self(key))
    }

    fn mac(&self, domain: &[u8], payload: &str) -> Hmac<Sha256> {
        let mut mac =
            <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(domain);
        mac.update(payload.as_bytes());
        mac
    }

    /// Sign under the domain of the claims' version.
    ///
    /// # Panics
    /// On claims that don't fit their version, a programming error.
    pub fn sign(&self, claims: &Claims) -> String {
        assert!(claims.consistent(), "inconsistent link claims");
        let domain = domain(claims.v).expect("consistent claims have a known version");
        self.sign_raw(domain, claims)
    }

    fn sign_raw(&self, domain: &[u8], claims: &Claims) -> String {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).expect("claims serialise"));
        let signature = URL_SAFE_NO_PAD.encode(self.mac(domain, &payload).finalize().into_bytes());
        format!("{payload}.{signature}")
    }

    /// Check the signature (in constant time) and decode the claims. Expiry
    /// and the file itself are checked by the caller.
    ///
    /// The version is read from the payload before the signature is
    /// checked, only to pick the domain the signature must be valid under;
    /// a payload claiming another version than it was signed for fails.
    pub fn verify(&self, link: &str) -> Result<Claims, LinkError> {
        #[derive(Deserialize)]
        struct Version {
            v: u8,
        }
        let (payload, signature) = link.split_once('.').ok_or(LinkError::Malformed)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| LinkError::Malformed)?;
        let json = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| LinkError::Malformed)?;
        let version: Version = serde_json::from_slice(&json).map_err(|_| LinkError::Malformed)?;
        let domain = domain(version.v).ok_or(LinkError::Malformed)?;
        self.mac(domain, payload)
            .verify_slice(&signature)
            .map_err(|_| LinkError::BadSignature)?;
        let claims: Claims = serde_json::from_slice(&json).map_err(|_| LinkError::Malformed)?;
        if !claims.consistent() {
            return Err(LinkError::Malformed);
        }
        Ok(claims)
    }
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> LinkKey {
        LinkKey::new(b"0123456789abcdef0123456789abcdef".to_vec()).unwrap()
    }

    #[test]
    fn v2_links_carry_caller_and_user() {
        let claims = Claims::new(Path::new("/work/x.nc"), 1000, Expiry::Days(1.0)).for_caller(
            "freva-ces",
            Some("k204230"),
            false,
        );
        assert_eq!((claims.v, claims.k.as_deref()), (2, Some("freva-ces")));
        let link = key().sign(&claims);
        assert_eq!(key().verify(&link).unwrap(), claims);
        let anonymous = Claims::new(Path::new("/work/x.nc"), 1000, Expiry::Never).for_caller(
            "waterpark",
            None,
            true,
        );
        assert_eq!(key().verify(&key().sign(&anonymous)).unwrap(), anonymous);
    }

    #[test]
    fn signatures_do_not_cross_versions() {
        let v2 = Claims::new(Path::new("/work/x.nc"), 1000, Expiry::Days(1.0)).for_caller(
            "freva-ces",
            Some("k204230"),
            false,
        );
        // v2 claims signed under the v1 domain: refused as v2.
        let forged = key().sign_raw(DOMAIN_V1, &v2);
        assert_eq!(key().verify(&forged), Err(LinkError::BadSignature));
        // v1 claims signed under the v2 domain: refused as v1.
        let v1 = Claims::new(Path::new("/work/x.nc"), 1000, Expiry::Days(1.0));
        let forged = key().sign_raw(DOMAIN_V2, &v1);
        assert_eq!(key().verify(&forged), Err(LinkError::BadSignature));
        // A v1 link naming a user, or a v2 one without its caller, is not a
        // link this gateway makes, even correctly signed.
        let mut odd = v1.clone();
        odd.u = Some("k204230".into());
        assert_eq!(
            key().verify(&key().sign_raw(DOMAIN_V1, &odd)),
            Err(LinkError::Malformed)
        );
        let mut odd = v1.clone();
        odd.s = true;
        assert_eq!(
            key().verify(&key().sign_raw(DOMAIN_V1, &odd)),
            Err(LinkError::Malformed)
        );
        let mut odd = v2.clone();
        odd.k = None;
        assert_eq!(
            key().verify(&key().sign_raw(DOMAIN_V2, &odd)),
            Err(LinkError::Malformed)
        );
        let mut unknown = v2;
        unknown.v = 3;
        assert_eq!(
            key().verify(&key().sign_raw(DOMAIN_V2, &unknown)),
            Err(LinkError::Malformed)
        );
    }

    #[test]
    fn round_trip_and_tampering() {
        let claims = Claims::new(Path::new("/work/x.nc"), 1000, Expiry::Days(1.0));
        assert_eq!(claims.e, Some(1000 + 86_400));
        let link = key().sign(&claims);
        assert_eq!(key().verify(&link).unwrap(), claims);

        let (payload, sig) = link.split_once('.').unwrap();
        let other = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Claims::new(Path::new("/etc/x.nc"), 1000, Expiry::Never)).unwrap(),
        );
        assert_eq!(
            key().verify(&format!("{other}.{sig}")),
            Err(LinkError::BadSignature)
        );
        assert_eq!(key().verify(payload), Err(LinkError::Malformed));
        let wrong = LinkKey::new(vec![7; 32]).unwrap();
        assert_eq!(wrong.verify(&link), Err(LinkError::BadSignature));
    }

    #[test]
    fn expiry() {
        assert_eq!(Expiry::from_days(-1.0), Ok(Expiry::Never));
        assert_eq!(Expiry::from_days(0.5), Ok(Expiry::Days(0.5)));
        assert!(Expiry::from_days(0.0).is_err());
        assert!(Expiry::from_days(-2.0).is_err());
        assert!(Expiry::Days(3.0).within(Expiry::Days(7.0)));
        assert!(!Expiry::Never.within(Expiry::Days(7.0)));
        assert!(Expiry::Never.within(Expiry::Never));

        let never = Claims::new(Path::new("/a"), 10, Expiry::Never);
        assert!(!never.expired(u64::MAX));
        assert!(never.lifetime_within(Expiry::Never));
        assert!(!never.lifetime_within(Expiry::Days(30.0)));
        let week = Claims::new(Path::new("/a"), 10, Expiry::Days(7.0));
        assert!(week.expired(10 + 7 * 86_400));
        assert!(!week.expired(9 + 7 * 86_400));
        assert!(week.lifetime_within(Expiry::Days(7.0)));
        assert!(!week.lifetime_within(Expiry::Days(1.0)));
    }

    #[test]
    fn short_keys_are_refused() {
        assert!(LinkKey::new(vec![1; 31]).is_err());
    }
}
