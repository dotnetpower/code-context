//! Per-project switch for MCP servers that Claude Code loads but the project never calls.
//!
//! Usage comes from the project's Claude Code transcripts (scanned incrementally). A server is
//! switched off with a `permissions.deny` entry (`mcp__<server>`) in the project's
//! `.claude/settings.local.json`: Claude Code applies that to running sessions, so a prompt that
//! needs the server can switch it back on. Only entries recorded in the cctx state file are ever
//! removed; anything the user wrote stays as it is.

use crate::{Result, invalid};
use clap::Subcommand;
use fs2::FileExt;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DAY: u64 = 86_400;
/// A server must have been offered for this long, in this many sessions, without a single call.
const MIN_DAYS: u64 = 7;
const MIN_SESSIONS: usize = 10;
/// A server that was switched back on is left alone for this long.
const KEEP_SECS: u64 = 14 * DAY;
/// The same after a prompt match, which is only a guess. One call to the server keeps it on for good.
const PROMPT_KEEP_SECS: u64 = DAY;
/// Hooks have a 5 s limit; an unfinished scan is saved and continued next time.
const HOOK_SCAN_BUDGET: Duration = Duration::from_millis(1_200);
/// Claude Code notices a rewritten settings file about 1 s later (measured; a deleted one 2 s).
/// Only a prompt that switches a server back on waits for this.
const APPLY_WAIT: Duration = Duration::from_millis(1_500);
const CLI_SCAN_BUDGET: Duration = Duration::from_secs(60);
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
const EXCLUDE_LINE: &str = ".claude/settings.local.json";

/// App plumbing that other features rely on; never switched off.
const PROTECTED: &[&str] = &["mcp-registry", "claude-code-remote", "visualize", "terminal", "ide"];

/// Prompt words that mean a server is needed. Leave out words that also describe the product being
/// built ("screen", "screenshot", "dashboard", "share"): one match switches the server on for every session here,
/// while a miss is cheap, because the model is told which servers are off and how to switch them on.
const HINTS: &[(&str, &[&str])] = &[
    (
        "computer-use",
        &[
            "computer use", "native app", "desktop app", "my screen", "my desktop", "데스크톱 앱", "데스크탑 앱",
            "컴퓨터 사용", "컴퓨터 화면", "내 화면", "바탕화면",
        ],
    ),
    (
        "chrome",
        &[
            "browser", "chrome", "website", "webpage", "web page", "http", "https", "localhost", "브라우저", "크롬",
            "웹페이지", "웹 페이지", "웹사이트", "사이트", "로그인",
        ],
    ),
    (
        "artifact",
        &[
            "artifact", "artifacts", "slides", "slide deck", "whiteboard", "spreadsheet", "아티팩트", "슬라이드",
            "발표 자료", "스프레드시트", "화이트보드",
        ],
    ),
    ("easel", &["chart", "charts", "graph", "plot", "차트", "그래프", "도표"]),
    ("claude docs", &["claude docs", "claude doc", "클로드 문서", "클로드 독스", "공유 문서"]),
    ("claude-platform", &["anthropic", "claude api", "claude", "sdk", "클로드"]),
    ("test-context", &["test", "tests", "pytest", "테스트"]),
];

/// Tool-name words too common to identify a server.
const GENERIC_WORDS: &[&str] = &[
    "list", "read", "write", "create", "update", "delete", "search", "find", "file", "files", "status", "sync",
    "query", "code", "from", "type", "types", "page", "text", "open", "close", "move", "name", "with", "wait",
    "batch", "guide", "info", "data", "item", "items", "send", "edit", "copy", "event", "events", "version",
    "session", "context", "suggest", "select", "switch", "plugin", "claude", "resolve", "reply", "describe",
];

#[derive(Subcommand, Debug, Clone)]
pub enum McpServersCommand {
    /// Show per-server use in this project and what is switched off (changes nothing).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Switch off every server that meets the unused rule now, and resume automatic switching.
    Apply,
    /// Switch the named servers off regardless of history.
    Off { servers: Vec<String> },
    /// Switch the named servers back on and keep them on for 14 days.
    On { servers: Vec<String> },
    /// Remove everything cctx switched off here and pause automatic switching.
    Undo,
}

#[derive(Default, Serialize, Deserialize)]
struct FileScan {
    offset: u64,
    first_ts: u64,
    session: bool,
    listed: BTreeSet<String>,
    calls: BTreeMap<String, u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct ServerInfo {
    label: Option<String>,
    tools: BTreeSet<String>,
    chars: u64,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    root: String,
    files: BTreeMap<String, FileScan>,
    servers: BTreeMap<String, ServerInfo>,
    /// Servers whose deny entry was written by cctx.
    off: BTreeSet<String>,
    /// Servers to leave on until the given unix time.
    keep: BTreeMap<String, u64>,
    announced: BTreeSet<String>,
    paused: bool,
    created_file: bool,
    created_dir: bool,
    excluded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Recommend,
    Auto,
}

fn mode() -> Mode {
    if std::env::var("CCTX_HOOK_MODE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return Mode::Off;
    }
    match std::env::var("CCTX_MCP_AUTO").unwrap_or_default().trim() {
        "0" | "off" => Mode::Off,
        "recommend" => Mode::Recommend,
        _ => Mode::Auto,
    }
}

/// Everything a run touches, so tests can point it at temporary directories.
struct Project {
    root: PathBuf,
    transcripts: PathBuf,
    state_dir: PathBuf,
    home: Option<PathBuf>,
    now: u64,
}

impl Project {
    fn new(root: &Path, transcripts: Option<PathBuf>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let transcripts = match transcripts {
            Some(dir) => dir,
            None => {
                let base = std::env::var_os("CLAUDE_CONFIG_DIR")
                    .map(PathBuf::from)
                    .or_else(|| home.as_ref().map(|h| h.join(".claude")))
                    .ok_or_else(|| invalid("HOME is not set"))?;
                base.join("projects").join(project_slug(&root))
            }
        };
        Ok(Self {
            root,
            transcripts,
            state_dir: crate::catalog::state_dir()?.join("mcp-servers"),
            home,
            now: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        })
    }

    /// The main checkout, when this is a linked worktree or a subfolder: Claude Code applies the
    /// local settings of both folders.
    fn shared(&self) -> Option<Self> {
        let root = main_checkout(&self.root).filter(|r| *r != self.root)?;
        Some(Self {
            root,
            transcripts: PathBuf::new(),
            state_dir: self.state_dir.clone(),
            home: self.home.clone(),
            now: self.now,
        })
    }

