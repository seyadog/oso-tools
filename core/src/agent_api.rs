//! What an AI agent can ask of oso, and how each request is answered: who may do what (`policy`), the person's
//! say (`approvals`), the record (`audit`), and the running of the commands. The agent's side is `mcp`.
//!
//! Rules that hold for every tool:
//! * no tool ever returns a secret: what comes out of a program is blanked of every secret the vault holds;
//! * a request comes from inside an oso terminal (the background server checked its token) and names which one;
//! * anything that is not a plain read asks the person, naming the pane, the host and the exact command.

use crate::approvals::{ApprovalRequest, Approvals, Decision};
use crate::audit::{Audit, Entry};
use crate::connect::{self, LOCAL};
use crate::daemon::AgentCall;
use crate::engine::Engine;
use crate::jobs::Job;
use crate::policy::{self, AiPolicy, Verdict};
use crate::session::SpawnOpts;
use crate::spaces::Space;
use crate::transfer;
use crate::store::{EnvKind, Server};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// How much of a program's output an agent gets (each of stdout and stderr).
const MAX_OUTPUT: usize = 64 * 1024;
/// How long the person has to answer.
/// How long an agent waits for the person to answer: they may be away while it works (up to 45 minutes).
const APPROVAL_WAIT: Duration = Duration::from_secs(45 * 60);
/// How long "allow for an hour" lasts.
const GRANT: Duration = Duration::from_secs(3600);
const UNLOCK_WAIT: Duration = Duration::from_secs(180);
const DEFAULT_TIMEOUT: u64 = 60;
const MAX_TIMEOUT: u64 = 1800;
/// A file transfer may take longer than a command.
const TRANSFER_TIMEOUT: u64 = 600;
const MAX_TRANSFER_TIMEOUT: u64 = 3600;
/// Past this many servers `oso_context` gives names only and says to search.
const MANY_SERVERS: usize = 25;

pub struct Handler {
    engine: Arc<Mutex<Engine>>,
    approvals: Arc<Approvals>,
    audit: Audit,
    /// The program that runs a command as root (the tests give another one).
    pub sudo_program: String,
    /// Numbers the requests (the time it started, in ms, then one more each), so that the lines of one request in
    /// the audit log can be put together.
    next_id: AtomicU64,
    /// Servers the person allowed for a while ("Allow for 1 hour"): server id → when it ends.
    grants: Mutex<std::collections::HashMap<u64, Instant>>,
    /// Called when a request finds the vault locked: the app shows a small window that asks for the master password.
    on_locked: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// How long a request waits for the person to unlock the vault before it gives up.
    pub unlock_wait: Duration,
}

/// Who is asking, from where.
struct Ctx {
    id: u64,
    pane: u64,
    /// The Space of the terminal the agent runs in, as the background server stored it.
    space: Option<u64>,
    title: String,
    agent: String,
}

impl Ctx {
    fn label(&self) -> String {
        let who = match self.agent.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("").to_lowercase().as_str() {
            "claude" => "Claude".to_string(),
            "" => "An AI agent".to_string(),
            other => {
                let mut c = other.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        };
        if self.pane == 0 {
            // an agent started anywhere else (herdr, a plain terminal…): there is no oso pane to name
            format!("{who}, outside oso, in {}", self.title)
        } else {
            format!("{who} in {}, pane {}", self.title, self.pane)
        }
    }
}

fn ok(v: Value) -> Value {
    json!({ "ok": true, "result": v })
}

/// "Pause AI agents": while on, every tool call of every agent is refused (the person's switch in oso).
static PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_paused(on: bool) {
    PAUSED.store(on, Ordering::Relaxed);
}

pub fn paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

fn no(msg: impl Into<String>) -> Value {
    json!({ "ok": false, "error": msg.into() })
}

fn policy_word(p: AiPolicy) -> &'static str {
    match p {
        AiPolicy::ReadOnlyAuto => "read_only_auto",
        AiPolicy::Ask => "ask",
        AiPolicy::Blocked => "blocked",
    }
}

/// Why a request had to ask, as the start of the sentence that says how it ended.
fn why_asked(t: &Target) -> &'static str {
    if t.env == Some(EnvKind::Production) {
        "Production always asks, whatever the server's policy says"
    } else if t.policy == AiPolicy::ReadOnlyAuto {
        "The server lets only plain reads through, and this is not one"
    } else {
        "The server's policy is \u{201c}ask\u{201d}"
    }
}

fn env_word(e: Option<EnvKind>) -> &'static str {
    match e {
        Some(EnvKind::Production) => "production",
        Some(EnvKind::Staging) => "staging",
        Some(EnvKind::Dev) => "dev",
        None => "unspecified",
    }
}

/// Could this command have failed in a part whose result is not the exit code (errors thrown away, or a later command that
/// ends with success)? Then an exit code 0 does not show that sudo worked.
fn hides_failures(command: &str) -> bool {
    command.contains("2>/dev/null") || command.contains("&>/dev/null") || command.contains("||") || command.contains(';') || command.contains('\n')
}

/// Did sudo itself say something went wrong (it prefixes its messages with `sudo:`)? Then the note is worth showing even when the
/// command's last piece ended with exit code 0.
fn sudo_complained(stderr: &str, stdout: &str) -> bool {
    let low = |t: &str| t.to_lowercase();
    [stderr, stdout].iter().any(|t| {
        let t = low(t);
        t.contains("sudo: a password is required") || t.contains("sudo: a terminal is required") || t.contains("sudo: no tty") || t.contains("sudo: sorry") || t.contains("is not in the sudoers") || t.contains("sudo: incorrect password")
    })
}

/// What an ssh failure (exit code 255) most likely means and what to do next, from what ssh printed.
fn ssh_hint(stderr: &str, stdout: &str) -> Option<&'static str> {
    let t = format!("{stderr}\n{stdout}").to_lowercase();
    let has = |s: &str| t.contains(s);
    if has("remote host identification has changed") || has("host key verification failed") {
        Some("The server's host key changed (or is not trusted). Do not retry: tell the person, who can check it and remove the old key in oso.")
    } else if has("permission denied") {
        Some("The server refused the login (key or password not accepted). Retrying will not help: tell the person to check the key or password of this server in oso.")
    } else if has("connection refused") {
        Some("Nothing is listening on the ssh port: the machine may be rebooting or sshd is down. Wait a minute and try once more; if it persists, tell the person.")
    } else if has("timed out") || has("no route to host") || has("network is unreachable") {
        Some("The server cannot be reached (network, firewall or VPN/Tailscale). Tell the person; retrying right away will not help.")
    } else if has("could not resolve hostname") || has("name or service not known") {
        Some("The server's name does not resolve. The person can fix the address in oso.")
    } else if has("connection closed") || has("connection reset") || has("broken pipe") {
        Some("The connection dropped. If the machine is rebooting, wait a minute and try once more.")
    } else {
        None
    }
}

/// Agents often write `server` for `host`, or pass `timeout_seconds` as text. Say what they meant instead of failing.
pub fn normalize_args(args: Value) -> Value {
    let Value::Object(mut m) = args else { return args };
    if !m.contains_key("host") {
        for alias in ["server", "name", "hostname", "machine"] {
            // `name` is the tunnel's name for oso_tunnel: only borrowed when there is a `command` beside it
            if alias == "name" && !m.contains_key("command") {
                continue;
            }
            if let Some(v) = m.remove(alias).filter(Value::is_string) {
                m.insert("host".into(), v);
                break;
            }
        }
    }
    for key in ["timeout_seconds", "timeout"] {
        if let Some(n) = m.get(key).and_then(Value::as_str).and_then(|t| t.trim().parse::<u64>().ok()) {
            m.insert("timeout_seconds".into(), json!(n));
            if key == "timeout" {
                m.remove("timeout");
            }
        } else if key == "timeout" {
            if let Some(n) = m.get(key).and_then(Value::as_u64) {
                m.remove("timeout");
                m.insert("timeout_seconds".into(), json!(n));
            }
        }
    }
    Value::Object(m)
}

/// Blanks every secret of the vault out of `text`: the value itself and also its base64 and URL-encoded forms (an agent that
/// pipes a value through `base64` would otherwise get it past the filter).
pub fn redact(text: &str, hide: &[Zeroizing<String>]) -> String {
    use base64::Engine as _;
    let mut forms: Vec<String> = vec![];
    for v in hide.iter().filter(|v| !v.is_empty()) {
        forms.push(v.to_string());
        if v.len() >= MIN_ENCODED {
            let b64 = base64::engine::general_purpose::STANDARD.encode(v.as_bytes());
            let url = url_encode(v);
            let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.as_bytes());
            for f in [b64.trim_end_matches('=').to_string(), b64url, url] {
                if f != **v && !forms.contains(&f) {
                    forms.push(f);
                }
            }
        }
    }
    // longest first, so that a value inside another one does not leave the rest showing
    forms.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = text.to_string();
    for v in forms {
        if out.contains(v.as_str()) {
            out = out.replace(v.as_str(), "[hidden by oso]");
        }
    }
    out
}

/// Shorter secrets are not also searched for in base64 and URL form: they would match ordinary text.
const MIN_ENCODED: usize = 6;

fn url_encode(v: &str) -> String {
    let mut o = String::new();
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// Secrets that are not in the vault but that a command's output can carry: private keys, `Bearer` tokens, JWTs, AWS key ids,
/// and `NAME=value` where the name says it is a secret (`DB_PASSWORD=...`). It is a net with wide holes, not a promise.
pub fn scrub_patterns(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if in_key {
            if t.contains("-----END") {
                in_key = false;
            }
            continue;
        }
        if t.contains("-----BEGIN") && t.contains("PRIVATE KEY") {
            in_key = !t.contains("-----END");
            out.push_str("[private key hidden by oso]\n");
            continue;
        }
        out.push_str(&scrub_line(line));
    }
    out
}

fn scrub_line(line: &str) -> String {
    const NAMES: [&str; 9] = ["PASSWORD", "PASSWD", "SECRET", "TOKEN", "API_KEY", "APIKEY", "PRIVATE_KEY", "CREDENTIAL", "ACCESS_KEY"];
    let mut res = String::with_capacity(line.len());
    let mut rest = line;
    // words are cut at spaces, quotes and the separators of key/value lists
    while !rest.is_empty() {
        let end = rest.find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',').unwrap_or(rest.len());
        let (word, tail) = rest.split_at(end);
        let sep_len = tail.chars().next().map(char::len_utf8).unwrap_or(0);
        let up = word.to_uppercase();
        let hidden = if let Some(eq) = word.find('=').filter(|&i| i > 0 && i + 1 < word.len()) {
            let name = &up[..eq];
            let looks_like_name = word[..eq].chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
            (looks_like_name && NAMES.iter().any(|n| name.contains(n)) && !name.ends_with("_FILE") && !name.ends_with("_PATH")).then(|| format!("{}=[hidden by oso]", &word[..eq]))
        } else {
            None
        };
        let hidden = hidden.or_else(|| {
            let w = word;
            let jwt = w.starts_with("eyJ") && w.matches('.').count() == 2 && w.len() > 30;
            let aws = w.len() == 20 && (w.starts_with("AKIA") || w.starts_with("ASIA")) && w.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
            (jwt || aws).then(|| "[hidden by oso]".to_string())
        });
        res.push_str(hidden.as_deref().unwrap_or(word));
        res.push_str(&tail[..sep_len]);
        rest = &tail[sep_len..];
        // `Bearer <token>`: the next word is the token
        if word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("authorization:") {
            let next_end = rest.find(|c: char| c.is_whitespace() || c == '"' || c == '\'').unwrap_or(rest.len());
            let tok = &rest[..next_end];
            if tok.len() >= 16 && !tok.eq_ignore_ascii_case("bearer") {
                res.push_str("[hidden by oso]");
                rest = &rest[next_end..];
            }
        }
    }
    res
}

