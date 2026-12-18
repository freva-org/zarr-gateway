//! The audit log of service mode: one JSON line per decision.
//!
//! Every link, aggregate, computed request and offer, and every refusal of
//! one, whether or not the caller was known, gives one line: time, event,
//! outcome, HTTP status, caller, user, the caller's address, what was asked
//! for (path, aggregate id, the files or, for many, their count and a hash
//! of the list), the result's id and expiry, and the reason of a refusal.
//! Never a token, a link or a key.
//!
//! Under systemd the lines go to the journal through its native socket,
//! with `ZG_AUDIT=1` and `SYSLOG_IDENTIFIER=zarr-gateway`, so that
//! `journalctl -u zarr-gateway ZG_AUDIT=1 -o cat` shows them alone.
//! Without a journal they go to stderr. Retention is the journal's.
//!
//! Handlers fill a [`Note`] as they go, also on early returns; a middleware
//! writes it once the response is known.

use std::net::IpAddr;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Requests with more files than this record their count and a SHA-256 of
/// the sorted list instead of the list.
pub const MAX_LISTED_FILES: usize = 100;

const JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

/// The error message of a refused request, attached to the response.
#[derive(Clone, Debug)]
pub struct ErrorMessage(pub String);

/// What a request was about, filled by its handler.
#[derive(Clone, Debug, Default)]
pub struct Note(Arc<Mutex<Record>>);

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
struct Record {
    #[serde(skip)]
    event: Option<&'static str>,
    #[serde(skip)]
    refusals_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aggregate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    shared: bool,
}

/// Text from a request, as recorded: at most 4096 characters.
fn clip(text: &str) -> String {
    text.chars().take(4096).collect()
}

impl Note {
    /// Audit this request as `event`.
    pub fn event(&self, event: &'static str) {
        self.0.lock().event = Some(event);
    }

    /// Audit this request as `event` only if it is refused (status checks,
    /// which would otherwise flood the log).
    pub fn refusals(&self, event: &'static str) {
        let mut r = self.0.lock();
        r.event = Some(event);
        r.refusals_only = true;
    }

    pub fn caller(&self, name: &str) {
        self.0.lock().caller = Some(name.to_string());
    }

    /// The user as asked for, valid or not.
    pub fn user(&self, user: Option<&str>) {
        self.0.lock().user = user.map(|u| clip(&u.chars().take(64).collect::<String>()));
    }

    pub fn path(&self, path: &str) {
        self.0.lock().path = Some(clip(path));
    }

    pub fn aggregate(&self, id: &str) {
        self.0.lock().aggregate = Some(clip(id));
    }

    pub fn id(&self, id: &str) {
        self.0.lock().id = Some(id.to_string());
    }

    /// A shared link was asked for.
    pub fn shared(&self) {
        self.0.lock().shared = true;
    }

    pub fn expires_at(&self, at: Option<u64>) {
        self.0.lock().expires_at = at;
    }

    /// The files of a request: listed if few, else counted and hashed.
    pub fn files(&self, files: &[PathBuf]) {
        let mut names: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
        let mut r = self.0.lock();
        r.files_count = Some(names.len());
        if names.len() <= MAX_LISTED_FILES {
            r.files = Some(names);
        } else {
            names.sort();
            r.files_sha256 = Some(hex(&Sha256::digest(names.join("\n").as_bytes())));
        }
    }

    /// The line to write for a response with `status`, if any.
    pub fn line(
        &self,
        now: u64,
        peer: Option<IpAddr>,
        status: u16,
        reason: Option<&str>,
    ) -> Option<String> {
        let record = self.0.lock().clone();
        let event = record.event?;
        let outcome = match status {
            200..=399 => "ok",
            400..=499 => "refused",
            _ => "failed",
        };
        if record.refusals_only && outcome == "ok" {
            return None;
        }
        #[derive(Serialize)]
        struct Line<'a> {
            audit: u8,
            time: String,
            event: &'a str,
            outcome: &'a str,
            status: u16,
            #[serde(skip_serializing_if = "Option::is_none")]
            peer: Option<String>,
            #[serde(flatten)]
            record: &'a Record,
            #[serde(skip_serializing_if = "Option::is_none")]
            reason: Option<String>,
        }
        let line = Line {
            audit: 1,
            time: rfc3339(now),
            event,
            outcome,
            status,
            peer: peer.map(|p| p.to_string()),
            record: &record,
            reason: reason.filter(|_| outcome != "ok").map(clip),
        };
        serde_json::to_string(&line).ok()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `2026-12-17T18:07:00Z` from seconds since the Unix epoch.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Where audit lines go.
pub enum Sink {
    /// The systemd journal, through its native socket.
    Journal(UnixDatagram),
    Stderr,
    /// For tests.
    Memory(Mutex<Vec<String>>),
}

impl std::fmt::Debug for Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Journal(_) => "Sink::Journal",
            Self::Stderr => "Sink::Stderr",
            Self::Memory(_) => "Sink::Memory",
        })
    }
}