    fn settings_path(&self) -> PathBuf {
        self.root.join(".claude").join("settings.local.json")
    }

    fn state_path(&self) -> PathBuf {
        let digest = Sha256::digest(self.root.to_string_lossy().as_bytes());
        let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        self.state_dir.join(format!("{hex}.json"))
    }

    /// Run `f` with the state locked against other sessions of the project, then save the state.
    fn with_state<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        fs::create_dir_all(&self.state_dir)?;
        let path = self.state_path();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock_exclusive()?;
        let mut state = self.load_state();
        let out = f(&mut state);
        // Save even after an error: a deny entry may already have been written.
        state.root = self.root.to_string_lossy().into_owned();
        write_atomic(&path, &serde_json::to_vec(&state)?)?;
        out
    }

    fn load_state(&self) -> State {
        let path = self.state_path();
        fs::metadata(&path)
            .ok()
            .filter(|m| m.len() <= MAX_STATE_BYTES)
            .and_then(|_| fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
}

/// Reads `.git` directly, because hooks ask on every prompt and starting git costs more.
fn main_checkout(root: &Path) -> Option<PathBuf> {
    let top = root.ancestors().find(|dir| dir.join(".git").exists())?;
    let read = |path: &Path| fs::read_to_string(path).ok().map(|text| text.trim().to_owned());
    let linked = || {
        let git_dir = top.join(read(&top.join(".git"))?.strip_prefix("gitdir:")?.trim());
        let common = fs::canonicalize(git_dir.join(read(&git_dir.join("commondir"))?)).ok()?;
        (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
    };
    // A submodule has a `.git` file without `commondir`; it is a checkout of its own.
    Some(linked().unwrap_or_else(|| top.to_path_buf()))
}

/// Claude Code names a project's transcript folder after its path.
fn project_slug(root: &Path) -> String {
    root.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("path has no parent"))?;
    let mut tmp = tempfile::Builder::new().prefix(".cctx-mcp-").tempfile_in(parent)?;
    if let Ok(meta) = fs::metadata(path) {
        fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn server_of(tool: &str) -> Option<&str> {
    let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
    (!server.is_empty() && !name.is_empty()).then_some(server)
}

fn is_protected(server: &str) -> bool {
    server.starts_with("ccd_")
        || server.contains("code-context")
        || server.contains("cctx")
        || PROTECTED.contains(&server)
}

// ---------------------------------------------------------------------------------------------
// Transcript scan

fn transcript_files(dir: &Path) -> Vec<(PathBuf, bool)> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, bool)>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() && depth < 4 {
                walk(&path, depth + 1, out);
            } else if kind.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
                out.push((path, depth == 0));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, 0, &mut out);
    out
}

/// Read what was appended since the last scan. Returns false when the time budget ran out.
fn scan(project: &Project, state: &mut State, budget: Duration) -> bool {
    let start = Instant::now();
    let files = transcript_files(&project.transcripts);
    let live: BTreeSet<String> = files.iter().map(|(p, _)| p.to_string_lossy().into_owned()).collect();
    state.files.retain(|name, _| live.contains(name));
    for (path, session) in files {
        let key = path.to_string_lossy().into_owned();
        let entry = state.files.entry(key).or_default();
        entry.session = session;
        if !scan_file(&path, entry, &mut state.servers, start, budget) {
            return false;
        }
    }
    true
}

fn scan_file(
    path: &Path,
    entry: &mut FileScan,
    servers: &mut BTreeMap<String, ServerInfo>,
    start: Instant,
    budget: Duration,
) -> bool {
    let Ok(mut file) = File::open(path) else { return true };
    let len = file.metadata().map_or(0, |m| m.len());
    if len < entry.offset {
        *entry = FileScan { session: entry.session, ..FileScan::default() };
    }
    if len == entry.offset || file.seek(SeekFrom::Start(entry.offset)).is_err() {
        return true;
    }
    let call = memchr::memmem::Finder::new(b"\"mcp__");
    let delta = memchr::memmem::Finder::new(b"_delta\"");
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut line = Vec::new();
    loop {
        if start.elapsed() > budget {
            return false;
        }
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(n) if n > 0 && line.ends_with(b"\n") => {}
            // End of file, or a line that is still being written.
            _ => return true,
        }
        entry.offset += line.len() as u64;
        let wanted = call.find(&line).is_some() || delta.find(&line).is_some();
        if (entry.first_ts == 0 || wanted)
            && let Ok(event) = serde_json::from_slice::<Value>(&line)
        {
            if entry.first_ts == 0
                && let Some(ts) = event["timestamp"].as_str().and_then(crate::diagnostics::parse_iso8601_unix)
            {
                entry.first_ts = ts as u64;
            }
            if wanted {
                record_event(&event, entry, servers);
            }
        }
    }
}

