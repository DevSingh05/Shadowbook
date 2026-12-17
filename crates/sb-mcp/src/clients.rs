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

/// A client the operator configured: its name, the SHA-256 of the token it presents, and its
/// limits when they differ from the endpoint's.
#[derive(Clone)]
pub struct ClientSpec {
    pub name: String,
    pub token: Digest,
    pub limits: Option<RiskLimits>,
}

impl ClientSpec {
    pub fn new(name: &str, token: &str, limits: Option<RiskLimits>) -> Self {
        Self {
            name: name.to_string(),
            token: digest(token),
            limits,
        }
    }
}

// Never shows the token, not even its hash.
impl std::fmt::Debug for ClientSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientSpec")
            .field("name", &self.name)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// The SHA-256 of a token: what the clients file keeps and what requests are compared by.
pub type Digest = [u8; 32];

pub fn digest(token: &str) -> Digest {
    use sha2::Digest as _;
    sha2::Sha256::digest(token.as_bytes()).into()
}

/// Equal digests, compared without stopping at the first difference.
pub fn same_digest(a: &Digest, b: &Digest) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A new random token: 32 bytes as 64 hex digits.
pub fn new_token() -> Result<String, String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| format!("no randomness: {e}"))?;
    Ok(crate::hex(&b))
}

/// The operator's clients file: `[clients.<name>]` tables, each with the client's token as
/// `token_sha256 = "<hex>"` (what `shadowbook mcp-clients add` writes) or `token = "<token>"`
/// (hand-written), and optional limits with the names of the `mcp` flags.
///
/// Errors name the client, key and line, never a value: a token never reaches a log.
#[derive(Debug, Clone)]
pub struct ClientsFile {
    path: PathBuf,
}

const LIMIT_KEYS: &[&str] = &[
    "max_order_notional",
    "coins",
    "max_position_notional",
    "max_leverage",
    "max_open_orders",
    "price_band_bps",
];

/// What identifies the file's content, to see that it changed: modification time, length and
/// inode (every edit here renames a new file into place, so the inode changes too).
pub type Stamp = (SystemTime, u64, u64);

impl ClientsFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's [`Stamp`]; `None` when it is missing.
    pub fn stamp(&self) -> Option<Stamp> {
        let m = std::fs::metadata(&self.path).ok()?;
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&m);
        #[cfg(not(unix))]
        let ino = 0;
        Some((m.modified().ok()?, m.len(), ino))
    }

    /// Every client in the file; each one's limits are `endpoint` with the file's overrides.
    pub fn load(&self, endpoint: &RiskLimits) -> Result<Vec<ClientSpec>, String> {
        let text = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        parse_clients(&text, endpoint).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Whether the file can be read by anyone but its owner.
    pub fn too_open(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::metadata(&self.path) {
                return m.permissions().mode() & 0o077 != 0;
            }
        }
        false
    }

    fn text(&self) -> Result<String, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    /// Writes `text` with mode 0600 (a temporary file, then a rename), after checking it parses.
    fn write(&self, text: &str) -> Result<(), String> {
        parse_clients(text, &RiskLimits::default())
            .map_err(|e| format!("{}: the edit would not parse: {e}", self.path.display()))?;
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty())
            && !dir.exists()
        {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let tmp = self.path.with_extension("toml.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::io::Write::write_all(&mut file, text.as_bytes())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        drop(file);
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// The names in the file.
    pub fn names(&self) -> Result<Vec<String>, String> {
        let text = self.text()?;
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        Ok(parse_clients(&text, &RiskLimits::default())
            .map_err(|e| format!("{}: {e}", self.path.display()))?
            .into_iter()
            .map(|c| c.name)
            .collect())
    }

    /// Adds `name` with a new token; returns the token, which the file keeps only as a hash.
    pub fn add(&self, name: &str) -> Result<String, String> {
        if !valid_name(name) {
            return Err(format!("client name {name:?}: {NAME_RULE}"));
        }
        if self.names()?.iter().any(|n| n == name) {
            return Err(format!(
                "{name} is already in {}; `shadowbook mcp-clients rotate {name}` gives it a new token",
                self.path.display()
            ));
        }
        let token = new_token()?;
        let mut text = self.text()?;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if !text.trim().is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "{}\ntoken_sha256 = \"{}\"\n",
            table_header(name),
            crate::hex(&digest(&token))
        ));
        self.write(&text)?;
        Ok(token)
    }

    /// Gives `name` a new token in place of its old one; returns it. Other lines stay as they
    /// are.
    pub fn rotate(&self, name: &str) -> Result<String, String> {
        let text = self.text()?;
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let (start, end) = section(&lines, name).ok_or_else(|| {
            format!(
                "no [clients.{name}] table in {} (`shadowbook mcp-clients add {name}` adds one)",
                self.path.display()
            )
        })?;
        let token = new_token()?;
        let line = format!("token_sha256 = \"{}\"", crate::hex(&digest(&token)));
        let is_token = |l: &str| {
            let key = l.split('=').next().unwrap_or("").trim();
            key == "token" || key == "token_sha256"
        };
        let mut kept: Vec<String> = lines[start + 1..end]
            .iter()
            .filter(|l| !is_token(l))
            .cloned()
            .collect();
        kept.insert(0, line);
        lines.splice(start + 1..end, kept);
        let mut out = lines.join("\n");
        out.push('\n');
        self.write(&out)?;
        Ok(token)
    }

    /// Takes `name`'s table out of the file; `false` when it had none.
    pub fn drop_client(&self, name: &str) -> Result<bool, String> {
        let text = self.text()?;
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let Some((start, end)) = section(&lines, name) else {
            return Ok(false);
        };
        lines.drain(start..end);
        let mut out = lines.join("\n");
        out.push('\n');
        self.write(&out)?;
        Ok(true)
    }
}

