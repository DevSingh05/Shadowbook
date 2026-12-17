//! Named clients of one MCP endpoint: each its own paper account and state.
//!
//! A client is named by the bearer token it presents (the operator's clients file maps each
//! token to a name), or else by the id it sends (the `Shadowbook-Client` header, or
//! [`META_CLIENT`] in a request's `_meta`). A request with neither is the endpoint's default
//! client, which signs with `--key-file` as before.
//!
//! Each named client has, in the clients directory beside the key file:
//! - `<name>.key`: its own signing key (one paper account), created on first use, mode 0600;
//! - `<name>.journal.json`: its `session_annotate` notes, so a client that comes back finds them;
//! - `<name>.json`: its address, when it was created and when it was last seen (for
//!   `shadowbook mcp-clients`).
//!
//! In memory each live client is one [`Session`]: its active sub-account, journal, halt and
//! subscriptions, shared by every connection that presents the same name. The number in memory
//! is capped; a client idle for longer than the idle limit, with no open session or stream,
//! leaves memory and comes back from its files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::{McpConfig, RiskLimits, Session};

/// The HTTP header naming a client when no clients file names it by token.
pub const CLIENT_HEADER: &str = "shadowbook-client";
/// The `_meta` key naming a client, for clients that cannot set headers.
pub const META_CLIENT: &str = "io.github.devsingh05.shadowbook/client";
/// A client name: 1 to 64 letters, digits, `.`, `_` or `-`, starting with a letter or digit.
pub const NAME_RULE: &str =
    "1 to 64 letters, digits, '.', '_' or '-', starting with a letter or digit";

/// How often a live client's "last seen" is written to disk at most.
const SEEN_EVERY: Duration = Duration::from_secs(60);

/// A client the operator configured: its name, the token it presents, and its limits when
/// they differ from the endpoint's.
#[derive(Debug, Clone)]
pub struct ClientSpec {
    pub name: String,
    pub token: String,
    pub limits: Option<RiskLimits>,
}

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// One client as its files describe it.
#[derive(Debug, Clone)]
pub struct ClientRecord {
    pub name: String,
    pub address: String,
    /// Milliseconds since the epoch; `None` for a key whose record file is missing.
    pub created: Option<u64>,
    pub last_seen: Option<u64>,
}