fn record_event(event: &Value, entry: &mut FileScan, servers: &mut BTreeMap<String, ServerInfo>) {
    if event["type"] == "assistant" {
        for block in event["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_use"
                && let Some(server) = block["name"].as_str().and_then(server_of)
            {
                *entry.calls.entry(server.to_owned()).or_default() += 1;
            }
        }
        return;
    }
    let attachment = &event["attachment"];
    let strings = |key: &str| {
        attachment[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    match attachment["type"].as_str() {
        Some("deferred_tools_delta") => {
            let mut chars: BTreeMap<String, u64> = BTreeMap::new();
            for tool in strings("addedNames") {
                if let Some(server) = server_of(&tool) {
                    entry.listed.insert(server.to_owned());
                    let info = servers.entry(server.to_owned()).or_default();
                    info.tools.insert(tool[server.len() + 7..].to_owned());
                }
            }
            for line in strings("addedLines") {
                if let Some(server) = server_of(&line) {
                    *chars.entry(server.to_owned()).or_default() += line.len() as u64 + 1;
                }
            }
            for def in attachment["surfacedDefinitions"].as_array().into_iter().flatten() {
                if let Some(server) = def["name"].as_str().and_then(server_of) {
                    *chars.entry(server.to_owned()).or_default() += def["definition"].to_string().len() as u64;
                }
            }
            for (server, n) in chars {
                let info = servers.entry(server).or_default();
                info.chars = info.chars.max(n);
            }
        }
        Some("mcp_instructions_delta") => {
            for (name, text) in strings("addedNames").iter().zip(strings("addedBlocks")) {
                if let Some((_, rest)) = text.split_once("This connector is named \"")
                    && let Some((label, _)) = rest.split_once('"')
                    && label.len() <= 60
                {
                    servers.entry(name.replace(':', "_")).or_default().label = Some(label.to_owned());
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Decision

#[derive(Serialize)]
struct Report {
    server: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    calls: u64,
    sessions: usize,
    days: u64,
    tool_text_chars: u64,
    /// `off`, `protected`, `allowed`, `denied-by-user`, `kept`, `used`, `unused`, or `watching`.
    status: &'static str,
}

/// Servers named by user-written permission rules, as (allowed or asked, denied).
fn user_rules(project: &Project) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut allowed, mut denied) = (BTreeSet::new(), BTreeSet::new());
    let mut paths = vec![project.root.join(".claude").join("settings.json"), project.settings_path()];
    if let Some(home) = &project.home {
        paths.push(home.join(".claude").join("settings.json"));
    }
    for path in paths {
        let Some(value) = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
            continue;
        };
        for key in ["allow", "ask", "deny"] {
            let set = if key == "deny" { &mut denied } else { &mut allowed };
            for rule in value["permissions"][key].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if let Some(rest) = rule.strip_prefix("mcp__") {
                    set.insert(rest.split("__").next().unwrap_or(rest).to_owned());
                }
            }
        }
    }
    (allowed, denied)
}

fn reports(project: &Project, state: &State) -> Vec<Report> {
    let (allowed, denied) = user_rules(project);
    let mut names: BTreeSet<&String> = state.off.iter().collect();
    for file in state.files.values() {
        names.extend(&file.listed);
        names.extend(file.calls.keys());
    }
    let mut out: Vec<Report> = names
        .into_iter()
        .map(|server| {
            let calls = state.files.values().filter_map(|f| f.calls.get(server)).sum();
            let listed = || state.files.values().filter(|f| f.session && f.listed.contains(server));
            let sessions = listed().count();
            let first = listed().map(|f| f.first_ts).filter(|ts| *ts > 0).min();
            let days = first.map_or(0, |ts| project.now.saturating_sub(ts) / DAY);
            let status = if state.off.contains(server) {
                "off"
            } else if is_protected(server) {
                "protected"
            } else if denied.contains(server) {
                "denied-by-user"
            } else if calls > 0 {
                "used"
            } else if allowed.contains(server) {
                "allowed"
            } else if state.keep.get(server).is_some_and(|until| *until > project.now) {
                "kept"
            } else if days >= MIN_DAYS && sessions >= MIN_SESSIONS {
                "unused"
            } else {
                "watching"
            };
            let info = state.servers.get(server);
            Report {
                server: server.clone(),
                label: info.and_then(|i| i.label.clone()),
                calls,
                sessions,
                days,
                tool_text_chars: info.map_or(0, |i| i.chars),
                status,
            }
        })
        .collect();
    out.sort_by(|a, b| b.calls.cmp(&a.calls).then(b.tool_text_chars.cmp(&a.tool_text_chars)));
    out
}

// ---------------------------------------------------------------------------------------------
// Settings file

/// JSON object that keeps key order and the exact text of values it does not touch.
#[derive(Default)]
struct RawObject(Vec<(String, Box<RawValue>)>);

impl RawObject {
    fn get(&self, key: &str) -> Option<&RawValue> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_ref())
    }

    fn set(&mut self, key: &str, text: String) -> Result<()> {
        let raw = RawValue::from_string(text)?;
        match self.0.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = raw,
            None => self.0.push((key.to_owned(), raw)),
        }
        Ok(())
    }

    fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }

    /// Text for an object nested `depth` levels deep; values are copied as they are.
    fn render(&self, depth: usize) -> Result<String> {
        let entries = self
            .0
            .iter()
            .map(|(key, value)| Ok(format!("{}: {}", serde_json::to_string(key)?, value.get())))
            .collect::<Result<Vec<_>>>()?;
        Ok(render_block('{', &entries, '}', depth))
    }
}

impl<'de> Deserialize<'de> for RawObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RawObject;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<RawObject, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry::<String, Box<RawValue>>()? {
                    out.push(entry);
                }
                Ok(RawObject(out))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

fn render_block(open: char, entries: &[String], close: char, depth: usize) -> String {
    if entries.is_empty() {
        return format!("{open}{close}");
    }
    let pad = "  ".repeat(depth);
    let inner = format!("\n{pad}  ");
    format!("{open}{inner}{}\n{pad}{close}", entries.join(&format!(",{inner}")))
}

struct Settings {
    top: RawObject,
    permissions: RawObject,
    deny: Vec<Value>,
}

fn load_settings(path: &Path) -> Result<Option<Settings>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.file_type().is_file() || meta.len() > MAX_SETTINGS_BYTES {
        return Err(invalid("settings.local.json is not a regular file under 1 MiB").into());
    }
    let mut text = String::new();
    File::open(path)?.read_to_string(&mut text)?;
    let top: RawObject = serde_json::from_str(&text)?;
    let permissions: RawObject = match top.get("permissions") {
        Some(raw) => serde_json::from_str(raw.get())?,
        None => RawObject::default(),
    };
    let deny = match permissions.get("deny") {
        Some(raw) => serde_json::from_str(raw.get())?,
        None => Vec::new(),
    };
    Ok(Some(Settings { top, permissions, deny }))
}

fn rule(server: &str) -> Value {
    json!(format!("mcp__{server}"))
}

/// `tidy` also removes a file that cctx created once nothing is left in it.
fn save_settings(project: &Project, state: &mut State, mut settings: Settings, tidy: bool) -> Result<()> {
    let path = project.settings_path();
    if settings.deny.is_empty() {
        settings.permissions.remove("deny");
    } else {
        let rules: Vec<String> = settings.deny.iter().map(Value::to_string).collect();
        settings.permissions.set("deny", render_block('[', &rules, ']', 2))?;
    }
    if settings.permissions.0.is_empty() {
        settings.top.remove("permissions");
    } else {
        settings.top.set("permissions", settings.permissions.render(1)?)?;
    }
    if tidy && settings.top.0.is_empty() && state.created_file {
        fs::remove_file(&path)?;
        state.created_file = false;
        if std::mem::take(&mut state.created_dir) {
            // Fails, as intended, when something else was put there meanwhile.
            let _ = fs::remove_dir(project.root.join(".claude"));
        }
        if std::mem::take(&mut state.excluded) {
            edit_git_exclude(&project.root, false);
        }
        return Ok(());
    }
    let mut text = settings.top.render(0)?;
    text.push('\n');
    write_atomic(&path, text.as_bytes())
}