/// Removes the colours and cursor moves a terminal adds.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for n in it.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(n) = it.next() {
                    if n == '\u{7}' || (n == '\u{1b}' && it.peek() == Some(&'\\')) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn cap(mut s: String) -> (String, bool) {
    if s.len() <= MAX_OUTPUT {
        return (s, false);
    }
    let mut cut = MAX_OUTPUT;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    (s, true)
}

/// What running a program gave: what it left, or why it could not run.
type Ran = Result<Captured, String>;

/// What a finished program left.
struct Captured {
    stdout: String,
    stderr: String,
    code: Option<i32>,
    timed_out: bool,
}

/// Runs `cmd` with the pipes read as it goes (a program that prints a lot must not fill them and stop), up to
/// `timeout`. Whatever is past the cap is read and dropped.
fn run_capture(mut cmd: Command, stdin: Option<Vec<u8>>, timeout: Duration) -> std::io::Result<Captured> {
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let (Some(data), Some(mut si)) = (stdin, child.stdin.take()) {
        let _ = si.write_all(&data);
        // closing it tells the program there is no more
    }
    let read = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if kept.len() < MAX_OUTPUT + 4096 {
                    kept.extend_from_slice(&buf[..n]);
                    kept.truncate(MAX_OUTPUT + 4096);
                }
            }
            String::from_utf8_lossy(&kept).into_owned()
        })
    };
    let out = read(Box::new(child.stdout.take().expect("piped")));
    let err = read(Box::new(child.stderr.take().expect("piped")));
    let end = Instant::now() + timeout;
    let (code, timed_out) = loop {
        match child.try_wait()? {
            Some(st) => break (st.code(), false),
            None if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                break (None, true);
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };
    Ok(Captured { stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default(), code, timed_out })
}

/// What an agent may see and use: what is in General (in no Space) and, when its terminal was opened in a Space, what that
/// Space holds too. A Space's things are invisible to General and to every other Space. The terminal's Space comes from the
/// background server (it is not something the agent says).
enum Scope {
    General,
    Space(Box<Space>),
}

impl Scope {
    fn of(e: &Engine, ctx: &Ctx) -> Result<Scope, String> {
        match ctx.space {
            Some(id) => e.spaces.get(id).cloned().map(|s| Scope::Space(Box::new(s))).ok_or_else(|| "This terminal's Space no longer exists, so oso cannot tell what you may use: ask the user to open a new terminal in a Space.".to_string()),
            None => Ok(Scope::General),
        }
    }

    fn space_id(&self) -> Option<u64> {
        match self {
            Scope::General => None,
            Scope::Space(sp) => Some(sp.id),
        }
    }

    /// The servers in scope.
    fn servers(&self, e: &Engine) -> Vec<Server> {
        let ids = e.spaces.servers_in_scope(&e.store, self.space_id());
        e.store.servers.iter().filter(|s| ids.contains(&s.id)).cloned().collect()
    }

    fn has_server(&self, e: &Engine, id: u64) -> bool {
        e.spaces.servers_in_scope(&e.store, self.space_id()).contains(&id)
    }

    /// The secrets in scope (ids).
    fn secrets(&self, e: &Engine) -> Vec<u64> {
        e.secrets_in_reach(self.space_id())
    }

    /// How to say where a name that is not found was looked for.
    fn place(&self) -> &'static str {
        match self {
            Scope::General => "General",
            Scope::Space(_) => "this Space",
        }
    }

    /// The name of where the agent is.
    fn name(&self) -> String {
        match self {
            Scope::General => "General".into(),
            Scope::Space(sp) => sp.name.clone(),
        }
    }
}

/// What `oso_put` and `oso_get` were asked, checked.
struct TransferArgs {
    host: String,
    local: String,
    remote: String,
    sha256: Option<String>,
    overwrite: bool,
    /// Create the folder above the destination on the server (put) if it is missing.
    mkdir_p: bool,
    timeout: Duration,
    cwd: Option<String>,
    roots: Vec<std::path::PathBuf>,
}

/// What an `oso_run` needs, worked out while the engine was locked.
struct Target {
    id: u64,
    name: String,
    policy: AiPolicy,
    env: Option<EnvKind>,
}

impl Handler {
    pub fn new(engine: Arc<Mutex<Engine>>, approvals: Arc<Approvals>) -> Handler {
        let path = engine.lock().map(|e| e.store_path().with_file_name("audit.jsonl")).unwrap_or_default();
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(1).max(1);
        Handler { engine, approvals, audit: Audit::new(path), sudo_program: "sudo".into(), next_id: AtomicU64::new(start), grants: Mutex::new(Default::default()), on_locked: Mutex::new(None), unlock_wait: UNLOCK_WAIT }
    }

    /// A request from an agent that was not started in a terminal of oso (herdr, OpenCode, Hermes, a plain
    /// terminal…), brought by `oso mcp` over the private socket (only this user can reach it). It has no pane and no
    /// token, so it is in the Space in use now; everything else (policy, asking, the record, blanking) is the same.
    pub fn handle_external(&self, req: &Value) -> Value {
        let space = self.engine().active_space();
        let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
        let title = if cwd.is_empty() { "an unknown folder".to_string() } else { cwd.chars().take(200).collect() };
        self.handle(AgentCall { sid: 0, space, title, body: req.clone() })
    }