impl Sink {
    /// The journal when started by systemd with stderr connected to it
    /// (`JOURNAL_STREAM` is set) and its socket is there, else stderr.
    pub fn from_env() -> Self {
        if std::env::var_os("JOURNAL_STREAM").is_some()
            && let Ok(socket) = UnixDatagram::unbound()
            && socket.connect(Path::new(JOURNAL_SOCKET)).is_ok()
        {
            return Self::Journal(socket);
        }
        Self::Stderr
    }

    /// Write one line. If the journal refuses it (too large, gone), it
    /// goes to stderr, which systemd also keeps.
    pub fn write(&self, line: &str, refused: bool) {
        match self {
            Self::Journal(socket) => {
                if socket
                    .send(journal_entry(line, refused).as_bytes())
                    .is_err()
                {
                    eprintln!("{line}");
                }
            }
            Self::Stderr => eprintln!("{line}"),
            Self::Memory(lines) => lines.lock().push(line.to_string()),
        }
    }

    /// Lines written to a memory sink.
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::Memory(lines) => lines.lock().clone(),
            _ => Vec::new(),
        }
    }
}

/// A journal entry in the native protocol: `KEY=value` lines. The JSON has
/// no raw newlines, so the simple form suffices.
fn journal_entry(line: &str, refused: bool) -> String {
    // 6 info, 5 notice.
    let priority = if refused { 5 } else { 6 };
    format!("MESSAGE={line}\nZG_AUDIT=1\nSYSLOG_IDENTIFIER=zarr-gateway\nPRIORITY={priority}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_797_534_420), "2026-12-17T19:07:00Z");
        assert_eq!(rfc3339(4_107_542_399), "2100-02-28T23:59:59Z");
    }

    #[test]
    fn lines() {
        let note = Note::default();
        // Nothing to audit unless the handler says what it is.
        assert_eq!(note.line(0, None, 200, None), None);
        note.event("link");
        note.caller("freva-ces");
        note.user(Some("k204230"));
        note.path("/work/x.nc");
        note.expires_at(Some(86_400));
        let line = note
            .line(0, Some("10.0.0.7".parse().unwrap()), 200, Some("ignored"))
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "audit": 1, "time": "1970-01-01T00:00:00Z", "event": "link",
                "outcome": "ok", "status": 200, "peer": "10.0.0.7",
                "caller": "freva-ces", "user": "k204230", "path": "/work/x.nc",
                "expires_at": 86400
            })
        );
        let refused = note.line(0, None, 403, Some("user k204230 cannot read this file"));
        let v: serde_json::Value = serde_json::from_str(&refused.unwrap()).unwrap();
        assert_eq!(
            (v["outcome"].as_str(), v["reason"].as_str()),
            (Some("refused"), Some("user k204230 cannot read this file"))
        );
        let v: serde_json::Value =
            serde_json::from_str(&note.line(0, None, 503, None).unwrap()).unwrap();
        assert_eq!(v["outcome"], "failed");

        // Status checks: refusals only.
        let status = Note::default();
        status.refusals("status");
        assert_eq!(status.line(0, None, 200, None), None);
        assert!(
            status
                .line(0, None, 401, Some("missing or wrong caller token"))
                .is_some()
        );
    }

    #[test]
    fn many_files_are_counted_and_hashed() {
        let few: Vec<PathBuf> = (0..3)
            .map(|i| PathBuf::from(format!("/d/{i}.nc")))
            .collect();
        let note = Note::default();
        note.event("aggregate");
        note.files(&few);
        let v: serde_json::Value =
            serde_json::from_str(&note.line(0, None, 201, None).unwrap()).unwrap();
        assert_eq!(v["files"].as_array().unwrap().len(), 3);
        assert_eq!(v["files_count"], 3);

        let many: Vec<PathBuf> = (0..500)
            .map(|i| PathBuf::from(format!("/d/{i}.nc")))
            .collect();
        let mut shuffled = many.clone();
        shuffled.reverse();
        let a = Note::default();
        a.event("aggregate");
        a.files(&many);
        let b = Note::default();
        b.event("aggregate");
        b.files(&shuffled);
        let va: serde_json::Value =
            serde_json::from_str(&a.line(0, None, 201, None).unwrap()).unwrap();
        let vb: serde_json::Value =
            serde_json::from_str(&b.line(0, None, 201, None).unwrap()).unwrap();
        assert!(va.get("files").is_none());
        assert_eq!(va["files_count"], 500);
        assert_eq!(va["files_sha256"], vb["files_sha256"]);
        assert_eq!(va["files_sha256"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn journal_entries() {
        let (ours, journal) = UnixDatagram::pair().unwrap();
        let sink = Sink::Journal(ours);
        sink.write(r#"{"audit":1,"event":"link"}"#, true);
        let mut buf = vec![0u8; 4096];
        let n = journal.recv(&mut buf).unwrap();
        let entry = String::from_utf8_lossy(&buf[..n]);
        assert_eq!(
            entry,
            "MESSAGE={\"audit\":1,\"event\":\"link\"}\nZG_AUDIT=1\n\
             SYSLOG_IDENTIFIER=zarr-gateway\nPRIORITY=5\n"
        );
        let memory = Sink::Memory(Mutex::new(Vec::new()));
        memory.write("x", false);
        assert_eq!(memory.lines(), ["x"]);
    }
}