/// Forget servers whose entry the user removed, and leave those on from now.
fn reconcile(project: &Project, state: &mut State) -> Result<()> {
    if state.off.is_empty() && !state.created_file {
        return Ok(());
    }
    let settings = load_settings(&project.settings_path())?;
    if state.off.is_empty() {
        // Left empty by a prompt that switched the last server back on.
        return match settings {
            Some(settings) if settings.top.0.is_empty() => save_settings(project, state, settings, true),
            _ => Ok(()),
        };
    }
    let present = |server: &String| settings.as_ref().is_some_and(|s| s.deny.contains(&rule(server)));
    let gone: Vec<String> = state.off.iter().filter(|s| !present(s)).cloned().collect();
    for server in gone {
        state.off.remove(&server);
        state.keep.insert(server, project.now + KEEP_SECS);
    }
    Ok(())
}

/// Returns the servers whose entry was added; one the user already denied is left as theirs.
fn switch_off(project: &Project, state: &mut State, servers: &[String]) -> Result<Vec<String>> {
    let path = project.settings_path();
    let loaded = load_settings(&path)?;
    let is_new = loaded.is_none();
    let mut settings = loaded.unwrap_or(Settings {
        top: RawObject::default(),
        permissions: RawObject::default(),
        deny: Vec::new(),
    });
    let added: Vec<String> = servers
        .iter()
        .filter(|s| !settings.deny.contains(&rule(s)))
        .cloned()
        .collect();
    if added.is_empty() {
        return Ok(added);
    }
    settings.deny.extend(added.iter().map(|s| rule(s)));
    if is_new {
        let dir = project.root.join(".claude");
        if !dir.exists() {
            fs::create_dir(&dir)?;
            state.created_dir = true;
        }
        state.created_file = true;
        state.excluded = edit_git_exclude(&project.root, true);
    }
    save_settings(project, state, settings, true)?;
    for server in &added {
        state.off.insert(server.clone());
        state.keep.remove(server);
    }
    Ok(added)
}

/// Removes only entries that cctx added. Returns the servers switched back on.
fn switch_on(
    project: &Project,
    state: &mut State,
    servers: &[String],
    keep_secs: u64,
    tidy: bool,
) -> Result<Vec<String>> {
    let ours: Vec<String> = servers.iter().filter(|s| state.off.contains(*s)).cloned().collect();
    if !ours.is_empty()
        && let Some(mut settings) = load_settings(&project.settings_path())?
    {
        settings.deny.retain(|entry| !ours.iter().any(|s| *entry == rule(s)));
        save_settings(project, state, settings, tidy)?;
    }
    for server in &ours {
        state.off.remove(server);
    }
    for server in servers {
        state.keep.insert(server.clone(), project.now + keep_secs);
    }
    Ok(ours)
}

/// Keep a settings file that cctx created out of `git status`. Returns true when a line was added.
fn edit_git_exclude(root: &Path, add: bool) -> bool {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
    };
    if add && git(&["check-ignore", "-q", EXCLUDE_LINE]).is_none_or(|o| o.status.code() != Some(1)) {
        return false; // already ignored, not a repository, or no git
    }
    // Patterns in `info/exclude` start at the top of the checkout, which may be above `root`.
    let line = git(&["rev-parse", "--show-prefix"])
        .map(|o| format!("{}{EXCLUDE_LINE}", String::from_utf8_lossy(&o.stdout).trim_end()))
        .unwrap_or_else(|| EXCLUDE_LINE.to_owned());
    let Some(path) = git(&["rev-parse", "--git-path", "info/exclude"])
        .filter(|o| o.status.success())
        .map(|o| root.join(String::from_utf8_lossy(&o.stdout).trim_end()))
    else {
        return false;
    };
    let text = fs::read_to_string(&path).unwrap_or_default();
    let updated = if add {
        let gap = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
        format!("{text}{gap}{line}\n")
    } else {
        text.lines().filter(|l| *l != line).map(|l| format!("{l}\n")).collect()
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    write_atomic(&path, updated.as_bytes()).is_ok()
}

// ---------------------------------------------------------------------------------------------
// Prompt matching

fn has_word(text: &str, word: &str) -> bool {
    if !word.is_ascii() {
        return text.contains(word);
    }
    text.match_indices(word).any(|(at, _)| {
        let edge = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric());
        edge(text[..at].chars().next_back()) && edge(text[at + word.len()..].chars().next())
    })
}

fn prompt_needs(prompt: &str, server: &str, info: Option<&ServerInfo>) -> bool {
    let prompt = prompt.to_lowercase();
    let label = info.and_then(|i| i.label.as_deref()).unwrap_or_default().to_lowercase();
    let name = server.to_lowercase();
    if prompt.contains(&name) || (!label.is_empty() && prompt.contains(&label)) {
        return true;
    }
    // The CLI calls the same connector `claude_ai_Claude_Docs`.
    let spaced = name.replace('_', " ");
    let mut hints = HINTS
        .iter()
        .filter(|(key, _)| spaced.contains(key) || label.contains(key))
        .peekable();
    if hints.peek().is_some() {
        // Words cut out of its name and tools ("docs", "left", "request") would match any prompt.
        return hints.any(|(_, words)| words.iter().any(|w| has_word(&prompt, w)));
    }
    let words = |text: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 4 && !GENERIC_WORDS.contains(w) && !w.chars().any(|c| c.is_ascii_digit()))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    words(&name)
        .into_iter()
        .chain(words(&label))
        .chain(info.into_iter().flat_map(|i| &i.tools).flat_map(|t| words(&t.to_lowercase())))
        .any(|w| has_word(&prompt, &w))
}

fn display(server: &str, info: Option<&ServerInfo>) -> String {
    match info.and_then(|i| i.label.as_deref()) {
        Some(label) => format!("{server} ({label})"),
        None => server.to_owned(),
    }
}

fn display_all(state: &State, servers: &[String]) -> String {
    servers
        .iter()
        .map(|s| display(s, state.servers.get(s)))
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------------------------
// Hooks

/// What a hook adds to its response.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct HookNote {
    /// Text for the model.
    pub context: Option<String>,
    /// Text for the user.
    pub message: Option<String>,
}

impl HookNote {
    /// Both notes, each text once.
    fn join(self, other: Self) -> Self {
        let both = |a: Option<String>, b: Option<String>| match (a, b) {
            (Some(a), Some(b)) if a != b => Some(format!("{a}\n{b}")),
            (a, b) => a.or(b),
        };
        Self { context: both(self.context, other.context), message: both(self.message, other.message) }
    }
}