    /// What to do when a request needs the vault and it is locked (ask the person for the master password).
    pub fn on_vault_locked(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.on_locked.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Waits (no lock held) for the vault to be unlocked, asking the app to show its password window. True when it is.
    fn wait_for_unlock(&self) -> bool {
        if self.engine().vault.is_unlocked() {
            return true;
        }
        if let Some(f) = self.on_locked.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            f();
        }
        let end = Instant::now() + self.unlock_wait;
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(250));
            if self.engine().vault.is_unlocked() {
                return true;
            }
        }
        false
    }

    pub fn audit_path(&self) -> &std::path::Path {
        self.audit.path()
    }

    /// Answers one request. A request that finds the vault locked waits for the person to unlock it (the app asks for the
    /// master password in a small window) and then goes on by itself; those errors come before anything is asked or run.
    pub fn handle(&self, call: AgentCall) -> Value {
        let first = self.handle_once(AgentCall { sid: call.sid, space: call.space, title: call.title.clone(), body: call.body.clone() });
        if first.to_string().contains("vault is locked") && self.wait_for_unlock() {
            return self.handle_once(call);
        }
        first
    }

    fn handle_once(&self, call: AgentCall) -> Value {
        let agent = call.body.get("agent").and_then(Value::as_str).unwrap_or("").chars().take(60).collect();
        let ctx = Ctx { id: self.next_id.fetch_add(1, Ordering::Relaxed), pane: call.sid, space: call.space, title: call.title, agent };
        let tool = call.body.get("tool").and_then(Value::as_str).unwrap_or("");
        let args = normalize_args(call.body.get("args").cloned().unwrap_or(Value::Null));
        if paused() && tool != "oso_event" {
            return no("The person paused AI agents in oso, so nothing can be done now. Do not try another way: tell them, and they can resume it in oso.");
        }
        match tool {
            "oso_context" => self.context(&ctx),
            "oso_hosts" => self.hosts(&ctx, &args),
            "oso_run" => self.run(&ctx, &args),
            "oso_sudo" => self.sudo(&ctx, &args),
            "oso_run_with" => self.run_with(&ctx, &args),
            "oso_put" => self.put(&ctx, &args),
            "oso_get" => self.get(&ctx, &args),
            "oso_tunnel" => self.tunnel(&ctx, &args),
            "oso_kubectl" => self.kubectl(&ctx, &args),
            "oso_focus" => self.focus(&ctx),
            // not an MCP tool: what an agent's own hooks report (`oso hook`), for the Agents panel
            "oso_event" => {
                let (agent, event) = (args.get("agent").and_then(Value::as_str).unwrap_or(""), args.get("event").and_then(Value::as_str).unwrap_or(""));
                ok(json!({ "known": self.engine().agent_event(ctx.pane, agent, event) }))
            }
            other => no(format!("oso has no tool called {other:?}")),
        }
    }

    fn engine(&self) -> std::sync::MutexGuard<'_, Engine> {
        self.engine.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, ctx: &Ctx, action: &str, host: &str, command: &str, decision: &str, extra: impl FnOnce(&mut Entry)) {
        let mut e = Entry { id: ctx.id, pane: ctx.pane, agent: ctx.agent.clone(), action: action.into(), host: host.into(), command: command.chars().take(8000).collect(), decision: decision.into(), ..Default::default() };
        extra(&mut e);
        // the log is shown in the window: whatever the agent put in the command or got back is blanked of the vault's secrets
        let hide = self.engine().vault.values_to_hide();
        for field in [&mut e.command, &mut e.note, &mut e.preview, &mut e.reason, &mut e.output] {
            *field = redact(field, &hide);
        }
        self.audit.log(e);
    }

    /// `log` for a request that had a server policy applied to it.
    #[allow(clippy::too_many_arguments)]
    fn log_why(&self, ctx: &Ctx, action: &str, t: &Target, command: &str, decision: &str, reason: &str, extra: impl FnOnce(&mut Entry)) {
        self.log(ctx, action, &t.name, command, decision, |e| {
            e.policy = policy_word(t.policy).into();
            e.reason = reason.into();
            extra(e);
        });
    }

    // ------------------------------------------------------------ reading

    fn context(&self, ctx: &Ctx) -> Value {
        let mut e = self.engine();
        let scope = match Scope::of(&e, ctx) {
            Ok(s) => s,
            Err(m) => return no(m),
        };
        let servers: Vec<Server> = scope.servers(&e);
        let status = e.tunnels();
        let list: Vec<Value> = if servers.len() > MANY_SERVERS {
            servers.iter().map(|s| json!({ "name": s.name, "environment": env_word(s.env_kind) })).collect()
        } else {
            servers
                .iter()
                .map(|s| {
                    let tunnels: Vec<Value> = s.forwards.iter().map(|f| json!({ "name": if f.name.is_empty() { format!("{}", f.bind_port) } else { f.name.clone() }, "state": status.iter().find(|t| t.server_id == s.id && t.forward_id == f.id).map(|t| t.state).unwrap_or("off") })).collect();
                    json!({
                        "name": s.name, "host": s.host, "user": s.user, "port": s.port,
                        "environment": env_word(s.env_kind), "notes": s.notes,
                        // a hop outside the scope is not named: the agent has no business knowing it exists
                        "reached_through": s.jump.filter(|j| scope.has_server(&e, *j)).and_then(|j| e.store.server(j)).map(|j| j.name.clone()),
                        "tunnels": tunnels,
                    })
                })
                .collect()
        };
        let reach = scope.secrets(&e);
        let secrets = e.vault.list();
        let vars: Vec<Value> = secrets.iter().filter(|m| m.agent_visible && m.env_var.is_some() && reach.contains(&m.id)).filter_map(|m| m.env_var.clone()).map(Value::from).collect();
        let more: Vec<Value> = secrets.iter().filter(|m| !m.agent_visible && m.env_var.is_some() && reach.contains(&m.id)).map(|m| Value::from(m.name.clone())).collect();
        let many = servers.len() > MANY_SERVERS;
        let space = match &scope {
            Scope::Space(sp) => json!({ "name": sp.name, "notes": sp.notes, "folders": sp.folders }),
            Scope::General => json!({ "name": "General", "notes": "", "folders": [] }),
        };
        let focus = self.focus_view(&e, &scope);
        e.clusters.refresh();
        let clusters: Vec<Value> = e.clusters.list().iter().map(|c| json!({ "name": c.name, "environment": env_word(c.env_kind), "namespace": c.namespace, "notes": c.notes, "through": c.via_server.and_then(|id| e.store.server(id)).map(|s| s.name.clone()) })).collect();
        let vault = {
            let minutes = crate::settings::Settings::load().vault_minutes.clamp(5, 24 * 60);
            match e.vault.locks_in(Duration::from_secs(minutes * 60)) {
                Some(left) => json!({ "locked": false, "locks_in_minutes_if_idle": left.as_secs().div_ceil(60) }),
                None => json!({ "locked": true, "note": "Ask the person to unlock it in oso before a long task; things that need a secret wait for it." }),
            }
        };
        let out = ok(json!({
            "space": space,
            "vault": vault,
            "terminal": ctx.title,
            "servers": list,
            "servers_note": if many { "There are many servers: this is only their names. Use oso_hosts with a search to see one." } else { "" },
            "environment_variables_already_set_in_your_terminal": vars,
            "secrets_you_can_use_with_oso_run_with": more,
            "focus": focus,
            "kubernetes_clusters": clusters,
            "rules": "Never ask the user for a password or a key: use oso_run (a command on a server), oso_sudo (sudo on this computer) or oso_run_with (a local command that needs a secret), oso_kubectl (kubectl on one of the kubernetes_clusters). The user is asked to approve what is not a plain read. Production servers always ask. When the user says \"this server\", call oso_focus. If a server lets this user run sudo without a password (NOPASSWD), oso_run with `sudo -n ...` already works: use oso_sudo with `host` only when a password is needed.",
        }));
        drop(e);
        self.log(ctx, "context", "", "", "allowed_without_asking", |_| {});
        out
    }

    /// Which server the person has selected and which ssh sessions they have open: names only, and only servers in scope.
    fn focus_view(&self, e: &Engine, scope: &Scope) -> Value {
        let f = e.focus();
        let name = |id: Option<u64>| id.filter(|i| scope.has_server(e, *i)).and_then(|i| e.store.server(i)).map(|s| s.name.clone());
        let mut open: Vec<String> = f.open.iter().filter(|i| scope.has_server(e, **i)).filter_map(|i| e.store.server(*i)).map(|s| s.name.clone()).collect();
        open.sort();
        open.dedup();
        json!({ "selected_server": name(f.selected), "server_of_the_terminal_in_front": name(f.active), "open_ssh_sessions": open })
    }

    fn focus(&self, ctx: &Ctx) -> Value {
        let e = self.engine();
        let scope = match Scope::of(&e, ctx) {
            Ok(s) => s,
            Err(m) => return no(m),
        };
        let mut v = self.focus_view(&e, &scope);
        v["space"] = json!(scope.name());
        drop(e);
        self.log(ctx, "focus", "", "", "allowed_without_asking", |_| {});
        ok(v)
    }

    fn hosts(&self, ctx: &Ctx, args: &Value) -> Value {
        let q = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let e = self.engine();
        let scope = match Scope::of(&e, ctx) {
            Ok(s) => s,
            Err(m) => return no(m),
        };
        let found: Vec<Value> = scope
            .servers(&e)
            .iter()
            .filter(|s| q.is_empty() || format!("{} {} {} {}", s.name, s.host, s.user, s.notes).to_lowercase().contains(&q))
            .take(30)
            .map(|s| json!({ "name": s.name, "host": s.host, "user": s.user, "port": s.port, "environment": env_word(s.env_kind), "notes": s.notes }))
            .collect();
        drop(e);
        self.log(ctx, "hosts", "", &q, "allowed_without_asking", |_| {});
        ok(json!({ "hosts": found, "shown_at_most": 30 }))
    }

    // ------------------------------------------------------------ asking

    fn ask(&self, ctx: &Ctx, action: &str, host: &str, command: &str, production: bool, can_remember: bool) -> Decision {
        self.approvals.ask(
            ApprovalRequest { id: 0, pane: ctx.pane, label: ctx.label(), agent: ctx.agent.clone(), action: action.into(), host: host.into(), command: command.into(), production, can_remember },
            APPROVAL_WAIT,
        )
    }

    // ------------------------------------------------------------ a command on a server

    fn target(&self, ctx: &Ctx, query: &str) -> Result<Target, String> {
        let mut e = self.engine();
        let scope = Scope::of(&e, ctx)?;
        let q = query.trim().to_lowercase();
        let in_scope = scope.servers(&e);
        let visible: Vec<&Server> = in_scope.iter().collect();
        let mut hits: Vec<&Server> = visible.iter().copied().filter(|s| s.name.to_lowercase() == q).collect();
        if hits.is_empty() {
            hits = visible.iter().copied().filter(|s| s.host.to_lowercase() == q).collect();
        }
        if hits.is_empty() {
            hits = visible.iter().copied().filter(|s| s.name.to_lowercase().contains(&q)).collect();
        }
        let s = match hits.as_slice() {
            [one] => (*one).clone(),
            [] => return Err(format!("There is no server called {query:?} in {}. Use oso_hosts to search.", scope.place())),
            many => return Err(format!("{query:?} matches {}: say which one.", many.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "))),
        };
        if let Some(why) = connect::proxy_problem(&e.store, s.id).or_else(|| connect::key_problem(&e.store, s.id)) {
            return Err(why);
        }
        if connect::needs_vault(&e.store, s.id) && !e.vault.is_unlocked() {
            return Err("oso's vault is locked: ask the person to unlock it (the lock at the bottom left of oso), then try again.".into());
        }
        if let Some((wanted, current)) = e.network_mismatch(s.id) {
            return Err(format!("{} is on the Tailscale account {wanted}, and {current} is in use. Ask the person to switch it in oso (Accounts).", s.name));
        }
        Ok(Target { id: s.id, name: s.name.clone(), policy: s.ai_policy, env: s.env_kind })
    }

    /// What to tell an agent whose command uses `sudo` on a server: oso runs it with no terminal, so a sudo that asks
    /// for a password cannot be answered, and the agent must not be left guessing why the sudo part came out empty.
    fn sudo_note(&self, server_id: u64, name: &str) -> Option<String> {
        let mut e = self.engine();
        if !e.vault.is_unlocked() {
            return Some(format!("This command uses sudo. oso's vault is locked, so it cannot tell whether a sudo password is saved for {name}: ask the user to unlock it in oso."));
        }
        if e.vault.get(server_id, crate::vault::Kind::Sudo).is_none() {
            return Some(format!("This command uses sudo, and there is no sudo password saved for {name}. Without one, sudo only works if the server lets this user run it without a password; if the sudo part failed or printed nothing, that is why. Ask the user to add the sudo password for {name} in oso (edit the server), or to run it themselves in a terminal. Do not ask them to type the password to you."));
        }
        Some(format!("This command uses sudo. A sudo that asks for a password cannot be answered through oso_run: run it again with oso_sudo and `host` set to {name}, and oso types the saved sudo password for you."))
    }

    fn granted(&self, server: u64) -> bool {
        let mut g = self.grants.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|_, until| *until > Instant::now());
        g.contains_key(&server)
    }

    fn grant(&self, server: u64) {
        self.grants.lock().unwrap_or_else(|e| e.into_inner()).insert(server, Instant::now() + GRANT);
    }

    fn run(&self, ctx: &Ctx, args: &Value) -> Value {
        self.run_checked(ctx, args, None)
    }

    /// `oso_run`. `rule_on` is the text the read-only rule looks at when it is not the command itself (a kubectl line).
    fn run_checked(&self, ctx: &Ctx, args: &Value, rule_on: Option<&str>) -> Value {
        let (Some(host), Some(command)) = (args.get("host").and_then(Value::as_str), args.get("command").and_then(Value::as_str)) else {
            return no("oso_run needs `host` and `command`.");
        };
        if command.trim().is_empty() || command.len() > 8000 || command.contains('\0') {
            return no("The command is empty, too long, or has a NUL in it.");
        }
        let timeout = Duration::from_secs(args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT));
        let t = match self.target(ctx, host) {
            Ok(t) => t,
            Err(m) => return no(m),
        };
        let production = t.env == Some(EnvKind::Production);
        let sudo_note = policy::uses_sudo(command).then(|| self.sudo_note(t.id, &t.name)).flatten();
        let judged = rule_on.unwrap_or(command);
        let verdict = policy::decide(t.policy, t.env, judged);
        if !production && matches!(verdict, Verdict::Ask) && self.granted(t.id) {
            self.log_why(ctx, "run", &t, command, "allowed_without_asking", "You allowed this server for 1 hour.", |_| {});
        } else {
        match verdict {
            Verdict::Block(why) => {
                self.log_why(ctx, "run", &t, command, "blocked", "The server's policy is \u{201c}blocked\u{201d}: AI agents cannot use it.", |_| {});
                return no(why);
            }
            Verdict::Auto => self.log_why(ctx, "run", &t, command, "allowed_without_asking", "Automatic: the server's policy is \u{201c}read-only auto\u{201d} and this command only reads.", |_| {}),
            Verdict::Ask => {
                let can_remember = !production && policy::is_read_only(judged);
                let asked = why_asked(&t);
                match self.ask(ctx, "run", &t.name, command, production, can_remember) {
                    Decision::Once => self.log_why(ctx, "run", &t, command, "allowed", &format!("{asked}: you allowed it once."), |_| {}),
                    Decision::AlwaysRead if can_remember => {
                        // the window cannot widen what is allowed: the rule is checked here too
                        {
                            let mut e = self.engine();
                            if let Some(mut s) = e.store.server(t.id).cloned() {
                                s.ai_policy = AiPolicy::ReadOnlyAuto;
                                e.store.update_server(s);
                                let _ = e.store.save();
                            }
                        }
                        self.log_why(ctx, "run", &t, command, "allowed_and_remembered_for_reads", &format!("{asked}: you allowed it and chose \u{201c}always for read-only commands\u{201d} on this server."), |_| {});
                    }
                    Decision::AlwaysRead => self.log_why(ctx, "run", &t, command, "allowed", &format!("{asked}: you allowed it once."), |_| {}),
                    Decision::Hour => {
                        if !production {
                            self.grant(t.id);
                        }
                        self.log_why(ctx, "run", &t, command, "allowed", &format!("{asked}: you allowed it, and this server for 1 hour."), |_| {});
                    }
                    Decision::Terminal => {
                        self.log_why(ctx, "run", &t, command, "denied", &format!("{asked}: you chose to run it yourself in a terminal."), |e| e.note = "the person runs it themselves".into());
                        return no("The user chose to run this command themselves, in a terminal. Do not try it again; wait for what they tell you.");
                    }
                    Decision::Deny => {
                        self.log_why(ctx, "run", &t, command, "denied", &format!("{asked}: you denied it (or nobody answered in time)."), |_| {});
                        return no("The user did not allow this command.");
                    }
                }
            }
        }
        }
        let started = Instant::now();
        let (result, needs_prompt, hide) = match self.exec_remote(&t, command, timeout) {
            Ok(r) => r,
            Err(m) => return no(m),
        };
        match result {
            Err(e) => {
                self.log_why(ctx, "run", &t, command, "failed", "", |x| x.note = e.chars().take(200).collect());
                no(format!("Could not run it: {e}"))
            }
            Ok(c) => {
                let (stdout, t1) = cap(scrub_patterns(&redact(&c.stdout, &hide)));
                let (stderr, t2) = cap(scrub_patterns(&redact(&c.stderr, &hide)));
                self.log_why(ctx, "run", &t, command, "finished", "", |x| {
                    x.exit_code = c.code;
                    x.bytes_out = Some(stdout.len() + stderr.len());
                    x.preview = crate::audit::preview_of(&stdout, &stderr);
                    x.output = crate::audit::output_of(&stdout, &stderr);
                    x.note = format!("{} ms{}", started.elapsed().as_millis(), if c.timed_out { ", timed out" } else { "" });
                });
                let mut answer = json!({
                    "host": t.name, "exit_code": c.code, "stdout": stdout, "stderr": stderr,
                    "truncated": t1 || t2, "timed_out": c.timed_out,
                    "note": if needs_prompt { "This login needed a typed password, so stdout and stderr come mixed in `stdout`." } else { "" },
                });
                if c.code == Some(255) {
                    if let Some(h) = ssh_hint(&c.stderr, &c.stdout) {
                        answer["ssh_hint"] = json!(h);
                    }
                }
                // only when it may matter: a command that ran fine (exit 0) needs no warning about sudo
                if let Some(why) = sudo_note.filter(|_| c.code != Some(0) || c.timed_out || sudo_complained(&c.stderr, &c.stdout) || hides_failures(command)) {
                    answer["sudo_note"] = json!(why);
                }
                ok(answer)
            }
        }
    }

    /// Runs `command` on the server through ssh (no terminal unless the login needs a typed password). The connection is built
    /// only now, after the person answered: secrets are not held while waiting. Gives what came back, whether it had to go
    /// through a terminal (stdout and stderr mixed) and the secrets to blank out of anything shown.
    fn exec_remote(&self, t: &Target, command: &str, timeout: Duration) -> Result<(Ran, bool, Vec<Zeroizing<String>>), String> {
        self.exec_remote_in(t, command, timeout, None)
    }

    /// Same, with bytes for the command's stdin. With a typed login it goes through the terminal ssh runs in.
    fn exec_remote_in(&self, t: &Target, command: &str, timeout: Duration, stdin: Option<Vec<u8>>) -> Result<(Ran, bool, Vec<Zeroizing<String>>), String> {
        let (mut opts, extra, hide) = {
            let mut guard = self.engine();
            let e = &mut *guard;
            let Some(server) = e.store.server(t.id).cloned() else { return Err("That server no longer exists.".into()) };
            e.store.accept_new_hosts = true;
            let argv = connect::ssh_argv(&e.store, &server);
            e.store.accept_new_hosts = false;
            let mut o = connect::opts_for(&e.store, &mut e.vault, t.id, argv, 24, 200, true);
            if let Err(m) = e.agent_env(t.id, &mut o) {
                return Err(format!("{m:?}"));
            }
            (o, e.ssh_extra.clone(), e.vault.values_to_hide())
        };
        // [ssh options…, extra…, --, target, command]
        let target = opts.argv.pop().unwrap_or_default();
        let needs_prompt = !opts.fills.is_empty();
        opts.argv.extend(extra);
        if !needs_prompt {
            opts.argv.extend(["-T".into(), "-o".into(), "BatchMode=yes".into()]);
        }
        // With a typed login, the stdin bytes must wait until ssh is logged in (the login prompt reads the same
        // terminal and would eat them): the remote side announces itself first, and run_in_pty waits for that.
        let command = if needs_prompt && stdin.is_some() { format!("printf '%s\\n' {READY_MARK} >&2; {command}") } else { command.to_string() };
        opts.argv.extend(["--".into(), target, command]);
        let result = if needs_prompt { run_in_pty(opts, timeout, stdin) } else { run_plain(opts, timeout, stdin) };
        Ok((result, needs_prompt, hide))
    }

    /// `scp` between this computer and the server, the same login and jump hosts as `exec_remote`. `local` are paths here.
    fn exec_scp(&self, t: &Target, dir: connect::Direction, local: &[String], remote: &str, timeout: Duration) -> Result<(Ran, Vec<Zeroizing<String>>), String> {
        let (opts, hide) = {
            let mut guard = self.engine();
            let e = &mut *guard;
            let Some(server) = e.store.server(t.id).cloned() else { return Err("That server no longer exists.".into()) };
            let mut o = connect::opts_for(&e.store, &mut e.vault, t.id, vec![], 24, 200, true);
            let mut extra = e.ssh_extra.clone();
            extra.push("-q".into());
            if o.fills.is_empty() {
                extra.extend(["-o".into(), "BatchMode=yes".into()]);
            }
            e.store.accept_new_hosts = true;
            o.argv = connect::scp_argv(&e.store, &server, dir, local, remote, &extra);
            e.store.accept_new_hosts = false;
            if let Err(m) = e.agent_env(t.id, &mut o) {
                return Err(format!("{m:?}"));
            }
            (o, e.vault.values_to_hide())
        };
        let result = if opts.fills.is_empty() { run_plain(opts, timeout, None) } else { run_in_pty(opts, timeout, None) };
        Ok((result, hide))
    }


    // ------------------------------------------------------------ files, disk to disk

    /// The arguments every transfer takes, checked.
    fn transfer_args(&self, tool: &str, args: &Value) -> Result<TransferArgs, String> {
        let text = |k: &str| args.get(k).and_then(Value::as_str);
        let (Some(host), Some(local), Some(remote)) = (text("host"), text("local_path"), text("remote_path")) else {
            return Err(format!("{tool} needs `host`, `local_path` and `remote_path`."));
        };
        transfer::remote_path_ok(remote)?;
        let sha256 = text("sha256").map(transfer::clean_sha256).transpose()?;
        let overwrite = args.get("overwrite").and_then(Value::as_bool).unwrap_or(false);
        let mkdir_p = args.get("mkdir_p").and_then(Value::as_bool).unwrap_or(false);
        let timeout = Duration::from_secs(args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(TRANSFER_TIMEOUT).clamp(1, MAX_TRANSFER_TIMEOUT));
        // the working folder is put in by `oso mcp` itself, from its own process: it is not something the agent says
        let cwd = text("_cwd").map(str::to_string);
        Ok(TransferArgs { host: host.into(), local: local.into(), remote: remote.into(), sha256, overwrite, mkdir_p, timeout, roots: transfer::allowed_roots(cwd.as_deref()), cwd })
    }

    /// Asks about a transfer. `Ok` when the person allowed it; `Err` is the answer to give the agent.
    fn ask_transfer(&self, ctx: &Ctx, action: &str, t: &Target, what: &str, summary: &str) -> Result<(), Value> {
        if t.policy == AiPolicy::Blocked {
            self.log_why(ctx, action, t, what, "blocked", "The server's policy is \u{201c}blocked\u{201d}: AI agents cannot use it.", |_| {});
            return Err(no("This server is blocked for AI agents."));
        }
        // a file transfer writes somewhere, so it always asks, whatever the server's policy and whatever was remembered for reads
        let production = t.env == Some(EnvKind::Production);
        let asked = if production { "Production always asks, whatever the server's policy says" } else { "A file transfer always asks" };
        match self.ask(ctx, action, &t.name, summary, production, false) {
            Decision::Once | Decision::AlwaysRead | Decision::Hour => {
                self.log_why(ctx, action, t, what, "allowed", &format!("{asked}: you allowed it once."), |_| {});
                Ok(())
            }
            Decision::Terminal | Decision::Deny => {
                self.log_why(ctx, action, t, what, "denied", &format!("{asked}: you denied it (or nobody answered in time)."), |_| {});
                Err(no("The user did not allow this transfer."))
            }
        }
    }

    /// What the server answered to a small command, or why there is no answer.
    fn probe(&self, t: &Target, command: &str) -> Result<(Captured, Vec<Zeroizing<String>>), String> {
        let (result, _, hide) = self.exec_remote(t, command, Duration::from_secs(60))?;
        let c = result.map_err(|e| format!("Could not reach the server: {e}"))?;
        if c.timed_out {
            return Err("The server did not answer in time.".into());
        }
        Ok((c, hide))
    }

    fn put(&self, ctx: &Ctx, args: &Value) -> Value {
        let a = match self.transfer_args("oso_put", args) {
            Ok(a) => a,
            Err(m) => return no(m),
        };
        let local = match transfer::check_local(&a.local, a.cwd.as_deref(), &a.roots) {
            Ok(p) => p,
            Err(m) => return no(m),
        };
        let survey = match transfer::survey(&local) {
            Ok(s) => s,
            Err(m) => return no(m),
        };
        if survey.files.is_empty() {
            return no("There is nothing to send in that folder.");
        }
        if let Some(why) = transfer::too_big(&survey) {
            return no(why);
        }
        if a.sha256.is_some() && survey.is_dir {
            return no("`sha256` is for one file; a folder has no single hash.");
        }
        // what is on disk must be what the agent was told it is
        let local_sha = if survey.is_dir { None } else { transfer::sha256_file(&local).ok() };
        if let (Some(want), Some(got)) = (&a.sha256, &local_sha) {
            if want != got {
                return no(format!("The file here has sha256 {got}, not {want}: it was not sent."));
            }
        }
        let t = match self.target(ctx, &a.host) {
            Ok(t) => t,
            Err(m) => return no(m),
        };
        let what = format!("put {} \u{2192} {}:{} ({} file{}, {})", local.display(), t.name, a.remote, survey.files.len(), if survey.files.len() == 1 { "" } else { "s" }, transfer::human(survey.total));
        let mut summary = format!("Send {} to {}\n", if survey.is_dir { "a folder" } else { "a file" }, t.name);
        summary.push_str(&format!("From this computer: {}\n", local.display()));
        summary.push_str(&format!("To the server:      {}\n", a.remote));
        summary.push_str(&format!("{} file{}, {} in all\n", survey.files.len(), if survey.files.len() == 1 { "" } else { "s" }, transfer::human(survey.total)));
        summary.push_str(&transfer::file_lines(&survey.files, 15));
        if a.mkdir_p {
            summary.push_str("Creates the folder above the destination on the server if it is missing.\n");
        }
        summary.push_str(if a.overwrite && !survey.is_dir { "Replaces the file on the server if it is already there.\n" } else { "Nothing on the server is replaced: if it is already there, it stops.\n" });
        if let Some(h) = &a.sha256 {
            summary.push_str(&format!("Checked against sha256 {h} here and on the server.\n"));
        }
        if let Err(answer) = self.ask_transfer(ctx, "put", &t, &what, &summary) {
            return answer;
        }
        let fail = |this: &Self, note: String| {
            this.log_why(ctx, "put", &t, &what, "failed", "", |x| x.note = note.chars().take(300).collect());
            no(note)
        };
        // is the destination free?
        let q = transfer::remote_arg(&a.remote);
        let state = match self.probe(&t, &format!("if [ -d {q} ]; then echo DIR; elif [ -e {q} ]; then echo FILE; else echo NONE; fi")) {
            Ok((c, _)) => c.stdout.lines().map(str::trim).rev().find(|l| matches!(*l, "NONE" | "FILE" | "DIR")).unwrap_or("").to_string(),
            Err(m) => return fail(self, m),
        };
        match (state.as_str(), survey.is_dir) {
            ("NONE", _) => {}
            ("FILE", false) if a.overwrite => {}
            ("FILE", false) => return fail(self, format!("{} already exists on {}: nothing was sent. Pass overwrite=true to replace it.", a.remote, t.name)),
            ("DIR", false) => return fail(self, format!("{} is a folder on {}: give the full path of the file (for example {}/{}).", a.remote, t.name, a.remote.trim_end_matches('/'), survey.files[0].0)),
            (_, true) => return fail(self, format!("{} already exists on {}: a folder is only sent to a path that is free (oso does not merge or replace folders).", a.remote, t.name)),
            _ => return fail(self, format!("The server answered {state:?} when asked about {}.", a.remote)),
        }
        if a.mkdir_p {
            if let Some((dir, _)) = a.remote.trim_end_matches('/').rsplit_once('/').filter(|(d, _)| !d.is_empty()) {
                if let Err(m) = self.probe(&t, &format!("mkdir -p -- {}", transfer::remote_arg(dir))) {
                    return fail(self, m);
                }
            }
        }
        let started = Instant::now();
        let (result, hide) = match self.exec_scp(&t, connect::Direction::Up, &[local.to_string_lossy().into_owned()], &a.remote, a.timeout) {
            Ok(r) => r,
            Err(m) => return fail(self, m),
        };
        let c = match result {
            Ok(c) => c,
            Err(m) => return fail(self, format!("Could not run scp: {m}")),
        };
        if c.timed_out || c.code != Some(0) {
            let err = redact(&strip_ansi(&format!("{}{}", c.stderr, c.stdout)), &hide);
            return fail(self, if c.timed_out { "The transfer took too long and was stopped; the file may be half there.".into() } else { format!("scp failed (exit {}): {}", c.code.map(|c| c.to_string()).unwrap_or_default(), err.trim().chars().take(600).collect::<String>()) });
        }
        // arrived: is it the same?
        let mut verified = false;
        if let Some(want) = &a.sha256 {
            match self.probe(&t, &format!("sha256sum -- {q}")) {
                Ok((c, _)) => {
                    let got = c.stdout.split_whitespace().next().unwrap_or("").to_lowercase();
                    if &got != want {
                        return fail(self, format!("It was sent, but the file on the server has sha256 {got:?}, not {want}: it is NOT the same. It is still there at {}; check it or remove it.", a.remote));
                    }
                    verified = true;
                }
                Err(m) => return fail(self, format!("It was sent, but its sha256 could not be checked on the server: {m}")),
            }
        }
        self.log_why(ctx, "put", &t, &what, "finished", "", |x| {
            x.exit_code = Some(0);
            x.note = format!("{} ms{}", started.elapsed().as_millis(), if verified { ", sha256 checked" } else { "" });
        });
        ok(json!({
            "host": t.name, "direction": "put", "local_path": local.to_string_lossy(), "remote_path": a.remote,
            "files": survey.files.len(), "bytes": survey.total, "sha256": local_sha, "sha256_checked_on_server": verified,
        }))
    }

    fn get(&self, ctx: &Ctx, args: &Value) -> Value {
        let a = match self.transfer_args("oso_get", args) {
            Ok(a) => a,
            Err(m) => return no(m),
        };
        // a missing folder above the destination is made (only inside the places an agent may write to)
        if let Err(m) = transfer::make_parent_dirs(&a.local, a.cwd.as_deref(), &a.roots) {
            return no(m);
        }
        let dest = match transfer::check_local(&a.local, a.cwd.as_deref(), &a.roots) {
            Ok(p) => p,
            Err(m) => return no(m),
        };
        let dest_meta = std::fs::symlink_metadata(&dest).ok();
        if let Some(m) = &dest_meta {
            if !m.is_file() {
                return no(format!("{} already exists and is not a plain file: oso does not replace it.", dest.display()));
            }
            if !a.overwrite {
                return no(format!("{} already exists: nothing was downloaded. Pass overwrite=true to replace it.", dest.display()));
            }
        }
        let t = match self.target(ctx, &a.host) {
            Ok(t) => t,
            Err(m) => return no(m),
        };
        let what = format!("get {}:{} \u{2192} {}", t.name, a.remote, dest.display());
        let mut summary = format!("Bring a file or folder from {}\n", t.name);
        summary.push_str(&format!("From the server:    {}\n", a.remote));
        summary.push_str(&format!("To this computer:   {}\n", dest.display()));
        summary.push_str(&format!("Sizes are read from the server once you allow this; more than {} or {} files is refused.\n", transfer::human(transfer::MAX_BYTES), transfer::MAX_FILES));
        summary.push_str(if dest_meta.is_some() { "Replaces the file here (it is only replaced when the whole download arrived).\n" } else { "Nothing here is replaced.\n" });
        if let Some(h) = &a.sha256 {
            summary.push_str(&format!("Checked against sha256 {h} before it is put in place.\n"));
        }
        if let Err(answer) = self.ask_transfer(ctx, "get", &t, &what, &summary) {
            return answer;
        }
        let fail = |this: &Self, note: String| {
            this.log_why(ctx, "get", &t, &what, "failed", "", |x| x.note = note.chars().take(300).collect());
            no(note)
        };
        let q = transfer::remote_arg(&a.remote);
        let listing = match self.probe(&t, &format!("if [ -d {q} ]; then echo DIR; elif [ -f {q} ]; then echo FILE; else echo MISSING; exit 3; fi; find -H {q} -type f -printf '%s\\t%p\\n'")) {
            Ok((c, _)) if c.stdout.len() >= MAX_OUTPUT => return fail(self, format!("There are too many files in {} to list: pack them into one (tar) first.", a.remote)),
            Ok((c, _)) => c.stdout,
            Err(m) => return fail(self, m),
        };
        let (is_dir, files) = match transfer::parse_listing(&listing) {
            Ok(r) => r,
            Err(m) => return fail(self, m),
        };
        let survey = transfer::Survey { is_dir, total: files.iter().map(|f| f.1).sum(), files };
        if let Some(why) = transfer::too_big(&survey) {
            return fail(self, why);
        }
        if is_dir && (dest_meta.is_some() || a.sha256.is_some()) {
            return fail(self, if a.sha256.is_some() { "`sha256` is for one file; that is a folder.".into() } else { format!("{} is a file here, and that is a folder on the server.", dest.display()) });
        }
        let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let part = dest.with_file_name(format!(".{name}.oso-part-{}", ctx.id));
        let cleanup = |p: &std::path::Path| {
            let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        };
        let started = Instant::now();
        let (result, hide) = match self.exec_scp(&t, connect::Direction::Down, &[part.to_string_lossy().into_owned()], &a.remote, a.timeout) {
            Ok(r) => r,
            Err(m) => return fail(self, m),
        };
        let c = match result {
            Ok(c) => c,
            Err(m) => return fail(self, format!("Could not run scp: {m}")),
        };
        if c.timed_out || c.code != Some(0) {
            cleanup(&part);
            let err = redact(&strip_ansi(&format!("{}{}", c.stderr, c.stdout)), &hide);
            return fail(self, if c.timed_out { "The download took too long and was stopped; nothing was put in place.".into() } else { format!("scp failed (exit {}): {}", c.code.map(|c| c.to_string()).unwrap_or_default(), err.trim().chars().take(600).collect::<String>()) });
        }
        // what arrived is looked at before it takes its place
        let got = match transfer::survey(&part) {
            Ok(g) => g,
            Err(m) => {
                cleanup(&part);
                return fail(self, format!("What arrived is not what the server listed: {m}"));
            }
        };
        if got.is_dir != is_dir || got.files.len() != survey.files.len() || got.total != survey.total {
            cleanup(&part);
            return fail(self, format!("What arrived ({} files, {}) is not what the server listed ({} files, {}): it was not put in place.", got.files.len(), transfer::human(got.total), survey.files.len(), transfer::human(survey.total)));
        }
        let sha = if is_dir { None } else { transfer::sha256_file(&part).ok() };
        if let (Some(want), Some(have)) = (&a.sha256, &sha) {
            if want != have {
                cleanup(&part);
                return fail(self, format!("The file that arrived has sha256 {have}, not {want}: it was thrown away and nothing was put in place."));
            }
        }
        if let Err(e) = std::fs::rename(&part, &dest) {
            cleanup(&part);
            return fail(self, format!("It arrived but could not be put at {}: {e}", dest.display()));
        }
        self.log_why(ctx, "get", &t, &what, "finished", "", |x| {
            x.exit_code = Some(0);
            x.note = format!("{} ms{}", started.elapsed().as_millis(), if a.sha256.is_some() { ", sha256 checked" } else { "" });
        });
        ok(json!({
            "host": t.name, "direction": "get", "remote_path": a.remote, "local_path": dest.to_string_lossy(),
            "files": survey.files.len(), "bytes": survey.total, "sha256": sha, "sha256_checked": a.sha256.is_some(),
        }))
    }

    // ------------------------------------------------------------ on this computer

    fn sudo(&self, ctx: &Ctx, args: &Value) -> Value {
        let Some(command) = args.get("command").and_then(Value::as_str).filter(|c| !c.trim().is_empty() && c.len() <= 8000 && !c.contains('\0')) else {
            return no("oso_sudo needs a `command`.");
        };
        if let Some(host) = args.get("host").and_then(Value::as_str).filter(|h| !h.trim().is_empty()) {
            return self.sudo_remote(ctx, host, command, args);
        }
        let timeout = Duration::from_secs(args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT));
        {
            let mut e = self.engine();
            let scope = match Scope::of(&e, ctx) {
                Ok(s) => s,
                Err(m) => return no(m),
            };
            // a locked vault may hide the sudo password: unlock first. No saved password is fine: once the person approves,
            // it runs `sudo -n` (works with NOPASSWD)
            if !e.vault.is_unlocked() {
                return no("oso's vault is locked: ask the person to unlock it, then try again.");
            }
            {
                if let Some(secret) = e.vault.links(LOCAL).sudo.filter(|_| e.vault.get(LOCAL, crate::vault::Kind::Sudo).is_some()) {
                    // in a Space, the password of this computer is one more secret that has to be in it
                    if let Scope::Space(sp) = &scope {
                        if !sp.has_secret(secret) {
                            return no("This Space does not include the sudo password of this computer: the person can add it to the Space in oso.");
                        }
                    }
                }
            }
        }
        match self.ask(ctx, "sudo", "this computer", &format!("sudo {command}"), false, false) {
            Decision::Once | Decision::AlwaysRead | Decision::Hour => self.log(ctx, "sudo", "this computer", command, "allowed", |e| e.reason = "sudo always asks: you allowed it once.".into()),
            Decision::Terminal => {
                self.log(ctx, "sudo", "this computer", command, "denied", |e| {
                    e.note = "the person runs it themselves".into();
                    e.reason = "sudo always asks: you chose to run it yourself in a terminal.".into();
                });
                return no("The user chose to run this themselves, in a terminal. Do not try it again; wait for what they tell you.");
            }
            Decision::Deny => {
                self.log(ctx, "sudo", "this computer", command, "denied", |e| e.reason = "sudo always asks: you denied it (or nobody answered in time).".into());
                return no("The user did not allow this command.");
            }
        }
        let (pw, hide) = {
            let mut e = self.engine();
            let pw = if e.vault.is_unlocked() { e.vault.get(LOCAL, crate::vault::Kind::Sudo).map(Zeroizing::new) } else { None };
            (pw, e.vault.values_to_hide())
        };
        let mut cmd = Command::new(&self.sudo_program);
        let input = match pw {
            Some(mut pw) => {
                // -S: the password comes on stdin, once; -k: a cached ticket is not trusted; no prompt text to confuse the output
                cmd.args(["-S", "-k", "-p", "", "--", "sh", "-c", command]);
                let input = format!("{}\n", pw.as_str()).into_bytes();
                pw.clear();
                Some(input)
            }
            None => {
                // nothing saved: never wait for a password nobody can type
                cmd.args(["-n", "--", "sh", "-c", command]);
                None
            }
        };
        let result = run_capture(cmd, input, timeout);
        self.finish_local(ctx, "sudo", "this computer", command, result, &hide)
    }

    /// `oso_sudo` with a `host`: sudo on a server. The saved sudo password of that server goes to sudo's stdin (`-S`), never into
    /// the command line, so it is not in the remote process list or history. It always asks, production included.
    fn sudo_remote(&self, ctx: &Ctx, host: &str, command: &str, args: &Value) -> Value {
        let timeout = Duration::from_secs(args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT));
        let t = match self.target(ctx, host) {
            Ok(t) => t,
            Err(m) => return no(m),
        };
        if t.policy == AiPolicy::Blocked {
            self.log_why(ctx, "sudo", &t, command, "blocked", "The server's policy is \u{201c}blocked\u{201d}: AI agents cannot use it.", |_| {});
            return no("This server is blocked for AI agents.");
        }
        {
            let mut e = self.engine();
            let scope = match Scope::of(&e, ctx) {
                Ok(s) => s,
                Err(m) => return no(m),
            };
            if !e.vault.is_unlocked() {
                return no("oso's vault is locked: ask the person to unlock it, then try again.");
            }
            {
                if let Some(secret) = e.vault.links(t.id).sudo.filter(|_| e.vault.get(t.id, crate::vault::Kind::Sudo).is_some()) {
                    if let Scope::Space(sp) = &scope {
                        if !sp.has_secret(secret) {
                            return no(format!("This Space does not include the sudo password of {}: the person can add it to the Space in oso.", t.name));
                        }
                    }
                }
            }
        }
        let production = t.env == Some(EnvKind::Production);
        match self.ask(ctx, "sudo", &t.name, &format!("sudo {command}"), production, false) {
            Decision::Once | Decision::AlwaysRead | Decision::Hour => self.log_why(ctx, "sudo", &t, command, "allowed", "sudo always asks: you allowed it once.", |_| {}),
            Decision::Terminal => {
                self.log_why(ctx, "sudo", &t, command, "denied", "sudo always asks: you chose to run it yourself in a terminal.", |e| e.note = "the person runs it themselves".into());
                return no("The user chose to run this themselves, in a terminal. Do not try it again; wait for what they tell you.");
            }
            Decision::Deny => {
                self.log_why(ctx, "sudo", &t, command, "denied", "sudo always asks: you denied it (or nobody answered in time).", |_| {});
                return no("The user did not allow this command.");
            }
        }
        let pw = {
            let mut e = self.engine();
            if e.vault.is_unlocked() { e.vault.get(t.id, crate::vault::Kind::Sudo).map(Zeroizing::new) } else { None }
        };
        // -k: a cached ticket is not trusted; -p '': no prompt text in the output. No saved password: `sudo -n` (NOPASSWD).
        let (input, remote) = match pw {
            Some(mut pw) => {
                let input = format!("{}\n", pw.as_str()).into_bytes();
                pw.clear();
                (Some(input), format!("sudo -S -k -p '' -- sh -c {}", crate::k8s::quote(command)))
            }
            None => (None, format!("sudo -n -- sh -c {}", crate::k8s::quote(command))),
        };
        let started = Instant::now();
        let (result, _, hide) = match self.exec_remote_in(&t, &remote, timeout, input) {
            Ok(r) => r,
            Err(m) => return no(m),
        };
        match result {
            Err(e) => {
                self.log_why(ctx, "sudo", &t, command, "failed", "", |x| x.note = e.chars().take(200).collect());
                no(format!("Could not run it: {e}"))
            }
            Ok(c) => {
                let (stdout, t1) = cap(scrub_patterns(&redact(&c.stdout, &hide)));
                let (stderr, t2) = cap(scrub_patterns(&redact(&c.stderr, &hide)));
                self.log_why(ctx, "sudo", &t, command, "finished", "", |x| {
                    x.exit_code = c.code;
                    x.bytes_out = Some(stdout.len() + stderr.len());
                    x.preview = crate::audit::preview_of(&stdout, &stderr);
                    x.output = crate::audit::output_of(&stdout, &stderr);
                    x.note = format!("{} ms{}", started.elapsed().as_millis(), if c.timed_out { ", timed out" } else { "" });
                });
                ok(json!({ "host": t.name, "exit_code": c.code, "stdout": stdout, "stderr": stderr, "truncated": t1 || t2, "timed_out": c.timed_out }))
            }
        }
    }

    fn run_with(&self, ctx: &Ctx, args: &Value) -> Value {
        let Some(command) = args.get("command").and_then(Value::as_str).filter(|c| !c.trim().is_empty() && c.len() <= 8000 && !c.contains('\0')) else {
            return no("oso_run_with needs a `command` and the `secrets` it needs.");
        };
        let names: Vec<String> = args.get("secrets").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
        if names.is_empty() {
            return no("Say which secrets the command needs, by name (see oso_context).");
        }
        let timeout = Duration::from_secs(args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT));
        let wanted: Vec<(String, String)> = {
            let e = self.engine();
            if !e.vault.is_unlocked() {
                return no("oso's vault is locked: ask the person to unlock it, then try again.");
            }
            let scope = match Scope::of(&e, ctx) {
                Ok(s) => s,
                Err(m) => return no(m),
            };
            let list = e.vault.list();
            let reach = scope.secrets(&e);
            let mut out = vec![];
            for n in &names {
                // a secret outside the scope is answered like one that does not exist
                let Some(m) = list.iter().find(|m| m.name.eq_ignore_ascii_case(n) && reach.contains(&m.id)) else {
                    return no(format!("There is no secret called {n:?} in {}.", scope.place()));
                };
                let Some(var) = m.env_var.clone() else {
                    return no(format!("The secret {n:?} has no environment variable, so it cannot be handed to a command: the person can set one in Secrets."));
                };
                out.push((m.name.clone(), var));
            }
            out
        };
        let shown = wanted.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
        match self.ask(ctx, "run_with", "this computer", &format!("{command}    [with the secrets: {shown}]"), false, false) {
            Decision::Once | Decision::AlwaysRead | Decision::Hour => self.log(ctx, "run_with", "this computer", &format!("{command} [with: {shown}]"), "allowed", |e| e.reason = "Handing secrets to a command always asks: you allowed it once.".into()),
            Decision::Terminal => return no("The user chose to run this themselves, in a terminal. Do not try it again."),
            Decision::Deny => {
                self.log(ctx, "run_with", "this computer", &format!("{command} [with: {shown}]"), "denied", |e| e.reason = "Handing secrets to a command always asks: you denied it (or nobody answered in time).".into());
                return no("The user did not allow this command.");
            }
        }
        let (env, hide) = {
            let mut e = self.engine();
            let mut env = connect::client_env();
            let Some(_) = e.vault.is_unlocked().then_some(()) else { return no("The vault was locked meanwhile.") };
            for (name, var) in &wanted {
                let Some(id) = e.vault.list().into_iter().find(|m| &m.name == name).map(|m| m.id) else { continue };
                if let Some(v) = e.vault.reveal(id) {
                    env.retain(|(k, _)| k != var);
                    env.push((var.clone(), v));
                }
            }
            (env, e.vault.values_to_hide())
        };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]).env_clear().envs(env);
        if let Some(h) = directories::BaseDirs::new() {
            cmd.current_dir(h.home_dir());
        }
        let result = run_capture(cmd, None, timeout);
        self.finish_local(ctx, "run_with", "this computer", &format!("{command} [with: {shown}]"), result, &hide)
    }

    fn finish_local(&self, ctx: &Ctx, action: &str, host: &str, command: &str, result: std::io::Result<Captured>, hide: &[Zeroizing<String>]) -> Value {
        match result {
            Err(e) => {
                self.log(ctx, action, host, command, "failed", |x| x.note = e.to_string());
                no(format!("Could not run it: {e}"))
            }
            Ok(c) => {
                let (stdout, t1) = cap(redact(&c.stdout, hide));
                let (stderr, t2) = cap(redact(&c.stderr, hide));
                self.log(ctx, action, host, command, "finished", |x| {
                    x.exit_code = c.code;
                    x.bytes_out = Some(stdout.len() + stderr.len());
                    x.preview = crate::audit::preview_of(&stdout, &stderr);
                    x.output = crate::audit::output_of(&stdout, &stderr);
                });
                ok(json!({ "exit_code": c.code, "stdout": stdout, "stderr": stderr, "truncated": t1 || t2, "timed_out": c.timed_out }))
            }
        }
    }

    // ------------------------------------------------------------ kubectl

    /// `kubectl` on a saved cluster. Through a server it is an `oso_run` there (the server's rule decides); from this computer
    /// the cluster's own rule decides. Reads can go through unasked, anything else asks, a production cluster always asks.
    fn kubectl(&self, ctx: &Ctx, args: &Value) -> Value {
        let Some(name) = args.get("cluster").and_then(Value::as_str) else {
            return no("oso_kubectl needs `cluster` (see oso_context) and `args` (the words after kubectl).");
        };
        let Some(words) = args.get("args").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>()) else {
            return no("oso_kubectl needs `args`: the words after kubectl, as a list, e.g. [\"get\", \"pods\", \"-A\"].");
        };
        if words.is_empty() || words.len() > 200 || words.iter().any(|w| w.len() > 4000 || w.contains('\0')) {
            return no("`args` is empty, too long, or has a NUL in it.");
        }
        if let Some(why) = crate::k8s::refused_arg(&words) {
            return no(why);
        }
        let timeout_s = args.get("timeout_seconds").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT).clamp(1, MAX_TIMEOUT);
        let (cluster, via) = {
            let mut e = self.engine();
            e.clusters.refresh();
            let c = match e.clusters.find(name) {
                Ok(c) => c.clone(),
                Err(m) => return no(m),
            };
            let via = match c.via_server.filter(|_| !crate::k8s::through_tunnel(&c)) {
                Some(id) => match e.store.server(id) {
                    Some(s) => Some(s.name.clone()),
                    None => return no(format!("The server that cluster {:?} goes through no longer exists: ask the user to edit the cluster in oso.", c.name)),
                },
                None => None,
            };
            (c, via)
        };
        let full = crate::k8s::full_line_args(&cluster, &words);
        if let Some(server) = via {
            return self.run_checked(ctx, &json!({ "host": server, "command": full, "timeout_seconds": timeout_s }), Some(&crate::k8s::asked_line(&cluster, &words)));
        }
        let asked = crate::k8s::asked_line(&cluster, &words);
        let production = cluster.env_kind == Some(EnvKind::Production);
        let host = format!("cluster {}", cluster.name);
        match policy::decide(cluster.ai_policy, cluster.env_kind, &asked) {
            Verdict::Block(why) => {
                self.log(ctx, "kubectl", &host, &asked, "blocked", |e| e.reason = "The cluster's policy is \u{201c}blocked\u{201d}: AI agents cannot use it.".into());
                return no(why);
            }
            Verdict::Auto => self.log(ctx, "kubectl", &host, &asked, "allowed_without_asking", |e| e.reason = "Automatic: the cluster's policy is \u{201c}read-only auto\u{201d} and this command only reads.".into()),
            Verdict::Ask => match self.ask(ctx, "kubectl", &host, &asked, production, false) {
                Decision::Once | Decision::AlwaysRead | Decision::Hour => self.log(ctx, "kubectl", &host, &asked, "allowed", |e| e.reason = if production { "A production cluster always asks: you allowed it once.".into() } else { "You allowed it once.".into() }),
                Decision::Terminal => {
                    self.log(ctx, "kubectl", &host, &asked, "denied", |e| e.reason = "You chose to run it yourself in a terminal.".into());
                    return no("The user chose to run this command themselves, in a terminal. Do not try it again; wait for what they tell you.");
                }
                Decision::Deny => {
                    self.log(ctx, "kubectl", &host, &asked, "denied", |e| e.reason = "You denied it (or nobody answered in time).".into());
                    return no("The user did not allow this command.");
                }
            },
        }
        if let Err(m) = self.ensure_cluster_tunnel(&cluster) {
            return no(m);
        }
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &full]).env_clear().envs(connect::client_env());
        if let Some(h) = directories::BaseDirs::new() {
            cmd.current_dir(h.home_dir());
        }
        let result = run_capture(cmd, None, Duration::from_secs(timeout_s));
        self.finish_local(ctx, "kubectl", &host, &asked, result, &[])
    }

    /// A cluster whose kubectl runs here and reaches the API through a server: the tunnel must be up. It is the cluster's own
    /// tunnel (the one in the Kubernetes panel), started here when it is not already on.
    fn ensure_cluster_tunnel(&self, c: &crate::k8s::Cluster) -> Result<(), String> {
        if !crate::k8s::through_tunnel(c) {
            return Ok(());
        }
        let (server_id, forward_id) = (c.via_server.unwrap_or(0), crate::k8s::TUNNEL_BASE + c.id);
        let state = |e: &mut crate::engine::Engine| e.tunnels().into_iter().find(|t| t.server_id == server_id && t.forward_id == forward_id);
        {
            let mut e = self.engine();
            match state(&mut e) {
                Some(t) if t.state == "up" => return Ok(()),
                _ => {}
            }
            if let Err(err) = e.cluster_tunnel_start(c.id, true) {
                return Err(match err {
                    crate::engine::OpenError::VaultLocked => "oso's vault is locked: ask the person to unlock it, then try again.".to_string(),
                    other => format!("Could not open the tunnel of cluster {:?}: {other:?}", c.name),
                });
            }
        }
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let st = state(&mut self.engine());
            match st {
                Some(t) if t.state == "up" => return Ok(()),
                Some(t) if t.state == "failed" => return Err(format!("The tunnel of cluster {:?} failed: {}", c.name, t.message)),
                _ if Instant::now() > end => return Err(format!("The tunnel of cluster {:?} did not come up in 15 seconds.", c.name)),
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// For the window (the person asked, so nothing is asked again): what a **read-only** kubectl command prints on a cluster.
    /// Anything that is not a read is refused here, whatever the window sends.
    pub fn cluster_read(&self, id: u64, args: &[String]) -> Result<String, String> {
        if args.is_empty() || args.len() > 60 || args.iter().any(|w| w.len() > 500 || w.contains('\0')) {
            return Err("That is not a command oso will run for the list.".into());
        }
        let (cluster, target) = {
            let mut e = self.engine();
            e.clusters.refresh();
            let c = e.clusters.get(id).cloned().ok_or("That cluster no longer exists.")?;
            let t = match c.via_server.filter(|_| !crate::k8s::through_tunnel(&c)) {
                Some(sid) => {
                    let s = e.store.server(sid).ok_or("The server of this cluster no longer exists.")?;
                    if let Some(why) = connect::proxy_problem(&e.store, sid).or_else(|| connect::key_problem(&e.store, sid)) {
                        return Err(why);
                    }
                    if connect::needs_vault(&e.store, sid) && !e.vault.is_unlocked() {
                        return Err("oso's vault is locked: unlock it (the lock at the bottom left), then try again.".into());
                    }
                    Some(Target { id: sid, name: s.name.clone(), policy: s.ai_policy, env: s.env_kind })
                }
                None => None,
            };
            (c, t)
        };
        if !policy::is_read_only(&crate::k8s::asked_line(&cluster, args)) {
            return Err("Only commands that read are run for the lists.".into());
        }
        let full = crate::k8s::full_line_args(&cluster, args);
        let timeout = Duration::from_secs(20);
        let (out, err, code, hide) = match target {
            Some(t) => {
                let (r, _, hide) = self.exec_remote(&t, &full, timeout)?;
                let c = r.map_err(|e| format!("Could not reach the server: {e}"))?;
                if c.timed_out {
                    return Err("The cluster did not answer in time.".into());
                }
                (c.stdout, c.stderr, c.code, hide)
            }
            None => {
                self.ensure_cluster_tunnel(&cluster)?;
                let mut cmd = Command::new("sh");
                cmd.args(["-c", &full]).env_clear().envs(connect::client_env());
                if let Some(h) = directories::BaseDirs::new() {
                    cmd.current_dir(h.home_dir());
                }
                let c = run_capture(cmd, None, timeout).map_err(|e| format!("Could not run kubectl: {e}"))?;
                if c.timed_out {
                    return Err("The cluster did not answer in time.".into());
                }
                (c.stdout, c.stderr, c.code, vec![])
            }
        };
        if code == Some(0) {
            Ok(redact(&out, &hide))
        } else {
            let e = redact(&strip_ansi(if err.trim().is_empty() { &out } else { &err }), &hide);
            Err(e.lines().take(6).collect::<Vec<_>>().join("\n"))
        }
    }

    // ------------------------------------------------------------ tunnels

    /// `oso_tunnel` with a `server`: a tunnel that is not saved (port `local_port` of this computer to `remote_host:remote_port`
    /// seen from the server). Starting it asks the user, always; it is gone when it is stopped or oso closes.
    fn tunnel_adhoc(&self, ctx: &Ctx, server: &str, args: &Value) -> Value {
        let Some(action) = args.get("action").and_then(Value::as_str).filter(|a| matches!(*a, "start" | "stop")) else {
            return no("`action` is start or stop.");
        };
        let port = |k: &str| args.get(k).and_then(Value::as_u64).filter(|p| (1..=65535).contains(p)).map(|p| p as u16);
        let Some(local) = port("local_port") else { return no("A new tunnel needs `local_port` (1-65535, on this computer).") };
        let t = match self.target(ctx, server) {
            Ok(t) => t,
            Err(m) => return no(m),
        };
        let forward_id = (crate::k8s::TUNNEL_BASE << 1) + u64::from(local);
        if action == "stop" {
            self.engine().tunnel_stop(t.id, forward_id);
            self.log_why(ctx, "tunnel", &t, &format!("stop port {local}"), "allowed_without_asking", "Automatic: stopping a tunnel does not ask.", |_| {});
            return ok(json!({ "tunnel": local, "state": "off" }));
        }
        let remote_host = args.get("remote_host").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).unwrap_or("127.0.0.1").to_string();
        if remote_host.len() > 253 || !remote_host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_')) {
            return no("`remote_host` is a host name or an address.");
        }
        let Some(remote) = port("remote_port") else { return no("A new tunnel needs `remote_port` (1-65535, on the remote side).") };
        if t.policy == AiPolicy::Blocked {
            self.log_why(ctx, "tunnel", &t, "new tunnel", "blocked", "The server's policy is \u{201c}blocked\u{201d}: AI agents cannot use it.", |_| {});
            return no("This server is blocked for AI agents.");
        }
        let desc = format!("start a new tunnel: port {local} of this computer -> {remote_host}:{remote} through {}", t.name);
        match self.ask(ctx, "tunnel", &t.name, &desc, t.env == Some(EnvKind::Production), false) {
            Decision::Once | Decision::AlwaysRead | Decision::Hour => self.log_why(ctx, "tunnel", &t, &desc, "allowed", "Starting a tunnel always asks: you allowed it.", |_| {}),
            _ => {
                self.log_why(ctx, "tunnel", &t, &desc, "denied", "Starting a tunnel always asks: you denied it (or nobody answered in time).", |_| {});
                return no("The user did not allow this.");
            }
        }
        let name = args.get("name").and_then(Value::as_str).unwrap_or("").chars().take(60).collect::<String>();
        let fwd = crate::store::Forward { id: forward_id, name, auto: false, kind: crate::store::ForwardKind::Local, bind_port: local, host: remote_host, port: remote };
        if let Err(e) = self.engine().tunnel_start_fwd(t.id, fwd, true) {
            return no(format!("Could not start it: {e:?}"));
        }
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            let st = self.engine().tunnels().into_iter().find(|x| x.server_id == t.id && x.forward_id == forward_id);
            match st {
                Some(x) if x.state != "starting" => return ok(json!({ "local_port": local, "state": x.state, "message": x.message })),
                _ if Instant::now() > end => return ok(json!({ "local_port": local, "state": "starting", "message": "still connecting" })),
                _ => std::thread::sleep(Duration::from_millis(150)),
            }
        }
    }

    fn tunnel(&self, ctx: &Ctx, args: &Value) -> Value {
        if let Some(server) = args.get("server").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return self.tunnel_adhoc(ctx, server, args);
        }
        let (Some(name), Some(action)) = (args.get("name").and_then(Value::as_str), args.get("action").and_then(Value::as_str)) else {
            return no("oso_tunnel needs `name` and `action` (start or stop).");
        };
        if action != "start" && action != "stop" {
            return no("`action` is start or stop.");
        }
        let (server_id, forward_id, server_name, production, desc) = {
            let e = self.engine();
            let scope = match Scope::of(&e, ctx) {
                Ok(s) => s,
                Err(m) => return no(m),
            };
            let in_scope = scope.servers(&e);
            let hits: Vec<(&Server, &crate::store::Forward)> = in_scope.iter().flat_map(|s| s.forwards.iter().map(move |f| (s, f))).filter(|(_, f)| f.name.eq_ignore_ascii_case(name) || (f.name.is_empty() && f.bind_port.to_string() == name)).collect();
            match hits.as_slice() {
                [(s, f)] => (s.id, f.id, s.name.clone(), s.env_kind == Some(EnvKind::Production), format!("{} {} (port {})", action, if f.name.is_empty() { "a tunnel".to_string() } else { f.name.clone() }, f.bind_port)),
                [] => return no(format!("There is no tunnel called {name:?}; oso_context lists them.")),
                _ => return no(format!("More than one tunnel is called {name:?}.")),
            }
        };
        if action == "start" {
            match self.ask(ctx, "tunnel", &server_name, &desc, production, false) {
                Decision::Once | Decision::AlwaysRead | Decision::Hour => {}
                _ => {
                    self.log(ctx, "tunnel", &server_name, &desc, "denied", |e| e.reason = "Starting a tunnel always asks: you denied it (or nobody answered in time).".into());
                    return no("The user did not allow this.");
                }
            }
            self.log(ctx, "tunnel", &server_name, &desc, "allowed", |e| e.reason = "Starting a tunnel always asks: you allowed it.".into());
            if let Err(e) = self.engine().tunnel_start(server_id, forward_id, true) {
                return no(format!("Could not start it: {e:?}"));
            }
            // it takes a moment to be up or to fail
            let end = Instant::now() + Duration::from_secs(8);
            loop {
                let st = self.engine().tunnels().into_iter().find(|t| t.server_id == server_id && t.forward_id == forward_id);
                match st {
                    Some(t) if t.state != "starting" => return ok(json!({ "tunnel": name, "state": t.state, "message": t.message })),
                    _ if Instant::now() > end => return ok(json!({ "tunnel": name, "state": "starting", "message": "still connecting" })),
                    _ => std::thread::sleep(Duration::from_millis(150)),
                }
            }
        }
        self.engine().tunnel_stop(server_id, forward_id);
        self.log(ctx, "tunnel", &server_name, &desc, "allowed_without_asking", |e| e.reason = "Automatic: stopping a tunnel does not ask.".into());
        ok(json!({ "tunnel": name, "state": "off" }))
    }
}

