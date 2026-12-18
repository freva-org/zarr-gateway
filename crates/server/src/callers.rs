//! Named caller tokens for service mode.
//!
//! In service mode the gateway answers services only (freva-rest and the
//! like), never users. Each service is a caller with a name and one or
//! more tokens. The config holds only the SHA-256 of each token, so the
//! config does not hand out access; several hashes per caller allow
//! rotation without downtime. A caller sends its token as
//! `Authorization: Bearer zgc_...`, never in a URL.
//!
//! A caller works for users (`per_user`, the default) or not. One that does
//! names the user on every request that reads data, and the gateway checks
//! that user's permissions; one that doesn't may name no user and reaches
//! everything the gateway may serve.

use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::links::Expiry;

/// Every caller token starts with this, so a leaked one is easy to spot
/// (and to search for in logs and repositories).
pub const TOKEN_PREFIX: &str = "zgc_";

/// Random bytes in a new token.
const TOKEN_BYTES: usize = 32;

/// A caller as configured: its name and the hashes of its valid tokens.
#[derive(Clone, PartialEq)]
pub struct Caller {
    pub name: String,
    pub hashes: Vec<[u8; 32]>,
    /// Requests name the user they are for.
    pub per_user: bool,
    /// Lifetimes of the links it makes for a user (the default class).
    pub user_links: Lifetimes,
    /// Lifetimes of shared links (`"shared": true`), meant to be passed on;
    /// `None`: this caller makes none.
    pub shared_links: Option<Lifetimes>,
}

/// How long one class of links lives: unless asked otherwise, and at most.
/// Finite: links that never expire are only made for public data.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lifetimes {
    pub default: Expiry,
    pub max: Expiry,
}

impl Lifetimes {
    pub const USER: Self = Self {
        default: Expiry::Days(7.0),
        max: Expiry::Days(30.0),
    };

    fn check(&self, what: &str) -> Result<(), String> {
        if self.default == Expiry::Never || self.max == Expiry::Never {
            return Err(format!(
                "{what}: lifetimes must be finite in service mode \
                 (links that never expire are only made for public data)"
            ));
        }
        if !self.default.within(self.max) {
            return Err(format!(
                "{what}: the default ({}) is longer than the maximum ({})",
                self.default, self.max
            ));
        }
        Ok(())
    }
}

impl Caller {
    /// A caller that works for users, with the default lifetimes for user
    /// links and no shared links.
    pub fn new(name: impl Into<String>, hashes: Vec<[u8; 32]>) -> Self {
        Self {
            name: name.into(),
            hashes,
            per_user: true,
            user_links: Lifetimes::USER,
            shared_links: None,
        }
    }
}

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("name", &self.name)
            .field("hashes", &self.hashes.len())
            .field("per_user", &self.per_user)
            .field("user_links", &self.user_links)
            .field("shared_links", &self.shared_links)
            .finish()
    }
}