/// `[clients.<name>]`, quoting a name a bare TOML key cannot hold (one with a dot).
fn table_header(name: &str) -> String {
    if name.contains('.') {
        format!("[clients.\"{name}\"]")
    } else {
        format!("[clients.{name}]")
    }
}

/// The lines of `name`'s table: its header up to the next table header.
fn section(lines: &[String], name: &str) -> Option<(usize, usize)> {
    let squeeze = |l: &str| l.split('#').next().unwrap_or("").replace([' ', '\t'], "");
    let forms = [
        format!("[clients.{name}]"),
        format!("[clients.\"{name}\"]"),
        format!("[clients.'{name}']"),
    ];
    let start = lines.iter().position(|l| forms.contains(&squeeze(l)))?;
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .map_or(lines.len(), |i| start + 1 + i);
    Some((start, end))
}

fn parse_clients(text: &str, endpoint: &RiskLimits) -> Result<Vec<ClientSpec>, String> {
    let table: toml::Table = toml::from_str(text).map_err(|e| {
        // The error's own text quotes the line, which can hold a token: give the line number.
        let line = e
            .span()
            .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
        match line {
            Some(n) => format!("not valid TOML at line {n}: {}", e.message()),
            None => format!("not valid TOML: {}", e.message()),
        }
    })?;
    for key in table.keys() {
        if key != "clients" {
            return Err(format!(
                "unknown key {key:?} (only [clients.<name>] tables)"
            ));
        }
    }
    let Some(clients) = table.get("clients") else {
        return Ok(Vec::new());
    };
    let clients = clients
        .as_table()
        .ok_or("`clients` must be a table of [clients.<name>]")?;
    let mut out = Vec::new();
    for (name, entry) in clients {
        if !valid_name(name) {
            return Err(format!("client name {name:?}: {NAME_RULE}"));
        }
        let entry = entry
            .as_table()
            .ok_or_else(|| format!("clients.{name} must be a table"))?;
        for key in entry.keys() {
            if key != "token" && key != "token_sha256" && !LIMIT_KEYS.contains(&key.as_str()) {
                return Err(format!("clients.{name}: unknown key {key:?}"));
            }
        }
        let token = match (entry.get("token"), entry.get("token_sha256")) {
            (Some(t), None) => {
                let t = t.as_str().filter(|t| t.len() >= 16).ok_or_else(|| {
                    format!("clients.{name}.token must be a string of 16 characters or more")
                })?;
                digest(t)
            }
            (None, Some(h)) => h
                .as_str()
                .and_then(parse_digest)
                .ok_or_else(|| format!("clients.{name}.token_sha256 must be 64 hex digits"))?,
            _ => {
                return Err(format!(
                    "clients.{name} needs exactly one of token or token_sha256"
                ));
            }
        };
        let decimal = |key: &str| -> Result<Option<rust_decimal::Decimal>, String> {
            match entry.get(key) {
                None => Ok(None),
                Some(v) => {
                    let text = match v {
                        toml::Value::String(s) => s.clone(),
                        toml::Value::Integer(i) => i.to_string(),
                        toml::Value::Float(f) => f.to_string(),
                        _ => String::new(),
                    };
                    text.parse()
                        .map(Some)
                        .map_err(|_| format!("clients.{name}.{key} must be a number"))
                }
            }
        };
        let integer = |key: &str| -> Result<Option<u64>, String> {
            match entry.get(key) {
                None => Ok(None),
                Some(v) => v
                    .as_integer()
                    .and_then(|i| u64::try_from(i).ok())
                    .map(Some)
                    .ok_or_else(|| format!("clients.{name}.{key} must be a whole number")),
            }
        };
        let coins = match entry.get("coins") {
            None => None,
            Some(v) => Some(
                v.as_array()
                    .and_then(|a| a.iter().map(|c| c.as_str().map(str::to_string)).collect())
                    .ok_or_else(|| format!("clients.{name}.coins must be a list of names"))?,
            ),
        };
        let overrides = LIMIT_KEYS.iter().any(|k| entry.contains_key(*k));
        let limits = if overrides {
            Some(RiskLimits {
                max_order_notional: decimal("max_order_notional")?.or(endpoint.max_order_notional),
                coins: coins.or_else(|| endpoint.coins.clone()),
                max_position_notional: decimal("max_position_notional")?
                    .or(endpoint.max_position_notional),
                max_leverage: integer("max_leverage")?.or(endpoint.max_leverage),
                max_open_orders: integer("max_open_orders")?
                    .map(|n| n as usize)
                    .or(endpoint.max_open_orders),
                price_band_bps: integer("price_band_bps")?.or(endpoint.price_band_bps),
            })
        } else {
            None
        };
        out.push(ClientSpec {
            name: name.clone(),
            token,
            limits,
        });
    }
    let mut seen = std::collections::HashSet::new();
    for c in &out {
        if !seen.insert(c.token) {
            return Err(format!(
                "client {} has the same token as another client",
                c.name
            ));
        }
    }
    Ok(out)
}