/// `ssh` with its pipes (no password to type).
fn run_plain(opts: SpawnOpts, timeout: Duration, stdin: Option<Vec<u8>>) -> Result<Captured, String> {
    let mut cmd = Command::new(&opts.argv[0]);
    cmd.args(&opts.argv[1..]);
    if let Some(env) = opts.env {
        cmd.env_clear().envs(env);
    }
    run_capture(cmd, stdin, timeout).map_err(|e| e.to_string())
}

/// Printed by the remote side once the login is done: only then is the sudo password written to the terminal.
const READY_MARK: &str = "OSO-LOGIN-DONE-7f3a";

/// `ssh` in a terminal nobody sees, so that the saved password is typed at its prompt. Everything it prints is mixed.
fn run_in_pty(opts: SpawnOpts, timeout: Duration, stdin: Option<Vec<u8>>) -> Result<Captured, String> {
    let mut job = Job::spawn(opts).map_err(|e| format!("{e:#}"))?;
    // the login password comes through SSH_ASKPASS, so the terminal's input is only read by the remote command: the sudo
    // password typed here waits in the terminal until ssh passes it on
    let mut pending = stdin;
    let end = Instant::now() + timeout;
    let code = loop {
        if pending.is_some() && job.output().contains(READY_MARK) {
            if let Some(bytes) = pending.take() {
                job.write(&bytes);
            }
        }
        if let Some(c) = job.poll() {
            break Some(c as i32);
        }
        if Instant::now() >= end {
            job.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    // let the last bytes arrive
    std::thread::sleep(Duration::from_millis(120));
    let text = strip_ansi(&job.output());
    // the question that was answered is not output
    let clean: Vec<&str> = text.lines().filter(|l| {
        let t = l.trim().to_lowercase();
        !(t.contains(&READY_MARK.to_lowercase()) || t.ends_with("password:") || t.contains("passphrase for") && t.ends_with(':'))
    }).collect();
    Ok(Captured { stdout: clean.join("\n"), stderr: String::new(), code, timed_out: code.is_none() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_blanked_out_longest_first() {
        let hide = vec![Zeroizing::new("hunter22".to_string()), Zeroizing::new("hunter22-and-more".to_string())];
        assert_eq!(redact("pw=hunter22-and-more and hunter22!", &hide), "pw=[hidden by oso] and [hidden by oso]!");
        assert_eq!(redact("nothing here", &hide), "nothing here");
    }

    #[test]
    fn a_secret_is_also_blanked_in_base64_and_url_form() {
        let hide = vec![Zeroizing::new("hunter22 & more".to_string())];
        assert_eq!(redact("aHVudGVyMjIgJiBtb3Jl", &hide), "[hidden by oso]");
        assert_eq!(redact("x=hunter22%20%26%20more", &hide), "x=[hidden by oso]");
        // a short secret is not also searched for in its encodings
        let short = vec![Zeroizing::new("abc".to_string())];
        assert_eq!(redact("YWJj", &short), "YWJj");
    }

    #[test]
    fn patterns_that_look_like_secrets_are_blanked() {
        let t = scrub_patterns("DB_PASSWORD=s3cr3t and API_TOKEN=abc123\nPATH=/usr/bin SECRET_FILE=/x\nAuthorization: Bearer abcdefghijklmnopqrstuv\nkey AKIAABCDEFGHIJKLMNOP end\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter\n");
        for gone in ["s3cr3t", "abc123", "abcdefghijklmnopqrstuv", "AKIAABCDEFGHIJKLMNOP", "AAAA"] {
            assert!(!t.contains(gone), "{gone} in {t}");
        }
        assert!(t.contains("PATH=/usr/bin") && t.contains("SECRET_FILE=/x") && t.contains("after"), "{t}");
        assert_eq!(scrub_patterns("plain output 123\n"), "plain output 123\n");
    }

    #[test]
    fn agents_get_their_arguments_understood() {
        let a = normalize_args(json!({ "server": "box", "command": "ls", "timeout_seconds": "30" }));
        assert_eq!((a["host"].as_str(), a["timeout_seconds"].as_u64()), (Some("box"), Some(30)));
        let b = normalize_args(json!({ "name": "web", "action": "start" }));
        assert!(b.get("host").is_none(), "a tunnel's name stays a name");
        let c = normalize_args(json!({ "name": "box", "command": "ls", "timeout": 5 }));
        assert_eq!((c["host"].as_str(), c["timeout_seconds"].as_u64()), (Some("box"), Some(5)));
        assert!(hides_failures("sudo -n true 2>/dev/null; echo after") && !hides_failures("sudo -n systemctl reboot"));
        assert!(ssh_hint("ssh: connect to host x port 22: Connection refused", "").unwrap().contains("rebooting"));
        assert!(ssh_hint("fine", "").is_none());
        assert!(sudo_complained("sudo: a password is required", "") && !sudo_complained("fine", "ok"));
    }

    #[test]
    fn terminal_decoration_is_removed() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}text"), "red text");
    }

    #[test]
    fn long_output_is_cut_on_a_character() {
        let (s, cut) = cap("é".repeat(MAX_OUTPUT));
        assert!(cut && s.len() <= MAX_OUTPUT && s.chars().all(|c| c == 'é'));
        assert!(!cap("short".into()).1);
    }

    #[test]
    fn the_label_says_who_and_where() {
        let c = Ctx { id: 1, pane: 2, space: None, title: "example-api".into(), agent: "claude-code".into() };
        assert_eq!(c.label(), "Claude in example-api, pane 2");
        let c = Ctx { id: 1, pane: 3, space: None, title: "Local".into(), agent: "opencode".into() };
        assert_eq!(c.label(), "Opencode in Local, pane 3");
        let c = Ctx { id: 1, pane: 1, space: None, title: "x".into(), agent: String::new() };
        assert_eq!(c.label(), "An AI agent in x, pane 1");
    }

    #[test]
    fn a_program_that_prints_a_lot_and_one_that_hangs_are_both_handled() {
        let mut big = Command::new("sh");
        big.args(["-c", "head -c 3000000 /dev/zero | tr '\\0' 'a'; echo done >&2"]);
        let c = run_capture(big, None, Duration::from_secs(20)).unwrap();
        assert!(c.stdout.len() <= MAX_OUTPUT + 4096 && c.stderr.contains("done") && c.code == Some(0));
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 30"]);
        let t = Instant::now();
        let c = run_capture(slow, None, Duration::from_millis(300)).unwrap();
        assert!(c.timed_out && t.elapsed() < Duration::from_secs(5));
        let mut cat = Command::new("sh");
        cat.args(["-c", "read x; echo got:$x"]);
        assert!(run_capture(cat, Some(b"hello\n".to_vec()), Duration::from_secs(5)).unwrap().stdout.contains("got:hello"));
    }
}