fn hook_project(payload: &Value) -> Option<Project> {
    let root = std::env::var_os("CLAUDE_PROJECT_DIR")
        .map(PathBuf::from)
        .or_else(|| payload["cwd"].as_str().map(PathBuf::from))?;
    let transcripts = payload["transcript_path"].as_str().and_then(|p| Path::new(p).parent());
    Project::new(&root, transcripts.map(Path::to_path_buf)).ok()
}

/// `SessionStart`: count use, then switch off servers that meet the unused rule.
pub(crate) fn on_session_start(payload: &Value) -> HookNote {
    let fresh = matches!(payload["source"].as_str(), None | Some("startup" | "clear"));
    match (mode(), hook_project(payload)) {
        (mode, Some(project)) if mode != Mode::Off => {
            let shared = project.shared();
            if let Some(shared) = &shared {
                let _ = adopt(&project, shared);
            }
            let note = session_start(&project, mode, fresh, HOOK_SCAN_BUDGET).unwrap_or_default();
            match shared {
                // Only names what is off there; the main checkout counts its own sessions.
                Some(shared) => note.join(session_start(&shared, mode, false, HOOK_SCAN_BUDGET).unwrap_or_default()),
                None => note,
            }
        }
        _ => HookNote::default(),
    }
}

/// A new worktree can start with a copy of the main checkout's local settings. Treat the entries cctx
/// wrote there as ours here too, so that a prompt can remove them.
fn adopt(project: &Project, shared: &Project) -> Result<()> {
    let theirs = shared.load_state();
    let known = project.load_state();
    if theirs.off.iter().all(|s| known.off.contains(s)) {
        return Ok(());
    }
    let Some(settings) = load_settings(&project.settings_path())? else {
        return Ok(());
    };
    project.with_state(|state| {
        for server in theirs.off.iter().filter(|s| settings.deny.contains(&rule(s))) {
            state.off.insert(server.clone());
            if let Some(info) = theirs.servers.get(server) {
                state.servers.entry(server.clone()).or_insert_with(|| info.clone());
            }
        }
        Ok(())
    })
}

fn session_start(project: &Project, mode: Mode, fresh: bool, budget: Duration) -> Result<HookNote> {
    project.with_state(|state| {
        reconcile(project, state)?;
        let mut note = HookNote::default();
        if fresh && !state.paused && scan(project, state, budget) {
            let unused: Vec<String> = reports(project, state)
                .into_iter()
                .filter(|r| r.status == "unused")
                .map(|r| r.server)
                .collect();
            if mode == Mode::Auto {
                let added = switch_off(project, state, &unused)?;
                if !added.is_empty() {
                    note.message = Some(format!(
                        "cctx switched off MCP servers this project never used: {}. They come back when a prompt needs them; undo with `cctx mcp-servers undo`.",
                        display_all(state, &added)
                    ));
                }
            } else if unused.iter().any(|s| !state.announced.contains(s)) {
                note.message = Some(format!(
                    "MCP servers this project never used: {}. Switch them off with `cctx mcp-servers apply`.",
                    display_all(state, &unused)
                ));
                state.announced.extend(unused);
            }
        }
        if !state.off.is_empty() {
            let off: Vec<String> = state.off.iter().cloned().collect();
            note.context = Some(format!(
                "MCP servers switched off here by cctx because the project never used them: {}. If the task needs one, run `cctx mcp-servers on <server>`; its tools return on the next request.",
                display_all(state, &off)
            ));
        }
        Ok(note)
    })
}

/// `UserPromptSubmit`: switch a server back on when the prompt needs it.
pub(crate) fn on_prompt(payload: &Value) -> HookNote {
    let Some(prompt) = payload["prompt"].as_str() else {
        return HookNote::default();
    };
    match hook_project(payload) {
        Some(project) if mode() != Mode::Off => {
            let mut note = prompt_submit(&project, prompt).unwrap_or_default();
            if let Some(shared) = project.shared() {
                note = note.join(prompt_submit(&shared, prompt).unwrap_or_default());
            }
            if note.context.is_some() {
                std::thread::sleep(APPLY_WAIT);
            }
            note
        }
        _ => HookNote::default(),
    }
}

/// How to load a server's tools again. Names only: loading all of a large server costs ~24K tokens.
fn load_hint(server: &str, info: Option<&ServerInfo>) -> String {
    match info.map(|i| &i.tools) {
        Some(tools) if (1..=60).contains(&tools.len()) => {
            let names: Vec<&str> = tools.iter().map(String::as_str).collect();
            format!("mcp__{server}__{{{}}}", names.join(","))
        }
        _ => format!("mcp__{server}__* (search \"{server}\")"),
    }
}

fn prompt_submit(project: &Project, prompt: &str) -> Result<HookNote> {
    // Runs on every prompt: decide from an unlocked read, lock only to change something.
    let state = project.load_state();
    let needed: Vec<String> = state
        .off
        .iter()
        .filter(|s| prompt_needs(prompt, s, state.servers.get(*s)))
        .cloned()
        .collect();
    if needed.is_empty() {
        return Ok(HookNote::default());
    }
    project.with_state(|state| {
        let on = switch_on(project, state, &needed, PROMPT_KEEP_SECS, false)?;
        if on.is_empty() {
            return Ok(HookNote::default());
        }
        let names = display_all(state, &on);
        Ok(HookNote {
            context: Some(format!(
                "cctx switched MCP servers back on for this prompt: {names}. Their tools are available again; ignore the earlier notice that they are not. If the task needs them, first call ToolSearch with \"select:<full names>\", only for the tools you will use, from: {}. If it finds nothing, make any other tool call and search once more.",
                on.iter().map(|s| load_hint(s, state.servers.get(s))).collect::<Vec<_>>().join("; ")
            )),
            message: Some(format!("cctx switched MCP servers back on: {names}")),
        })
    })
}

// ---------------------------------------------------------------------------------------------
// CLI

pub fn run(root: &Path, command: &McpServersCommand) -> Result<String> {
    let project = Project::new(root, None)?;
    if let (McpServersCommand::On { servers }, Some(shared)) = (command, project.shared()) {
        return on_with_shared(&project, &shared, servers);
    }
    run_in(&project, command)
}