fn parse_digest(hex: &str) -> Option<Digest> {
    if hex.len() != 64 {
        return None;
    }
    let mut d = [0u8; 32];
    for (i, b) in d.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(d)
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
    pub fn exists(&self, name: &str) -> bool {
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
    /// Per-client limits from the clients file; a client takes them when it comes into memory.
    limits: Mutex<HashMap<String, RiskLimits>>,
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
        Self {
            store,
            base,
            limits: Mutex::new(Self::limits_of(specs)),
            live: Mutex::new(HashMap::new()),
            max,
            idle,
        }
    }

    fn limits_of(specs: &[ClientSpec]) -> HashMap<String, RiskLimits> {
        specs
            .iter()
            .filter_map(|s| Some((s.name.clone(), s.limits.clone()?)))
            .collect()
    }

    /// New per-client limits (the clients file changed). Clients in memory keep theirs until
    /// they leave memory or the endpoint restarts.
    pub fn set_limits(&self, specs: &[ClientSpec]) {
        *self.limits.lock().expect("limits") = Self::limits_of(specs);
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
            .lock()
            .expect("limits")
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

    /// No error about a clients file quotes a token, whatever is wrong with it.
    #[test]
    fn clients_file_errors_never_show_a_token() {
        let secret = "zz-very-secret-token-zz";
        let bad = [
            format!("[clients.a]\ntoken = \"{secret}\" x\n"),
            format!("[clients.a\ntoken = \"{secret}\"\n"),
            format!("[clients.a]\ntoken = \"{secret}\"\ntoken_sha256 = \"00\"\n"),
            format!("[clients.a]\ntoken = \"{secret}\"\ncolour = \"{secret}\"\n"),
            format!("[clients.a]\ntoken = \"{secret}\"\n[clients.b]\ntoken = \"{secret}\"\n"),
            format!("[clients.a]\ntoken = \"{secret}\"\nmax_leverage = \"{secret}\"\n"),
            "[clients.a]\ntoken = \"short\"\n".to_string(),
            format!("[clients.a]\ntoken_sha256 = \"{secret}\"\n"),
            format!("token = \"{secret}\"\n"),
        ];
        for text in &bad {
            let e = parse_clients(text, &RiskLimits::default()).unwrap_err();
            assert!(!e.contains(secret) && !e.contains("short\""), "{e}");
        }
        let e = parse_clients(&bad[0], &RiskLimits::default()).unwrap_err();
        assert!(e.contains("line 2"), "{e}");
        // A spec's Debug output shows neither the token nor its hash.
        let spec = ClientSpec::new("a", secret, None);
        let debug = format!("{spec:?}");
        assert!(!debug.contains(secret) && !debug.contains(&crate::hex(&digest(secret))[..8]));
    }

    #[test]
    fn hand_written_and_hashed_tokens_match_alike() {
        let h = crate::hex(&digest("a-hand-written-token"));
        let text = format!(
            "[clients.a]\ntoken = \"a-hand-written-token\"\n[clients.\"b.c\"]\ntoken_sha256 = \"{}\"\ncoins = [\"BTC\"]\nmax_order_notional = \"12.5\"\n",
            crate::hex(&digest("another-token-0000"))
        );
        let specs = parse_clients(&text, &RiskLimits::default()).unwrap();
        assert_eq!(specs.len(), 2);
        assert!(same_digest(
            &specs[0].token,
            &digest("a-hand-written-token")
        ));
        assert_eq!(crate::hex(&specs[0].token), h);
        assert_eq!(specs[1].name, "b.c");
        let l = specs[1].limits.as_ref().unwrap();
        assert_eq!(l.coins.as_deref(), Some(&["BTC".to_string()][..]));
        assert_eq!(l.max_order_notional, Some("12.5".parse().unwrap()));
        assert!(!same_digest(&specs[0].token, &specs[1].token));
    }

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