/// The clients directory.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The clients directory for a key file: `<key file>.clients` beside it.
    pub fn beside(key_file: &Path) -> Self {
        let mut name = key_file
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "mcp-key".into());
        name.push(".clients");
        Self::new(key_file.with_file_name(name))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn key_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.key"))
    }

    fn journal_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.journal.json"))
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    fn ensure_dir(&self) -> Result<(), String> {
        if self.dir.is_dir() {
            return Ok(());
        }
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&self.dir)
            .map_err(|e| format!("{}: {e}", self.dir.display()))
    }

    /// The client's session: its key (created the first time), its journal, `limits`.
    pub fn open(
        &self,
        name: &str,
        base: &McpConfig,
        limits: RiskLimits,
    ) -> Result<Session, String> {
        if !valid_name(name) {
            return Err(format!("client name {name:?}: {NAME_RULE}"));
        }
        self.ensure_dir()?;
        let key = crate::load_or_create_key(&self.key_path(name))?;
        let session = Session::new(McpConfig {
            key,
            limits,
            ..base.clone()
        })?
        .with_journal(self.journal_path(name))?;
        self.seen(name, session.address());
        Ok(session)
    }

    /// Whether the client's key is still there (the operator can remove it).
    fn exists(&self, name: &str) -> bool {
        self.key_path(name).exists()
    }

    /// Records that `name` was just seen.
    fn seen(&self, name: &str, address: &str) {
        let path = self.record_path(name);
        let created = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v["created"].as_u64())
            .unwrap_or_else(now_ms);
        let record = json!({"name": name, "address": address, "created": created,
                            "lastSeen": now_ms()});
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, record.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Every client with a key, by name.
    pub fn list(&self) -> Result<Vec<ClientRecord>, String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", self.dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = file.strip_suffix(".key") else {
                continue;
            };
            if !valid_name(name) {
                continue;
            }
            let record = std::fs::read_to_string(self.record_path(name))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .unwrap_or(Value::Null);
            let address = match record["address"].as_str() {
                Some(a) => a.to_string(),
                None => std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|t| crate::parse_key(t.trim()).ok())
                    .and_then(|k| sb_signing::address_from_private_key(&k).ok())
                    .map(|a| a.to_string())
                    .unwrap_or_default(),
            };
            out.push(ClientRecord {
                name: name.to_string(),
                address,
                created: record["created"].as_u64(),
                last_seen: record["lastSeen"].as_u64(),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Moves a client's files to `removed/<name>-<ms>/` in the clients directory and returns
    /// that folder: the key is kept, so the account is not lost, but the name starts afresh.
    pub fn remove(&self, name: &str) -> Result<PathBuf, String> {
        if !valid_name(name) || !self.exists(name) {
            return Err(format!("no client {name:?} in {}", self.dir.display()));
        }
        let to = self
            .dir
            .join("removed")
            .join(format!("{name}-{}", now_ms()));
        std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
        for path in [
            self.key_path(name),
            self.journal_path(name),
            self.record_path(name),
        ] {
            if path.exists() {
                let dest = to.join(path.file_name().expect("a file name"));
                std::fs::rename(&path, &dest).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
        Ok(to)
    }
}

/// Why a named client could not be served.
#[derive(Debug)]
pub enum Refused {
    /// The cap on clients in memory is reached and none is idle.
    Full(usize),
    /// The name breaks [`NAME_RULE`].
    BadName(String),
    /// Its files could not be read or written.
    Io(String),
}

struct Live {
    session: Arc<Session>,
    last_used: Instant,
    seen_written: Instant,
}

/// The named clients in memory.
pub(crate) struct Registry {
    store: Store,
    base: McpConfig,
    limits: HashMap<String, RiskLimits>,
    live: Mutex<HashMap<String, Live>>,
    max: usize,
    idle: Duration,
}

impl Registry {
    pub fn new(
        store: Store,
        base: McpConfig,
        specs: &[ClientSpec],
        max: usize,
        idle: Duration,
    ) -> Self {
        let limits = specs
            .iter()
            .filter_map(|s| Some((s.name.clone(), s.limits.clone()?)))
            .collect();
        Self {
            store,
            base,
            limits,
            live: Mutex::new(HashMap::new()),
            max,
            idle,
        }
    }

    /// The session of client `name`, from memory or from its files (created on first use).
    pub fn get(&self, name: &str) -> Result<Arc<Session>, Refused> {
        if !valid_name(name) {
            return Err(Refused::BadName(name.to_string()));
        }
        let now = Instant::now();
        let mut live = self.live.lock().expect("clients");
        if let Some(l) = live.get_mut(name) {
            if self.store.exists(name) {
                l.last_used = now;
                if now.duration_since(l.seen_written) >= SEEN_EVERY {
                    l.seen_written = now;
                    self.store.seen(name, l.session.address());
                }
                return Ok(l.session.clone());
            }
            // The operator removed it: the name starts again with a new account.
            if let Some(gone) = live.remove(name) {
                gone.session.stop();
            }
        }
        self.expire(&mut live, now);
        if live.len() >= self.max {
            return Err(Refused::Full(self.max));
        }
        let limits = self
            .limits
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.base.limits.clone());
        let session = Arc::new(
            self.store
                .open(name, &self.base, limits)
                .map_err(Refused::Io)?,
        );
        live.insert(
            name.to_string(),
            Live {
                session: session.clone(),
                last_used: now,
                seen_written: now,
            },
        );
        Ok(session)
    }

    /// Drops clients idle past the limit that nothing holds (no session, no stream).
    fn expire(&self, live: &mut HashMap<String, Live>, now: Instant) {
        live.retain(|name, l| {
            let keep =
                Arc::strong_count(&l.session) > 1 || now.duration_since(l.last_used) < self.idle;
            if !keep {
                self.store.seen(name, l.session.address());
                l.session.stop();
            }
            keep
        });
    }
}

/// A client's account value on the exchange at `url` (perp margin summary), for the operator.
pub async fn equity(url: &str, address: &str) -> Result<String, String> {
    let body = json!({"type": "clearinghouseState", "user": address});
    let v: Value = reqwest::Client::new()
        .post(format!("{}/info", url.trim_end_matches('/')))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    v["marginSummary"]["accountValue"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| format!("no account value in {v}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in ["alice", "agent-7", "a.b_c", "X"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-x", ".hidden", "a/b", "../up", "a b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