/// `on` in a worktree or subfolder: a server is back only when neither folder denies it.
fn on_with_shared(project: &Project, shared: &Project, servers: &[String]) -> Result<String> {
    adopt(project, shared)?;
    let state = shared.load_state();
    let there: Vec<String> = servers
        .iter()
        .filter_map(|s| resolve(&state, std::slice::from_ref(s)).ok()?.pop())
        .filter(|s| state.off.contains(s))
        .collect();
    let here = run_in(project, &McpServersCommand::On { servers: servers.to_vec() });
    if there.is_empty() {
        return here;
    }
    let on = shared.with_state(|state| {
        let on = switch_on(shared, state, &there, KEEP_SECS, true)?;
        Ok(display_all(state, &on))
    })?;
    Ok(format!("switched on: {on} (in {} too)", shared.root.display()))
}

fn run_in(project: &Project, command: &McpServersCommand) -> Result<String> {
    project.with_state(|state| {
        reconcile(project, state)?;
        if !scan(project, state, CLI_SCAN_BUDGET) {
            return Err(invalid("transcript scan did not finish; run the command again to continue").into());
        }
        match command {
            McpServersCommand::Status { json } => {
                let rows = reports(project, state);
                if *json {
                    return Ok(serde_json::to_string_pretty(&json!({
                        "root": project.root,
                        "paused": state.paused,
                        "rule": { "min_days": MIN_DAYS, "min_sessions": MIN_SESSIONS },
                        "servers": rows,
                    }))?);
                }
                Ok(format_status(state, &rows))
            }
            McpServersCommand::Apply => {
                state.paused = false;
                let unused: Vec<String> = reports(project, state)
                    .into_iter()
                    .filter(|r| r.status == "unused")
                    .map(|r| r.server)
                    .collect();
                let added = switch_off(project, state, &unused)?;
                Ok(if added.is_empty() {
                    format!("nothing to switch off: no server was offered for {MIN_DAYS}+ days in {MIN_SESSIONS}+ sessions without a call")
                } else {
                    format!("switched off: {}", display_all(state, &added))
                })
            }
            McpServersCommand::Off { servers } => {
                let servers = resolve(state, servers)?;
                if let Some(server) = servers.iter().find(|s| is_protected(s)) {
                    return Err(invalid(format!("{server} is protected and stays on")).into());
                }
                let added = switch_off(project, state, &servers)?;
                Ok(if added.is_empty() {
                    "no change: already switched off".to_owned()
                } else {
                    format!("switched off: {}", display_all(state, &added))
                })
            }
            McpServersCommand::On { servers } => {
                let servers = resolve(state, servers)?;
                let on = switch_on(project, state, &servers, KEEP_SECS, true)?;
                Ok(if on.is_empty() {
                    format!("not switched off by cctx; kept on for 14 days: {}", display_all(state, &servers))
                } else {
                    format!("switched on: {}", display_all(state, &on))
                })
            }
            McpServersCommand::Undo => {
                let off: Vec<String> = state.off.iter().cloned().collect();
                let on = switch_on(project, state, &off, KEEP_SECS, true)?;
                state.paused = true;
                let what = if on.is_empty() { "nothing was switched off".to_owned() } else { format!("switched on: {}", display_all(state, &on)) };
                Ok(format!("{what}; automatic switching is paused here until `cctx mcp-servers apply`"))
            }
        }
    })
}

/// Accept a server name or its connector label.
fn resolve(state: &State, names: &[String]) -> Result<Vec<String>> {
    if names.is_empty() {
        return Err(invalid("name at least one server; see `cctx mcp-servers status`").into());
    }
    names
        .iter()
        .map(|name| {
            if state.off.contains(name) || state.servers.contains_key(name) {
                return Ok(name.clone());
            }
            state
                .servers
                .iter()
                .find(|(_, i)| i.label.as_deref().is_some_and(|l| l.eq_ignore_ascii_case(name)))
                .map(|(server, _)| server.clone())
                .ok_or_else(|| invalid(format!("unknown MCP server: {name}; see `cctx mcp-servers status`")).into())
        })
        .collect()
}