/// The SHA-256 of a token.
pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// A hash as written in the config: 64 hex characters.
pub fn parse_hash(text: &str) -> Result<[u8; 32], String> {
    let text = text.trim();
    let bad = || {
        format!(
            "expected the SHA-256 of a token as 64 hex characters, got {:?}; \
             make a token and its hash with `zarr-gateway caller-token NAME`",
            shorten(text)
        )
    };
    if text.len() != 64 {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// The first characters of something that may be a secret, for messages.
fn shorten(text: &str) -> String {
    match text.char_indices().nth(8) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text.to_string(),
    }
}

/// Lower-case hex.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new token from `random` (which must hold at least 32 bytes from a
/// CSPRNG), and the hash to put into the config.
pub fn new_token(random: &[u8]) -> Result<(String, String), String> {
    if random.len() < TOKEN_BYTES {
        return Err(format!("need {TOKEN_BYTES} random bytes"));
    }
    let token = format!("{TOKEN_PREFIX}{}", to_hex(&random[..TOKEN_BYTES]));
    let hash = to_hex(&hash_token(&token));
    Ok((token, hash))
}

/// Whether `name` may name a caller: letters, digits, `-`, `_` and `.`,
/// so that it shows unquoted in logs and in TOML keys.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// Whether `name` can be a user name: what POSIX calls portable user names
/// (letters, digits, `.`, `_`, `-`, not starting with `-`), plus `@` for
/// names with a realm, at most 64 characters. The gateway looks the user up
/// itself; this only keeps odd strings out of lookups and logs.
pub fn valid_user(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
}

/// All configured callers.
#[derive(Clone, Debug, Default)]
pub struct Callers(Vec<Arc<Caller>>);

impl Callers {
    /// Check names and hashes: valid names, every caller with a hash, no
    /// hash shared between callers (it could not say who is calling).
    pub fn new(callers: Vec<Caller>) -> Result<Self, String> {
        let mut seen: Vec<(&[u8; 32], &str)> = Vec::new();
        for caller in &callers {
            if !valid_name(&caller.name) {
                return Err(format!(
                    "caller name {:?}: use letters, digits, '-', '_' and '.' (at most 64)",
                    caller.name
                ));
            }
            if caller.hashes.is_empty() {
                return Err(format!("caller {}: no token hashes", caller.name));
            }
            caller
                .user_links
                .check(&format!("caller {}: links", caller.name))?;
            if let Some(shared) = &caller.shared_links {
                shared.check(&format!("caller {}: shared_links", caller.name))?;
            }
            for hash in &caller.hashes {
                if let Some((_, other)) = seen.iter().find(|(h, _)| *h == hash) {
                    return Err(if *other == caller.name {
                        format!("caller {}: the same hash twice", caller.name)
                    } else {
                        format!(
                            "callers {other} and {} share a token hash; \
                             each caller needs tokens of its own",
                            caller.name
                        )
                    });
                }
                seen.push((hash, &caller.name));
            }
        }
        Ok(Self(callers.into_iter().map(Arc::new).collect()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|c| c.name.as_str())
    }

    /// The caller called `name`, for checking links it made.
    pub fn get(&self, name: &str) -> Option<Arc<Caller>> {
        self.0.iter().find(|c| c.name == name).cloned()
    }

    /// The caller a token belongs to. Every configured hash is compared,
    /// each in constant time, so the time taken does not depend on which
    /// caller (if any) matched or on how much of a hash matched.
    pub fn find(&self, token: &str) -> Option<Arc<Caller>> {
        let given = hash_token(token);
        let mut found = None;
        for caller in &self.0 {
            for hash in &caller.hashes {
                if constant_time_eq(hash, &given) && found.is_none() {
                    found = Some(caller);
                }
            }
        }
        found.cloned()
    }
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    // Keep the compiler from turning the loop into an early exit.
    std::hint::black_box(diff) == 0
}

/// The token in an `Authorization: Bearer ...` header value.
pub fn bearer(header: &str) -> Option<&str> {
    let (scheme, token) = header.trim().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(name: &str, tokens: &[&str]) -> Caller {
        Caller::new(name, tokens.iter().map(|t| hash_token(t)).collect())
    }

    #[test]
    fn two_callers_side_by_side_and_rotation() {
        let callers = Callers::new(vec![
            caller("freva-a", &["zgc_a1", "zgc_a2"]),
            caller("freva-b", &["zgc_b"]),
        ])
        .unwrap();
        assert_eq!(callers.find("zgc_a1").unwrap().name, "freva-a");
        assert_eq!(callers.find("zgc_a2").unwrap().name, "freva-a");
        assert_eq!(callers.find("zgc_b").unwrap().name, "freva-b");
        assert!(callers.find("zgc_c").is_none());
        assert!(callers.find("").is_none());
        assert_eq!(callers.names().collect::<Vec<_>>(), ["freva-a", "freva-b"]);

        // Removing one hash revokes that token only.
        let rotated = Callers::new(vec![
            caller("freva-a", &["zgc_a2"]),
            caller("freva-b", &["zgc_b"]),
        ])
        .unwrap();
        assert!(rotated.find("zgc_a1").is_none());
        assert_eq!(rotated.find("zgc_a2").unwrap().name, "freva-a");
        assert_eq!(rotated.find("zgc_b").unwrap().name, "freva-b");
    }

    #[test]
    fn configs_that_cannot_say_who_calls_are_refused() {
        let shared = Callers::new(vec![caller("a", &["t"]), caller("b", &["t"])]);
        assert!(shared.unwrap_err().contains("share a token hash"));
        let twice = Callers::new(vec![caller("a", &["t", "t"])]);
        assert!(twice.unwrap_err().contains("the same hash twice"));
        assert!(Callers::new(vec![caller("a", &[])]).is_err());
        assert!(Callers::new(vec![caller("has space", &["t"])]).is_err());
        assert!(Callers::new(vec![caller("", &["t"])]).is_err());
        assert!(Callers::new(vec![caller("freva-ces.prod_1", &["t"])]).is_ok());
    }

    #[test]
    fn lifetimes_are_checked() {
        let mut c = caller("freva", &["t"]);
        assert!(Callers::new(vec![c.clone()]).is_ok());
        c.user_links.max = Expiry::Never;
        assert!(
            Callers::new(vec![c.clone()])
                .unwrap_err()
                .contains("finite")
        );
        c.user_links = Lifetimes {
            default: Expiry::Days(10.0),
            max: Expiry::Days(5.0),
        };
        assert!(
            Callers::new(vec![c.clone()])
                .unwrap_err()
                .contains("longer than the maximum")
        );
        c.user_links = Lifetimes::USER;
        c.shared_links = Some(Lifetimes {
            default: Expiry::Never,
            max: Expiry::Days(5.0),
        });
        assert!(
            Callers::new(vec![c.clone()])
                .unwrap_err()
                .contains("shared_links")
        );
        let callers = Callers::new(vec![caller("a", &["1"]), caller("b", &["2"])]).unwrap();
        assert_eq!(callers.get("b").unwrap().name, "b");
        assert!(callers.get("c").is_none());
    }

    #[test]
    fn hashes_and_tokens() {
        let (token, hash) = new_token(&[7u8; 32]).unwrap();
        assert!(token.starts_with(TOKEN_PREFIX));
        assert_eq!(token.len(), TOKEN_PREFIX.len() + 64);
        assert_eq!(parse_hash(&hash).unwrap(), hash_token(&token));
        assert_eq!(
            parse_hash(&hash.to_uppercase()).unwrap(),
            hash_token(&token)
        );
        assert!(new_token(&[7u8; 16]).is_err());
        // Neither a token nor a short value is mistaken for a hash, and the
        // message does not repeat a pasted token in full.
        let err = parse_hash(&token).unwrap_err();
        assert!(err.contains("zarr-gateway caller-token") && !err.contains(&token[8..]));
        assert!(parse_hash("abc").is_err());
        assert!(parse_hash(&"g".repeat(64)).is_err());
        // SHA-256 of "abc", a published test vector.
        assert_eq!(
            to_hex(&hash_token("abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn user_names() {
        for good in [
            "k204230",
            "b380001",
            "jane.doe",
            "m_300-765",
            "jane@DKRZ.DE",
        ] {
            assert!(valid_user(good), "{good}");
        }
        for bad in ["", "-rf", "a b", "../etc", "a/b", "k2\n", &"x".repeat(65)] {
            assert!(!valid_user(bad), "{bad:?}");
        }
    }

    #[test]
    fn bearer_headers() {
        assert_eq!(bearer("Bearer zgc_x"), Some("zgc_x"));
        assert_eq!(bearer("bearer   zgc_x "), Some("zgc_x"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("zgc_x"), None);
    }
}