fn format_status(state: &State, rows: &[Report]) -> String {
    let mut out = format!(
        "rule: off after {MIN_DAYS}+ days and {MIN_SESSIONS}+ sessions without a call{}\n",
        if state.paused { " (paused here; resume with `cctx mcp-servers apply`)" } else { "" }
    );
    out.push_str("  calls sessions days tool-text  status          server\n");
    for r in rows {
        out.push_str(&format!(
            "{:>7} {:>8} {:>4} {:>9}  {:<15} {}\n",
            r.calls,
            r.sessions,
            r.days,
            r.tool_text_chars,
            r.status,
            display(&r.server, state.servers.get(&r.server))
        ));
    }
    out.pop();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    struct Fixture {
        _tmp: tempfile::TempDir,
        project: Project,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let path = tmp.path().join(name);
            fs::create_dir_all(&path).unwrap();
            path
        };
        let project = Project {
            root: dir("repo"),
            transcripts: dir("transcripts"),
            state_dir: dir("state"),
            home: Some(dir("home")),
            now: NOW,
        };
        Fixture { _tmp: tmp, project }
    }

    fn iso(ts: u64) -> String {
        // Only the day matters to the rule; 1_800_000_000 is 2027-01-15T08:00:00Z.
        let days = (NOW - ts) / DAY;
        format!("2027-01-{:02}T08:00:00.000Z", 15 - days)
    }

    /// `n` sessions, `days` ago, offering computer-use, a UUID connector and cctx; one calls chrome.
    fn sessions(p: &Project, n: usize, days: u64) {
        for i in 0..n {
            let ts = iso(NOW - days * DAY);
            let lines = [
                json!({"type":"attachment","timestamp":ts,"attachment":{"type":"deferred_tools_delta",
                    "addedNames":["mcp__computer-use__left_click","mcp__computer-use__zoom","mcp__1a59__export","mcp__claude-in-chrome__navigate","mcp__code-context__code_sync","mcp__ccd_pr__bind_pr"],
                    "addedLines":["mcp__computer-use__left_click","mcp__computer-use__zoom"]}}),
                json!({"type":"attachment","timestamp":ts,"attachment":{"type":"mcp_instructions_delta",
                    "addedNames":["1a59"],"addedBlocks":["## 1a59\nThis connector is named \"Claude Docs\", whatever"]}}),
                json!({"type":"assistant","timestamp":ts,"message":{"content":[{"type":"tool_use","name":"mcp__claude-in-chrome__navigate","input":{}}]}}),
                json!({"type":"user","timestamp":ts,"message":{"content":"the text \"mcp__computer-use__zoom\" is not a call"}}),
            ];
            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            fs::write(p.transcripts.join(format!("s{days}-{i}.jsonl")), text).unwrap();
        }
    }

    fn start(p: &Project) -> HookNote {
        session_start(p, Mode::Auto, true, CLI_SCAN_BUDGET).unwrap()
    }

    fn settings(p: &Project) -> Option<Value> {
        fs::read(p.settings_path()).ok().map(|b| serde_json::from_slice(&b).unwrap())
    }

    #[test]
    fn short_history_changes_nothing() {
        let f = fixture();
        sessions(&f.project, 12, 6);
        assert_eq!(start(&f.project), HookNote::default());
        assert_eq!(settings(&f.project), None);
        let f = fixture();
        sessions(&f.project, 9, 8);
        assert_eq!(start(&f.project), HookNote::default());
        assert_eq!(settings(&f.project), None);
    }

    #[test]
    fn unused_servers_go_off_and_rerun_is_stable() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        let note = start(&f.project);
        let message = note.message.unwrap();
        assert!(message.contains("1a59 (Claude Docs)") && message.contains("computer-use"));
        assert!(!message.contains("ccd_pr") && !message.contains("code-context") && !message.contains("chrome"));
        let want = json!({"permissions":{"deny":["mcp__computer-use","mcp__1a59"]}});
        assert_eq!(settings(&f.project), Some(want.clone()));
        // Second start: no new message, the model is still told, the file is unchanged.
        let again = start(&f.project);
        assert_eq!(again.message, None);
        assert!(again.context.unwrap().contains("computer-use"));
        assert_eq!(settings(&f.project), Some(want));
    }

    #[test]
    fn recommend_mode_only_announces_once() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        let run = || session_start(&f.project, Mode::Recommend, true, CLI_SCAN_BUDGET).unwrap();
        assert!(run().message.unwrap().contains("cctx mcp-servers apply"));
        assert_eq!(run(), HookNote::default());
        assert_eq!(settings(&f.project), None);
    }

    #[test]
    fn prompt_switches_only_the_needed_server_on_and_keeps_it() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        start(&f.project);
        assert_eq!(prompt_submit(&f.project, "테스트를 고쳐줘").unwrap(), HookNote::default());
        let note = prompt_submit(&f.project, "데스크톱 앱 화면 캡처해줘").unwrap();
        assert!(note.context.unwrap().contains("mcp__computer-use__{left_click,zoom}"));
        assert_eq!(settings(&f.project), Some(json!({"permissions":{"deny":["mcp__1a59"]}})));
        start(&f.project);
        assert_eq!(settings(&f.project), Some(json!({"permissions":{"deny":["mcp__1a59"]}})));
        let keep = f.project.load_state().keep["computer-use"];
        assert_eq!(keep, f.project.now + PROMPT_KEEP_SECS, "a guess does not hold for two weeks");
        assert!(prompt_submit(&f.project, "put it in Claude Docs").unwrap().message.is_some());
        assert_eq!(settings(&f.project), Some(json!({})), "rewritten, because a deleted file is noticed later");
        start(&f.project);
        assert!(!f.project.root.join(".claude").exists(), "files cctx created are removed");
    }

    #[test]
    fn user_entries_order_and_format_survive_apply_and_undo() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        fs::create_dir(f.project.root.join(".claude")).unwrap();
        let original = "{\n  \"zeta\": { \"b\":1, \"a\":2 },\n  \"permissions\": {\n    \"deny\": [\n      \"mcp__1a59\",\n      \"Read(.env)\"\n    ],\n    \"allow\": [\n      \"Bash(ls)\",\n      \"Bash(pwd)\"\n    ]\n  },\n  \"alpha\": true\n}\n";
        fs::write(f.project.settings_path(), original).unwrap();
        start(&f.project);
        let text = fs::read_to_string(f.project.settings_path()).unwrap();
        assert!(text.contains("\"zeta\": { \"b\":1, \"a\":2 }"));
        assert_eq!(
            settings(&f.project).unwrap()["permissions"]["deny"],
            json!(["mcp__1a59", "Read(.env)", "mcp__computer-use"])
        );
        run_in(&f.project, &McpServersCommand::Undo).unwrap();
        assert_eq!(fs::read_to_string(f.project.settings_path()).unwrap(), original);
        assert_eq!(start(&f.project), HookNote::default(), "undo pauses automatic switching");
        assert_eq!(fs::read_to_string(f.project.settings_path()).unwrap(), original);
    }

    #[test]
    fn entry_removed_by_the_user_is_not_added_again() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        start(&f.project);
        fs::write(f.project.settings_path(), "{\"permissions\":{\"deny\":[\"mcp__1a59\"]}}").unwrap();
        start(&f.project);
        assert_eq!(settings(&f.project).unwrap()["permissions"]["deny"], json!(["mcp__1a59"]));
    }

    #[test]
    fn invalid_settings_are_left_alone() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        fs::create_dir(f.project.root.join(".claude")).unwrap();
        for broken in ["{ not json", "{\"permissions\": []}", "[]"] {
            fs::write(f.project.settings_path(), broken).unwrap();
            assert!(session_start(&f.project, Mode::Auto, true, CLI_SCAN_BUDGET).is_err());
            assert_eq!(fs::read_to_string(f.project.settings_path()).unwrap(), broken);
        }
    }

    #[test]
    fn allowed_and_called_servers_stay_on_and_scan_resumes() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        let home = f.project.home.clone().unwrap().join(".claude");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("settings.json"), r#"{"permissions":{"allow":["mcp__1a59__export"]}}"#).unwrap();
        run_in(&f.project, &McpServersCommand::Status { json: true }).unwrap();
        // A subagent call appended after the first scan counts.
        let sub = f.project.transcripts.join("s8-0/subagents");
        fs::create_dir_all(&sub).unwrap();
        let call = json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__computer-use__zoom"}]}});
        fs::write(sub.join("a.jsonl"), format!("{call}\n{{\"type\":\"assis")).unwrap();
        assert_eq!(start(&f.project), HookNote::default());
        let state = f.project.load_state();
        let status = |name: &str| reports(&f.project, &state).into_iter().find(|r| r.server == name).unwrap().status;
        assert_eq!(status("computer-use"), "used");
        assert_eq!(status("1a59"), "allowed");
        assert_eq!(status("code-context"), "protected");
        assert_eq!(status("ccd_pr"), "protected");
    }

    #[test]
    fn unfinished_scan_never_decides() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        assert_eq!(session_start(&f.project, Mode::Auto, true, Duration::ZERO).unwrap(), HookNote::default());
        assert_eq!(settings(&f.project), None);
    }

    #[test]
    fn manual_off_on_accepts_labels_and_refuses_protected() {
        let f = fixture();
        sessions(&f.project, 1, 0);
        let off = |s: &str| run_in(&f.project, &McpServersCommand::Off { servers: vec![s.into()] });
        assert!(off("claude docs").unwrap().contains("1a59"));
        assert!(off("code-context").is_err());
        assert!(off("nope").is_err());
        run_in(&f.project, &McpServersCommand::On { servers: vec!["1a59".into()] }).unwrap();
        assert_eq!(settings(&f.project), None);
    }

    #[test]
    fn created_settings_file_is_hidden_from_git_until_undo() {
        let f = fixture();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&f.project.root).args(args).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"]);
        let exclude = f.project.root.join(".git/info/exclude");
        let before = fs::read_to_string(&exclude).unwrap_or_default();
        sessions(&f.project, 10, 8);
        start(&f.project);
        assert!(f.project.settings_path().exists());
        assert_eq!(git(&["status", "--porcelain"]), "");
        run_in(&f.project, &McpServersCommand::Undo).unwrap();
        assert_eq!(fs::read_to_string(&exclude).unwrap_or_default(), before);
    }

    /// The fixture's repository with a linked worktree, and the worktree as a project.
    fn worktree(f: &Fixture) -> Project {
        let run = |args: &[&str]| {
            let ok = std::process::Command::new("git").arg("-C").arg(&f.project.root).args(args).output().unwrap();
            assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
        };
        run(&["init", "-q"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "a"]);
        let tree = f.project.root.parent().unwrap().join("tree");
        run(&["worktree", "add", "-q", tree.to_str().unwrap()]);
        f.project.at(&fs::canonicalize(tree).unwrap())
    }

    impl Project {
        fn at(&self, root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
                transcripts: self.transcripts.clone(),
                state_dir: self.state_dir.clone(),
                home: self.home.clone(),
                now: self.now,
            }
        }
    }

    #[test]
    fn worktrees_and_subfolders_find_the_main_checkout() {
        let f = fixture();
        assert!(f.project.shared().is_none(), "not a repository");
        let tree = worktree(&f);
        let main = fs::canonicalize(&f.project.root).unwrap();
        assert!(f.project.shared().is_none());
        assert_eq!(fs::canonicalize(tree.shared().unwrap().root).unwrap(), main);
        let sub = f.project.root.join("sub");
        fs::create_dir(&sub).unwrap();
        assert_eq!(fs::canonicalize(f.project.at(&sub).shared().unwrap().root).unwrap(), main);
    }

    #[test]
    fn a_worktree_switches_on_what_the_main_checkout_switched_off() {
        let f = fixture();
        sessions(&f.project, 10, 8);
        let tree = worktree(&f);
        start(&f.project);
        // The worktree starts with a copy of the main settings.
        fs::create_dir(tree.root.join(".claude")).unwrap();
        fs::copy(f.project.settings_path(), tree.settings_path()).unwrap();
        let shared = tree.shared().unwrap();
        adopt(&tree, &shared).unwrap();
        let prompt = "데스크톱 앱 화면 캡처해줘";
        let note = prompt_submit(&tree, prompt).unwrap().join(prompt_submit(&shared, prompt).unwrap());
        assert_eq!(note.message.unwrap().lines().count(), 1, "the same text is not repeated");
        let left = Some(json!({"permissions":{"deny":["mcp__1a59"]}}));
        assert_eq!((settings(&tree), settings(&f.project)), (left.clone(), left));
        // The command does the same, also by connector label.
        let out = on_with_shared(&tree, &shared, &["claude docs".into()]).unwrap();
        assert!(out.contains("1a59"), "{out}");
        assert_eq!(settings(&f.project), None);
        assert!(settings(&tree).is_none_or(|s| s == json!({})));
    }

    #[test]
    fn settings_in_a_subfolder_are_hidden_from_git() {
        let f = fixture();
        worktree(&f);
        let sub = f.project.at(&f.project.root.join("sub"));
        fs::create_dir(&sub.root).unwrap();
        sessions(&sub, 10, 8);
        start(&sub);
        assert!(sub.settings_path().exists());
        let out = std::process::Command::new("git")
            .arg("-C").arg(&f.project.root).args(["status", "--porcelain"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }

    #[test]
    fn ascii_words_match_whole_words_only() {
        assert!(has_word("take a screenshot.", "screenshot"));
        assert!(!has_word("screenshots_dir2", "screenshots_dir"));
        assert!(!prompt_needs("fix the parser", "computer-use", None));
        assert!(prompt_needs("차트로 보여줘", "easel", None));
        assert!(prompt_needs("공유 문서로 만들어줘", "claude_ai_Claude_Docs", None));
    }

    #[test]
    fn words_about_the_product_do_not_switch_a_server_on() {
        let info = |label: Option<&str>, tools: &[&str]| ServerInfo {
            label: label.map(str::to_owned),
            tools: tools.iter().map(|t| (*t).to_owned()).collect(),
            chars: 0,
        };
        let computer = info(None, &["left_click", "request_access", "screenshot"]);
        let docs = info(Some("Claude Docs"), &["batch", "export"]);
        let artifacts = info(None, &["db_rules_get", "read_comments"]);
        for prompt in [
            "화면에 표시할 영역이 겹치거나 깨질 것 같은데?",
            "move the button to the left and request a review",
            "대시보드 화면을 공유하는 링크를 고쳐줘",
            "export the rules in docs/roadmap and read the comments",
            "콘솔 화면 캡처와 함께 매뉴얼을 작성해줘",
            "시험용 화면 캡처는 저장소 밖에만 두고, 매뉴얼 스크린샷을 교체합니다",
            "found while capturing a screenshot of the deployed console",
        ] {
            assert!(!prompt_needs(prompt, "computer-use", Some(&computer)), "{prompt}");
            assert!(!prompt_needs(prompt, "1a59", Some(&docs)), "{prompt}");
            assert!(!prompt_needs(prompt, "claude-artifacts", Some(&artifacts)), "{prompt}");
        }
        assert!(prompt_needs("take a screenshot of my screen", "computer-use", Some(&computer)));
        assert!(prompt_needs("내 화면을 캡처해줘", "computer-use", Some(&computer)));
        assert!(prompt_needs("Claude Docs에 정리해줘", "1a59", Some(&docs)));
        assert!(prompt_needs("아티팩트로 만들어줘", "claude-artifacts", Some(&artifacts)));
        // A server without its own word list is still found by its name and tools.
        let tracker = info(None, &["create_ticket"]);
        assert!(prompt_needs("open a ticket", "acme", Some(&tracker)));
    }
}
