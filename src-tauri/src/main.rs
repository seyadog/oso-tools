// oso: the window. Everything it does is in `oso-core` (servers, vault, SSH sessions, the background server);
// this file only connects those to the interface.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use oso_core::daemon::Stream;
use oso_core::engine::{Emit, Engine, ImportRequest, ImportResult, OpenError, SessionInfo, TransferStatus, TunnelStatus, VaultStatus};
use oso_core::store::{Forward, NodeId, Proxy, Server, Store};
use oso_core::vault::{SecretMeta, Vault};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

struct AppState {
    /// What AI agents asked and the person has not answered yet.
    approvals: Arc<oso_core::approvals::Approvals>,
    /// Shared with oso's ssh-agent, which signs with the keys of the vault while it is unlocked.
    engine: Arc<Mutex<Engine>>,
}

/// The agents' handler, which the window also uses to read a cluster for its lists.
struct HandlerHolder(Arc<oso_core::agent_api::Handler>);

/// Keeps the command line's socket open as long as the app runs.
struct ControlHolder(#[allow(dead_code)] Option<oso_core::control::Control>);

/// Keeps the agent alive as long as the app runs (dropping it removes its socket).
struct AgentHolder(#[allow(dead_code)] Option<oso_core::agent::Agent>);

type Res<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

/// What the window hears about a session. Bytes travel as base64.
fn payload(sid: u64, ev: Stream) -> Value {
    match ev {
        Stream::Snapshot { replay, screen, rows, cols, exit } => json!({
            "sid": sid, "kind": "snapshot", "replay": B64.encode(replay), "screen": B64.encode(screen),
            "rows": rows, "cols": cols, "exit": exit,
        }),
        Stream::Output(b) => json!({ "sid": sid, "kind": "output", "data": B64.encode(b) }),
        Stream::Exit(code) => json!({ "sid": sid, "kind": "exit", "code": code }),
        Stream::Sudo(on) => json!({ "sid": sid, "kind": "sudo", "on": on }),
        Stream::Lost => json!({ "sid": sid, "kind": "lost" }),
    }
}

fn node(kind: &str, id: u64) -> Res<NodeId> {
    match kind {
        "folder" => Ok(NodeId::Folder(id)),
        "server" => Ok(NodeId::Server(id)),
        _ => Err("unknown kind".into()),
    }
}

fn open_err(e: OpenError) -> String {
    match e {
        OpenError::VaultLocked => "vault_locked".into(),
        OpenError::NoSuchServer => "This server no longer exists".into(),
        OpenError::Network { wanted, current } => format!("network:{wanted}|{current}"),
        OpenError::Other(m) => m,
    }
}

/// Only the files the window itself keeps may be read or written through the window.
fn config_path(name: &str) -> Res<std::path::PathBuf> {
    match name {
        "workspace.json" | "hotkeys.json" | "snippets.json" | "selftest.flag" | "selftest.out" => Ok(Store::config_dir().join(name)),
        _ => Err("not allowed".into()),
    }
}

macro_rules! engine {
    ($state:expr) => {
        $state.engine.lock().map_err(|_| "internal error: the engine is stuck".to_string())?
    };
}

/// Which colour each project (a folder an agent works in) wears: its index in the window's palette.
#[tauri::command]
fn project_colors() -> Res<Value> {
    let path = oso_core::store::Store::config_dir().join("settings.json");
    let file = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    Ok(file.and_then(|f| f.get("project_colors").cloned()).filter(|v| v.is_object()).unwrap_or_else(|| serde_json::json!({})))
}

#[tauri::command]
fn project_colors_save(colors: Value) -> Res<()> {
    if !colors.is_object() {
        return Err("colors must be a map".into());
    }
    oso_core::settings::save_key_in(&oso_core::store::Store::config_dir(), "project_colors", colors);
    Ok(())
}

#[tauri::command]
fn tree(state: State<AppState>) -> Res<Value> {
    Ok(engine!(state).tree())
}

#[tauri::command]
fn vault_status(state: State<AppState>) -> Res<VaultStatus> {
    Ok(engine!(state).vault_status())
}

/// The small window that only asks for the master password. It is there at most once; its page closes it when the vault is open.
fn open_unlock_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("unlock") {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let built = tauri::WebviewWindowBuilder::new(app, "unlock", tauri::WebviewUrl::App("index.html?unlock".into()))
        .title("oso: unlock the vault")
        .inner_size(400.0, 210.0)
        .resizable(false)
        .always_on_top(true)
        .center()
        .focused(true)
        .build();
    if let Err(e) = built {
        eprintln!("oso: could not open the unlock window ({e})");
    }
}

#[tauri::command]
fn close_unlock_window(app: AppHandle) {
    if let Some(w) = app.get_webview_window("unlock") {
        let _ = w.destroy();
    }
}

#[tauri::command]
fn vault_unlock(state: State<AppState>, master: String) -> Res<()> {
    engine!(state).vault_unlock(&master)
}

#[tauri::command]
fn vault_lock(state: State<AppState>) -> Res<()> {
    engine!(state).vault_lock();
    Ok(())
}

#[tauri::command]
fn vault_reveal(state: State<AppState>, server_id: u64, sudo: bool) -> Res<Option<String>> {
    engine!(state).vault_reveal(server_id, sudo).map_err(err)
}

#[tauri::command]
fn vault_set(state: State<AppState>, server_id: u64, sudo: bool, secret: Option<String>) -> Res<()> {
    engine!(state).vault_set(server_id, sudo, secret.as_deref()).map_err(err)
}

#[tauri::command]
fn vault_change_master(state: State<AppState>, master: String) -> Res<()> {
    engine!(state).vault_change_master(&master).map_err(err)
}

/// Works in this Space (`null`: General). Nothing is switched by itself: `space_account_changes` says which accounts the
/// Space asks for, and the window asks the person before using `account_use`.
#[tauri::command]
fn set_active_space(state: State<AppState>, id: Option<u64>) -> Res<()> {
    engine!(state).set_active_space(id).map_err(err)
}

/// The accounts this Space (or General) asks for that are not the ones in use.
#[tauri::command]
fn space_account_changes(state: State<AppState>, id: Option<u64>) -> Res<Vec<oso_core::engine::AccountChange>> {
    Ok(engine!(state).account_changes(id))
}

/// What a Space (or General: `null`) fixes: accounts, proxy, cloud settings, the production mark.
#[tauri::command]
fn space_settings(state: State<AppState>, id: Option<u64>) -> Res<oso_core::spaces::SpaceSettings> {
    Ok(engine!(state).space_settings(id))
}

#[tauri::command]
fn space_set_settings(state: State<AppState>, id: Option<u64>, settings: oso_core::spaces::SpaceSettings) -> Res<()> {
    engine!(state).space_set_settings(id, settings).map_err(err)
}

/// Puts a server, a folder or a secret in one Space, or (`null`) in General. `kind`: `server`, `folder` or `secret`.
#[tauri::command]
fn move_to_space(state: State<AppState>, kind: String, id: u64, space: Option<u64>) -> Res<()> {
    let mut e = engine!(state);
    match kind.as_str() {
        "server" => e.server_set_space(id, space),
        "folder" => e.folder_set_space(id, space),
        "secret" => e.secret_set_space(id, space),
        _ => return Err("unknown kind".into()),
    }
    .map_err(err)
}

/// The Space each secret is in (secret id → Space id; the ones that are not here are General's).
#[tauri::command]
fn secret_spaces(state: State<AppState>) -> Res<std::collections::HashMap<u64, u64>> {
    Ok(engine!(state).secret_spaces())
}

/// The secret that is this computer's sudo password, if there is one.
#[tauri::command]
fn local_sudo_secret(state: State<AppState>) -> Res<Option<u64>> {
    Ok(engine!(state).vault.links(0).sudo)
}

/// What turning the old profiles into Spaces did at start-up, once (then `null`).
#[tauri::command]
fn space_profile_migration(state: State<AppState>) -> Res<Option<oso_core::spaces::ProfileMigration>> {
    Ok(engine!(state).spaces.take_profile_migration())
}

#[tauri::command]
fn accounts(state: State<AppState>) -> Res<oso_core::accounts::AccountsView> {
    Ok(engine!(state).accounts())
}

#[tauri::command]
fn account_use(state: State<AppState>, tool: String, id: String) -> Res<()> {
    engine!(state).account_use(&tool, &id).map_err(err)
}

#[tauri::command]
fn network_set(state: State<AppState>, id: String, on: bool) -> Res<()> {
    engine!(state).network_set(&id, on).map_err(err)
}

#[tauri::command]
fn network_accept(state: State<AppState>, server_id: u64) -> Res<()> {
    engine!(state).network_accept(server_id);
    Ok(())
}

#[tauri::command]
fn set_view_all(state: State<AppState>, all: bool) -> Res<()> {
    engine!(state).set_view_all(all);
    Ok(())
}

#[tauri::command]
fn proxy_save(state: State<AppState>, proxy: Proxy) -> Res<u64> {
    engine!(state).proxy_save(proxy).map_err(err)
}

#[tauri::command]
fn proxy_delete(state: State<AppState>, id: u64) -> Res<()> {
    engine!(state).proxy_delete(id).map_err(err)
}

/// The person's answer to what an AI agent asked: `once`, `always_read`, `deny` or `terminal`.
#[tauri::command]
fn approval_answer(state: State<AppState>, id: u64, decision: String) -> Res<bool> {
    let d = match decision.as_str() {
        "once" => oso_core::approvals::Decision::Once,
        "always_read" => oso_core::approvals::Decision::AlwaysRead,
        "hour" => oso_core::approvals::Decision::Hour,
        "terminal" => oso_core::approvals::Decision::Terminal,
        _ => oso_core::approvals::Decision::Deny,
    };
    Ok(state.approvals.answer(id, d))
}

/// The last lines of what agents asked and what happened (`audit.jsonl`), newest last.
#[tauri::command]
fn audit_recent(state: State<AppState>, limit: usize) -> Res<Vec<Value>> {
    let path = engine!(state).store_path().with_file_name("audit.jsonl");
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    Ok(lines[lines.len().saturating_sub(limit.min(500))..].iter().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

/// What agents asked, one entry per request (decided how, and how it ended), oldest first: the activity panel.
#[tauri::command]
fn agent_activity(state: State<AppState>, limit: usize) -> Res<Vec<oso_core::audit::Activity>> {
    let path = engine!(state).store_path().with_file_name("audit.jsonl");
    Ok(oso_core::audit::recent_activity(&path, limit.clamp(1, 300)))
}

/// The whole command and output of one request, for the Details of a card in the panel.
#[tauri::command]
fn agent_activity_detail(state: State<AppState>, id: u64) -> Res<Option<oso_core::audit::Detail>> {
    let path = engine!(state).store_path().with_file_name("audit.jsonl");
    Ok(oso_core::audit::find_detail(&path, id))
}

#[tauri::command]
fn allow_all(state: State<AppState>) -> bool {
    state.approvals.allow_all()
}

/// Allow all / Ask: kept on disk, so it is the same after a restart or a reboot.
#[tauri::command]
fn set_allow_all(state: State<AppState>, on: bool) {
    state.approvals.set_allow_all(on);
    oso_core::settings::save_key_in(&oso_core::store::Store::config_dir(), "allow_all", json!(on));
}

#[tauri::command]
fn allow_prod(state: State<AppState>) -> bool {
    state.approvals.allow_prod()
}

/// "Allow all, production too": its own switch, kept on disk like the other.
#[tauri::command]
fn set_allow_prod(state: State<AppState>, on: bool) {
    state.approvals.set_allow_prod(on);
    oso_core::settings::save_key_in(&oso_core::store::Store::config_dir(), "allow_prod", json!(on));
}

#[tauri::command]
fn vault_minutes() -> u64 {
    oso_core::settings::Settings::load().vault_minutes
}

#[tauri::command]
fn set_vault_minutes(minutes: u64) {
    oso_core::settings::save_key_in(&oso_core::store::Store::config_dir(), "vault_minutes", json!(minutes.clamp(5, 24 * 60)));
}

#[tauri::command]
fn agents_paused() -> bool {
    oso_core::agent_api::paused()
}

#[tauri::command]
fn set_agents_paused(on: bool) {
    oso_core::agent_api::set_paused(on);
}

/// Whether a server answers on its port (a plain connection, no login). Servers reached through another one cannot be checked this way.
#[tauri::command]
fn server_ping(host: String, port: u16) -> bool {
    use std::net::ToSocketAddrs;
    (host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.next()).is_some_and(|addr| std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok())
}

/// Copies servers and the (already encrypted) vault into one file in the home folder; returns its path.
#[tauri::command]
fn backup_now() -> Result<String, String> {
    let dir = oso_core::store::Store::config_dir();
    let home = std::env::var("HOME").map_err(|e| e.to_string())?;
    let stamp = std::process::Command::new("date").arg("+%Y%m%d-%H%M").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_else(|| "now".into());
    let out = format!("{home}/oso-backup-{stamp}.tar.gz");
    let files: Vec<&str> = ["servers.json", "vault.json", "settings.json"].into_iter().filter(|f| dir.join(f).exists()).collect();
    if files.is_empty() {
        return Err("nothing to back up".into());
    }
    let st = std::process::Command::new("tar").arg("-czf").arg(&out).arg("-C").arg(&dir).args(&files).status().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("tar failed".into());
    }
    let _ = std::fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    Ok(out)
}

/// The names in a folder, for the key-file picker (never file contents). Starts at ~/.ssh; `~` is the home folder.
#[tauri::command]
fn list_dir(path: String) -> Result<Value, String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let want = if path.is_empty() { format!("{home}/.ssh") } else if let Some(rest) = path.strip_prefix('~') { format!("{home}{rest}") } else { path };
    let dir = std::fs::canonicalize(&want).map_err(|e| format!("{want}: {e}"))?;
    let mut entries: Vec<(bool, String)> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| (e.path().is_dir(), e.file_name().to_string_lossy().into_owned()))
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));
    let shown = |p: &std::path::Path| match p.strip_prefix(&home) {
        Ok(r) if !home.is_empty() => format!("~/{}", r.display()).trim_end_matches('/').to_string(),
        _ => p.display().to_string(),
    };
    Ok(json!({
        "path": dir.to_string_lossy(),
        "shown": shown(&dir),
        "parent": dir.parent().map(|p| p.to_string_lossy().into_owned()),
        "entries": entries.iter().map(|(d, n)| json!({ "name": n, "dir": d })).collect::<Vec<_>>(),
    }))
}

/// Who is using this computer, for the label of a terminal ("tab 1 · Local · me").
#[tauri::command]
fn local_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| std::process::Command::new("id").arg("-un").output().ok().and_then(|o| String::from_utf8(o.stdout).ok()).map(|s| s.trim().to_string()))
        .unwrap_or_default()
}

fn agent_of(name: &str) -> Res<oso_core::integration::Agent> {
    oso_core::integration::Agent::parse(name).ok_or_else(|| "unknown agent".to_string())
}

fn home_dir() -> Res<std::path::PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()).ok_or_else(|| "no home folder".to_string())
}

/// Which AI agents already have `oso mcp` registered (reads their files, changes nothing).
#[tauri::command]
fn integration_status() -> Res<Value> {
    let home = home_dir()?;
    use oso_core::integration::{Agent, installed};
    Ok(json!({ "claude": installed(Agent::Claude, &home), "opencode": installed(Agent::Opencode, &home), "codex": installed(Agent::Codex, &home) }))
}

/// What installing (or removing) would change in the agent's files, line by line. Writes nothing.
#[tauri::command]
fn integration_plan(agent: String, install: bool) -> Res<Value> {
    let (agent, home) = (agent_of(&agent)?, home_dir()?);
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "oso".into());
    let plan = if install { oso_core::integration::plan_install(agent, &home, &exe) } else { oso_core::integration::plan_uninstall(agent, &home) }.map_err(err)?;
    Ok(Value::Array(plan.iter().map(|c| json!({ "path": c.path.to_string_lossy(), "changed": c.changed(), "diff": c.diff() })).collect()))
}

/// Does it, after the window showed the plan and the person pressed the button. A copy of each old file is kept.
#[tauri::command]
fn integration_apply(agent: String, install: bool) -> Res<Vec<String>> {
    let (agent, home) = (agent_of(&agent)?, home_dir()?);
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "oso".into());
    let plan = if install { oso_core::integration::plan_install(agent, &home, &exe) } else { oso_core::integration::plan_uninstall(agent, &home) }.map_err(err)?;
    Ok(oso_core::integration::apply(&plan).map_err(err)?.iter().map(|p| p.to_string_lossy().into_owned()).collect())
}

#[tauri::command]
fn totp_code(state: State<AppState>, id: u64) -> Res<Value> {
    let (code, left) = engine!(state).totp_code(id).map_err(err)?;
    Ok(json!({ "code": code, "seconds_left": left }))
}

#[tauri::command]
fn server_set_totp(state: State<AppState>, server_id: u64, secret: Option<u64>) -> Res<()> {
    engine!(state).server_set_totp(server_id, secret).map_err(err)
}

#[tauri::command]
fn env_preview(state: State<AppState>, dir: String) -> Res<Vec<oso_core::envscan::EnvFile>> {
    Ok(engine!(state).env_preview(&oso_core::connect::expand_tilde(&dir)))
}

#[tauri::command]
fn env_import(state: State<AppState>, dir: String, choices: Vec<oso_core::envscan::EnvChoice>) -> Res<Value> {
    let s = engine!(state).env_import(&oso_core::connect::expand_tilde(&dir), &choices).map_err(err)?;
    Ok(json!({ "added": s.added, "skipped": s.skipped, "originals": s.originals }))
}

/// Only called after the window asked the person, with "keep them" as the first answer.
#[tauri::command]
fn env_delete(state: State<AppState>, dir: String, paths: Vec<String>) -> Res<Vec<String>> {
    engine!(state).env_delete(&oso_core::connect::expand_tilde(&dir), &paths).map_err(err)
}

#[tauri::command]
fn proton_preview(state: State<AppState>, path: String) -> Res<Vec<oso_core::envscan::ProtonItem>> {
    engine!(state).proton_preview(&oso_core::connect::expand_tilde(&path)).map_err(err)
}

#[tauri::command]
fn proton_import(state: State<AppState>, path: String, which: Vec<usize>) -> Res<Value> {
    let s = engine!(state).proton_import(&oso_core::connect::expand_tilde(&path), &which).map_err(err)?;
    Ok(json!({ "added": s.added, "skipped": s.skipped, "originals": [] }))
}

#[tauri::command]
fn cloud_options(state: State<AppState>) -> Res<oso_core::cloud::CloudOptions> {
    Ok(engine!(state).cloud_options())
}

#[tauri::command]
fn import_preview(state: State<AppState>) -> Res<oso_core::ssh_import::Preview> {
    Ok(engine!(state).import_preview(None))
}

#[tauri::command]
fn import_apply(state: State<AppState>, request: ImportRequest) -> Res<ImportResult> {
    engine!(state).import_apply(None, request).map_err(err)
}

/// Only called after the window asked the person, with "keep them" as the first choice.
#[tauri::command]
fn import_delete_originals(state: State<AppState>, paths: Vec<String>) -> Res<Vec<String>> {
    engine!(state).import_delete_originals(None, &paths).map_err(err)
}

#[tauri::command]
fn server_set_key(state: State<AppState>, server_id: u64, secret: Option<u64>) -> Res<()> {
    engine!(state).server_set_key(server_id, secret).map_err(err)
}

#[tauri::command]
fn secret_list(state: State<AppState>) -> Res<Vec<SecretMeta>> {
    engine!(state).secret_list().map_err(err)
}

#[tauri::command]
fn secret_save(state: State<AppState>, meta: SecretMeta, value: Option<String>) -> Res<u64> {
    engine!(state).secret_save(meta, value.as_deref()).map_err(err)
}

#[tauri::command]
fn secret_delete(state: State<AppState>, id: u64) -> Res<()> {
    engine!(state).secret_delete(id).map_err(err)
}

#[tauri::command]
fn secret_reveal(state: State<AppState>, id: u64) -> Res<String> {
    engine!(state).secret_reveal(id).map_err(err)
}

#[tauri::command]
fn save_server(state: State<AppState>, server: Server, login: Option<String>, sudo: Option<String>) -> Res<u64> {
    engine!(state).save_server(server, login.as_deref(), sudo.as_deref()).map_err(err)
}

#[tauri::command]
fn add_folder(state: State<AppState>, name: String, parent: Option<u64>) -> Res<u64> {
    engine!(state).add_folder(name, parent).map_err(err)
}

#[tauri::command]
fn rename_folder(state: State<AppState>, id: u64, name: String) -> Res<()> {
    engine!(state).rename_folder(id, name).map_err(err)
}

#[tauri::command]
fn set_folder_open(state: State<AppState>, id: u64, open: bool) -> Res<()> {
    engine!(state).set_folder_open(id, open).map_err(err)
}

#[tauri::command]
fn delete_node(state: State<AppState>, kind: String, id: u64) -> Res<()> {
    engine!(state).delete_node(node(&kind, id)?).map(|_| ()).map_err(err)
}

#[tauri::command]
fn move_into(state: State<AppState>, kind: String, id: u64, dest: Option<u64>) -> Res<bool> {
    engine!(state).move_into(node(&kind, id)?, dest).map_err(err)
}

#[tauri::command]
fn open_session(state: State<AppState>, server_id: u64, rows: u16, cols: u16, use_vault: bool, space: Option<u64>, cwd: Option<String>) -> Res<SessionInfo> {
    engine!(state).open_in(server_id, rows, cols, use_vault, oso_core::engine::OpenCtx { space, cwd }).map_err(open_err)
}

/// The saved Kubernetes clusters.
#[tauri::command]
fn cluster_list(state: State<AppState>) -> Res<Vec<oso_core::k8s::Cluster>> {
    let mut e = engine!(state);
    e.clusters.refresh();
    Ok(e.clusters.list().to_vec())
}

/// Saves a cluster (id 0: a new one) and returns its id.
#[tauri::command]
fn cluster_save(state: State<AppState>, cluster: oso_core::k8s::Cluster) -> Res<u64> {
    let mut e = engine!(state);
    let id = e.clusters.save(cluster).map_err(err)?;
    // its address or ports may have changed: the tunnel is switched on again by the person
    e.cluster_tunnel_stop(id);
    Ok(id)
}

/// Switches on the tunnel of a cluster reached through a server (its API on a port of this computer).
#[tauri::command]
fn cluster_tunnel_start(state: State<AppState>, id: u64, use_vault: bool) -> Res<()> {
    engine!(state).cluster_tunnel_start(id, use_vault).map_err(open_err)
}

#[tauri::command]
fn cluster_tunnel_stop(state: State<AppState>, id: u64) -> Res<()> {
    engine!(state).cluster_tunnel_stop(id);
    Ok(())
}

#[tauri::command]
fn cluster_delete(state: State<AppState>, id: u64) -> Res<()> {
    let mut e = engine!(state);
    e.cluster_tunnel_stop(id);
    e.clusters.delete(id).map_err(err)
}

/// The kubectl command line of a cluster (its flags included), to type in a terminal.
#[tauri::command]
fn cluster_line(state: State<AppState>, id: u64, rest: String) -> Res<String> {
    let e = engine!(state);
    let c = e.clusters.get(id).ok_or_else(|| "That cluster no longer exists.".to_string())?;
    Ok(oso_core::k8s::full_line(c, &rest))
}

/// What a kubectl command that only reads prints on a cluster (for the lists in the panel).
#[tauri::command]
async fn cluster_read(state: State<'_, HandlerHolder>, id: u64, args: Vec<String>) -> Res<String> {
    let handler = Arc::clone(&state.0);
    tauri::async_runtime::spawn_blocking(move || handler.cluster_read(id, &args)).await.map_err(|e| e.to_string())?
}

/// The saved Spaces.
#[tauri::command]
fn space_list(state: State<AppState>) -> Res<Vec<oso_core::spaces::Space>> {
    Ok(engine!(state).spaces_list())
}

/// Saves a Space (id 0: a new one) and returns its id.
#[tauri::command]
fn space_save(state: State<AppState>, space: oso_core::spaces::Space) -> Res<u64> {
    engine!(state).space_save(&space).map_err(err)
}

#[tauri::command]
fn space_delete(state: State<AppState>, id: u64) -> Res<()> {
    engine!(state).space_delete(id).map_err(err)
}

/// What the migration of `groups.json` did at start-up, once (then `None`).
#[tauri::command]
fn space_migration(state: State<AppState>) -> Res<Option<oso_core::spaces::Migration>> {
    Ok(engine!(state).spaces.take_migration())
}

#[tauri::command]
fn reconnect_session(state: State<AppState>, sid: u64, rows: u16, cols: u16, use_vault: bool) -> Res<SessionInfo> {
    engine!(state).reconnect(sid, rows, cols, use_vault).map_err(open_err)
}

#[tauri::command]
fn restore_sessions(state: State<AppState>, rows: u16, cols: u16) -> Res<Vec<SessionInfo>> {
    engine!(state).restore(rows, cols).map_err(err)
}

#[tauri::command]
fn write_session(state: State<AppState>, sid: u64, data: String) -> Res<()> {
    engine!(state).write(sid, data.as_bytes());
    Ok(())
}

#[tauri::command]
fn write_session_bytes(state: State<AppState>, sid: u64, b64: String) -> Res<()> {
    let bytes = B64.decode(b64).map_err(err)?;
    engine!(state).write(sid, &bytes);
    Ok(())
}

#[tauri::command]
fn resize_session(state: State<AppState>, sid: u64, rows: u16, cols: u16) -> Res<()> {
    engine!(state).resize(sid, rows, cols);
    Ok(())
}

#[tauri::command]
fn close_session(state: State<AppState>, sid: u64) -> Res<()> {
    engine!(state).close(sid);
    Ok(())
}

#[tauri::command]
fn set_meta(state: State<AppState>, sid: u64, meta: Value) -> Res<()> {
    engine!(state).set_meta(sid, &meta);
    Ok(())
}

#[tauri::command]
fn fill_sudo(state: State<AppState>, sid: u64, server_id: u64) -> Res<()> {
    engine!(state).fill_sudo(sid, server_id).map_err(err)
}

#[tauri::command]
fn forget_host_key(host: String) -> Res<String> {
    oso_core::known_hosts::forget(&host, None).map_err(err)
}

#[tauri::command]
fn set_forwards(state: State<AppState>, server_id: u64, forwards: Vec<Forward>) -> Res<()> {
    engine!(state).set_forwards(server_id, forwards).map_err(err)
}

#[tauri::command]
fn tunnel_start(state: State<AppState>, server_id: u64, forward_id: u64, use_vault: bool) -> Res<()> {
    engine!(state).tunnel_start(server_id, forward_id, use_vault).map_err(open_err)
}

#[tauri::command]
fn tunnel_stop(state: State<AppState>, server_id: u64, forward_id: u64) -> Res<()> {
    engine!(state).tunnel_stop(server_id, forward_id);
    Ok(())
}

#[tauri::command]
fn tunnels(state: State<AppState>) -> Res<Vec<TunnelStatus>> {
    Ok(engine!(state).tunnels())
}

#[tauri::command]
fn transfer_start(state: State<AppState>, server_id: u64, upload: bool, local: Vec<String>, remote: String, use_vault: bool) -> Res<u64> {
    engine!(state).transfer_start(server_id, upload, local, &remote, use_vault).map_err(open_err)
}

#[tauri::command]
fn transfers(state: State<AppState>) -> Res<Vec<TransferStatus>> {
    Ok(engine!(state).transfers())
}

#[tauri::command]
fn transfer_clear(state: State<AppState>, id: u64) -> Res<()> {
    engine!(state).transfer_clear(id);
    Ok(())
}

/// Opens a tunnel's address in the browser. Only `http(s)://localhost` or `127.0.0.1` with a port: nothing else is launched.
fn is_local_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")) else { return false };
    let host_port = rest.split('/').next().unwrap_or("");
    let Some((host, port)) = host_port.split_once(':') else { return false };
    (host == "localhost" || host == "127.0.0.1") && !port.is_empty() && port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit())
}

#[tauri::command]
fn open_url(url: String) -> Res<()> {
    if !is_local_url(&url) {
        return Err("only the address of a tunnel on this computer can be opened".into());
    }
    let mut c = std::process::Command::new("xdg-open")
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("could not open the browser: {e}"))?;
    std::thread::spawn(move || {
        let _ = c.wait();
    });
    Ok(())
}

/// A desktop notification (the ones of the desktop itself, through `notify-send`). Quietly nothing if there is none.
#[tauri::command]
fn notify(title: String, body: String) {
    let cut = |s: String| s.chars().take(200).collect::<String>();
    let child = std::process::Command::new("notify-send")
        .args(["--app-name=oso", "--icon=oso", "--"])
        .arg(cut(title))
        .arg(cut(body))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut c) = child {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

/// A desktop notification about an agent. When it can (a `notify-send` that knows actions), clicking it raises oso and
/// asks the window to go to that terminal.
#[tauri::command]
fn notify_agent(app: tauri::AppHandle, title: String, body: String, sid: u64) {
    let cut = |s: String| s.chars().take(200).collect::<String>();
    let child = std::process::Command::new("notify-send")
        // one card at a time (a new one replaces the old) and it goes away by itself: they used to pile up for hours
        .args(["--app-name=oso", "--icon=oso", "--action=default=Open", "--expire-time=120000", "--hint=string:x-canonical-private-synchronous:oso-agent"])
        .arg("--")
        .arg(cut(title))
        .arg(cut(body))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(c) = child {
        std::thread::spawn(move || {
            let Ok(out) = c.wait_with_output() else { return };
            // it prints the name of the action when the notification was clicked
            if String::from_utf8_lossy(&out.stdout).trim() == "default" {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
                let _ = app.emit("notify-click", sid);
            }
        });
    }
}

/// The agents running in this window's terminals and what each is doing (`pending`: terminals with a request waiting).
#[tauri::command]
fn agent_status(state: State<AppState>, pending: Vec<u64>) -> Res<Vec<oso_core::agents::Status>> {
    Ok(engine!(state).agent_status(&pending))
}

#[tauri::command]
fn agent_ack(state: State<AppState>, sid: u64) -> Res<()> {
    engine!(state).agent_ack(sid);
    Ok(())
}

#[tauri::command]
fn agent_kinds(state: State<AppState>) -> Res<Vec<oso_core::agents::AgentKind>> {
    Ok(engine!(state).agent_kinds())
}

#[tauri::command]
fn agent_kinds_save(state: State<AppState>, kinds: Vec<oso_core::agents::AgentKind>) -> Res<()> {
    engine!(state).agent_kinds_save(&kinds)
}

/// What the person is looking at, for an agent that is told "this server": the selected server, the servers with an ssh
/// session open, and the server of the terminal in front. Ids only; the engine answers with names, and only in scope.
#[tauri::command]
fn focus_update(state: State<AppState>, selected: Option<u64>, open: Vec<u64>, active: Option<u64>) -> Res<()> {
    engine!(state).set_focus(oso_core::engine::Focus { selected, open, active });
    Ok(())
}

/// `git worktree add -b <branch>` next to the repository; returns the new folder.
#[tauri::command]
fn worktree_add(repo: String, branch: String) -> Res<String> {
    let repo = oso_core::spaces::expand_home(&repo);
    oso_core::agents::worktree_add(&repo, branch.trim()).map(|p| p.to_string_lossy().into_owned())
}

/// A sound for the window to play: one of the desktop's theme (`system`: "complete" or "message") or a file (`file`: a path).
#[tauri::command]
fn sound_load(kind: String, value: String) -> Res<oso_core::sounds::SoundData> {
    let path = match kind.as_str() {
        "system" => oso_core::sounds::find_system(&value, &oso_core::sounds::data_dirs()).ok_or("this desktop has no such sound")?,
        "file" => oso_core::spaces::expand_home(&value),
        _ => return Err("unknown kind of sound".into()),
    };
    let (mime, bytes) = oso_core::sounds::load(&path).map_err(err)?;
    Ok(oso_core::sounds::SoundData { mime: mime.into(), b64: B64.encode(bytes) })
}

#[tauri::command]
fn read_config(name: String) -> Res<Option<String>> {
    let path = config_path(&name)?;
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

#[tauri::command]
fn write_config(name: String, text: String) -> Res<()> {
    let path = config_path(&name)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(err)?;
    std::fs::rename(tmp, path).map_err(err)
}

fn build_engine(handle: AppHandle) -> anyhow::Result<Engine> {
    let store = Store::load()?;
    let vault = Vault::new(Store::config_dir().join("vault.json"));
    let emit: Emit = Arc::new(move |sid, ev| {
        let _ = handle.emit("session", payload(sid, ev));
    });
    let mut engine = Engine::new(store, vault, emit);
    if let Err(e) = engine.connect_daemon() {
        eprintln!("oso: no background server ({e:#}); sessions will end with the window");
    }
    Ok(engine)
}

/// The menu of the icon in the top bar: open, switch GitHub / Tailscale account (only when there is more than one), lock, quit.
fn build_tray_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(app, "open", "Open oso", true, None::<&str>)?)?;
    let view = app.try_state::<AppState>().and_then(|st| st.engine.lock().ok().map(|e| e.accounts())).unwrap_or_default();
    // each tailscaled that runs on this computer (the normal one, a headscale one…): one click turns it on or off
    let nets = tailnets();
    if nets.len() >= 2 {
        let sub = Submenu::with_id(app, "sub:tailnets", "Tailscale networks", true)?;
        for (sock, label, running) in &nets {
            sub.append(&CheckMenuItem::with_id(app, format!("ts:{sock}"), label, true, *running, None::<&str>)?)?;
        }
        menu.append(&PredefinedMenuItem::separator(app)?)?;
        menu.append(&sub)?;
    }
    for (tool, title, list) in [("github", "GitHub", &view.github)] {
        if list.accounts.len() < 2 {
            continue;
        }
        let sub = Submenu::with_id(app, format!("sub:{tool}"), title, true)?;
        for a in &list.accounts {
            let label = if a.detail.is_empty() { a.name.clone() } else { format!("{} · {}", a.name, a.detail) };
            sub.append(&CheckMenuItem::with_id(app, format!("acct:{tool}:{}", a.id), label, true, a.active, None::<&str>)?)?;
        }
        menu.append(&PredefinedMenuItem::separator(app)?)?;
        menu.append(&sub)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "lock", "Lock the vault", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit oso", true, None::<&str>)?)?;
    Ok(menu)
}

/// The tailscaled daemons on this computer: (socket, name to show, whether it is on). A daemon is a socket
/// `/run/tailscale*/tailscaled.sock`; the name is its tailnet (`tailscale status --json`).
fn tailnets() -> Vec<(String, String, bool)> {
    let mut out = vec![];
    let Ok(dir) = std::fs::read_dir("/run") else { return out };
    let mut socks: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("tailscale"))
        .map(|e| format!("{}/tailscaled.sock", e.path().display()))
        .filter(|p| std::path::Path::new(p).exists())
        .collect();
    socks.sort();
    for sock in socks {
        let Ok(o) = std::process::Command::new("tailscale").arg(format!("--socket={sock}")).args(["status", "--json"]).output() else { continue };
        let Ok(v) = serde_json::from_slice::<Value>(&o.stdout) else { continue };
        let running = v["BackendState"] == "Running";
        let net = v["CurrentTailnet"]["Name"].as_str().unwrap_or("").to_string();
        let base = sock.trim_start_matches("/run/").split('/').next().unwrap_or("tailscale").to_string();
        let label = if net.is_empty() { base } else { format!("{base} · {net}") };
        out.push((sock, label, running));
    }
    out
}

/// Turns one tailscaled on or off. Returns what to tell the person.
fn toggle_tailnet(sock: &str) -> String {
    let on = std::process::Command::new("tailscale").arg(format!("--socket={sock}")).args(["status", "--json"]).output().ok().and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok()).is_some_and(|v| v["BackendState"] == "Running");
    let verb = if on { "down" } else { "up" };
    match std::process::Command::new("tailscale").arg(format!("--socket={sock}")).arg(verb).output() {
        Ok(o) if o.status.success() => format!("{}: {}.", sock.trim_start_matches("/run/").split('/').next().unwrap_or(""), if on { "off" } else { "on" }),
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("").to_string();
            format!("It did not work ({why}). Once, in a terminal: sudo tailscale --socket={sock} set --operator=$USER")
        }
        Err(e) => format!("tailscale: {e}"),
    }
}

fn refresh_tray_menu(app: &AppHandle) {
    if let (Some(tray), Ok(menu)) = (app.tray_by_id("oso"), build_tray_menu(app)) {
        let _ = tray.set_menu(Some(menu));
    }
}

fn main() {
    oso_core::harden_process();
    // The title bar is drawn by GTK with its light theme unless told otherwise (GNOME's dark preference does not reach GTK3 apps):
    // ask for the dark one while the window starts. It is taken out again in `setup`, so the programs oso starts do not inherit it.
    let forced_dark = std::env::var_os("GTK_THEME").is_none();
    if forced_dark {
        // SAFETY: single-threaded at this point, nothing else reads the environment yet.
        unsafe { std::env::set_var("GTK_THEME", "Adwaita:dark") };
    }
    // oso's command line (`oso unlock`, `oso run -- …`): it talks to the window that is open, and never starts one
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    // `ssh` started by `oso ssh` runs this same program to ask for a saved password (SSH_ASKPASS)
    if let (Ok(token), [question]) = (std::env::var(oso_core::cli::ASKPASS_TOKEN), cli_args.as_slice()) {
        let socket = std::env::var_os("OSO_ASKPASS_SOCKET").map(std::path::PathBuf::from).unwrap_or_else(oso_core::control::socket_path);
        std::process::exit(oso_core::cli::askpass(question, &token, &socket));
    }
    if oso_core::cli::is_command(&cli_args) {
        let code = oso_core::cli::run(&cli_args, &oso_core::control::socket_path(), &mut oso_core::cli::RealTerm);
        std::process::exit(code);
    }
    // The background server is this same program started with `daemon`: it holds the sessions so they survive the window.
    match std::env::args().nth(1).as_deref() {
        Some("daemon") => {
            if let Err(e) = oso_core::daemon::run_server() {
                eprintln!("oso daemon: {e:#}");
                std::process::exit(1);
            }
            return;
        }
        // `oso mcp`: the MCP server an AI agent starts (it talks over stdin and stdout)
        Some("mcp") => {
            if let Err(e) = oso_core::mcp::run() {
                eprintln!("oso mcp: {e}");
                std::process::exit(1);
            }
            return;
        }
        // `oso hook <agent> <event>`: run by an agent's own hooks (see `integration`); always exits 0 and prints nothing
        Some("hook") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            if let [agent, event] = args.as_slice() {
                oso_core::mcp::hook(agent, event);
            }
            std::process::exit(0);
        }
        // `oso integration install|uninstall <agent>`
        Some("integration") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "oso".into());
            if let Err(e) = oso_core::integration::cli(&args, &exe, &mut std::io::stdout()) {
                eprintln!("{e:#}");
                std::process::exit(1);
            }
            return;
        }
        Some("kill-server") => {
            match oso_core::daemon::kill_server() {
                Ok(m) => println!("{m}"),
                Err(e) => eprintln!("{e:#}"),
            }
            return;
        }
        _ => {}
    }

    // Only one oso runs (it holds the vault and the agents' door). A second start asks the first to show its window.
    if let Ok(mut c) = std::os::unix::net::UnixStream::connect(oso_core::control::socket_path()) {
        use std::io::{BufRead, Write};
        c.set_read_timeout(Some(Duration::from_secs(3))).ok();
        if writeln!(c, "{}", json!({ "cmd": "show" })).is_ok() {
            let mut answer = String::new();
            if std::io::BufReader::new(c).read_line(&mut answer).is_ok() && answer.contains("\"ok\":true") {
                return;
            }
        }
    }
    let background = std::env::args().any(|a| a == "--background");

    tauri::Builder::default()
        // closing the window only hides it: oso keeps running, so the vault and the agents' tools stay available
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // only the big window hides; the small unlock window really closes
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(move |app| {
            if forced_dark {
                // SAFETY: only this setup closure touches it; GTK has already read it
                unsafe { std::env::remove_var("GTK_THEME") };
            }
            // the icon in the top bar: click opens the window; the menu opens, locks the vault or quits
            {
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                let menu = build_tray_menu(app.handle())?;
                let show = |h: &AppHandle| {
                    if let Some(w) = h.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.unminimize();
                        let _ = w.set_focus();
                    }
                };
                let mut tray = TrayIconBuilder::with_id("oso")
                    .tooltip("oso")
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(move |h, e| match e.id().as_ref() {
                        "open" => show(h),
                        "lock" => {
                            if let Some(state) = h.try_state::<AppState>() {
                                if let Ok(mut en) = state.engine.lock() {
                                    en.vault_lock();
                                }
                            }
                        }
                        "quit" => h.exit(0),
                        id if id.starts_with("ts:") => {
                            let (sock, h2) = (id[3..].to_string(), h.clone());
                            std::thread::spawn(move || {
                                let said = toggle_tailnet(&sock);
                                notify_agent(h2.clone(), "oso".into(), said, 0);
                                refresh_tray_menu(&h2);
                            });
                        }
                        id if id.starts_with("acct:") => {
                            // acct:<tool>:<account id>
                            let mut parts = id.splitn(3, ':');
                            let (_, tool, acct) = (parts.next(), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                            let (tool, acct, h2) = (tool.to_string(), acct.to_string(), h.clone());
                            std::thread::spawn(move || {
                                if let Some(state) = h2.try_state::<AppState>() {
                                    let r = state.engine.lock().map(|mut e| e.account_use(&tool, &acct));
                                    let said = match r {
                                        Ok(Ok(_)) => format!("{tool}: switched."),
                                        Ok(Err(e)) => format!("{tool}: {e}"),
                                        Err(_) => "oso is busy".into(),
                                    };
                                    notify_agent(h2.clone(), "oso".into(), said, 0);
                                }
                                refresh_tray_menu(&h2);
                            });
                        }
                        _ => {}
                    })
                    .on_tray_icon_event(|t, e| {
                        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                            if let Some(w) = t.app_handle().get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                        }
                    });
                if let Some(icon) = app.default_window_icon() {
                    tray = tray.icon(icon.clone());
                }
                if let Err(e) = tray.build(app) {
                    eprintln!("oso: no icon in the top bar ({e})");
                }
            }
            // the accounts in the menu follow the tools: look again once a minute
            {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3)); // once the engine is there
                    loop {
                        refresh_tray_menu(&h);
                        std::thread::sleep(Duration::from_secs(60));
                    }
                });
            }
            if background {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            let engine = Arc::new(Mutex::new(build_engine(app.handle().clone())?));
            // oso's ssh-agent: the keys of the vault, offered to ssh and git only while the vault is unlocked
            let agent = match Engine::start_agent(&engine) {
                Ok(a) => Some(a),
                Err(e) => {
                    eprintln!("oso: no ssh-agent ({e:#}); keys kept in the vault cannot be used");
                    None
                }
            };
            app.manage(AgentHolder(agent));
            // what AI agents ask of oso: shown to the person, who answers; it all goes in the audit log
            let approvals = oso_core::approvals::Approvals::new();
            approvals.set_allow_all(oso_core::settings::Settings::load().allow_all);
            approvals.set_allow_prod(oso_core::settings::Settings::load().allow_prod);
            let shown = app.handle().clone();
            approvals.on_request(Arc::new(move |r| {
                let _ = shown.emit("approval", &r);
                // an agent that runs outside oso (herdr…): the window may be behind or hidden, so bring it up and tell the desktop
                if r.pane == 0 {
                    if let Some(w) = shown.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.unminimize();
                    }
                    let what: String = r.command.chars().take(120).collect();
                    notify_agent(shown.clone(), "oso: an agent is asking".into(), format!("{}: {what}", r.label), 0);
                }
            }));
            let gone = app.handle().clone();
            approvals.on_gone(Arc::new(move |id| {
                let _ = gone.emit("approval-gone", id);
            }));
            let handler = Arc::new(oso_core::agent_api::Handler::new(Arc::clone(&engine), Arc::clone(&approvals)));
            let agent_side = Arc::clone(&handler);
            {
                let app_h = app.handle().clone();
                handler.on_vault_locked(Arc::new(move || {
                    let app2 = app_h.clone();
                    // windows are made on the main thread
                    let _ = app_h.run_on_main_thread(move || open_unlock_window(&app2));
                    notify_agent(app_h.clone(), "oso: the vault is locked".into(), "An AI agent is waiting: type the master password in oso's small window.".into(), 0);
                }));
            }
            app.manage(HandlerHolder(Arc::clone(&handler)));
            if let Ok(e) = engine.lock() {
                e.set_agent_handler(Arc::new(move |call| handler.handle(call)));
            }
            // the command line: it asks this window (the vault is here); `oso ssh` and `oso host add` tell the page
            let to_page = app.handle().clone();
            let shown_cmd = app.handle().clone();
            let api = Arc::new(oso_core::control::Api {
                engine: Arc::clone(&engine),
                approvals: Arc::clone(&approvals),
                ui: Arc::new(move |event, data| {
                    let _ = to_page.emit("cli", json!({ "event": event, "data": data }));
                }),
            });
            let control = match oso_core::control::start(
                oso_core::control::socket_path(),
                Arc::new(move |req| {
                    match req.get("cmd").and_then(|c| c.as_str()) {
                        Some("show") => {
                            if let Some(w) = shown_cmd.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                            json!({ "ok": true })
                        }
                        Some("quit") => {
                            shown_cmd.exit(0);
                            json!({ "ok": true })
                        }
                        // an agent that was not started in an oso terminal (herdr, OpenCode…) comes through `oso mcp`
                        Some("agent") => {
                            // a locked vault is handled inside: the small unlock window opens and the request waits for it
                            agent_side.handle_external(&req)
                        }
                        _ => api.handle(req),
                    }
                }),
            ) {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("oso: the command line will not reach this window ({e:#})");
                    None
                }
            };
            app.manage(ControlHolder(control));
            // the vault locks with the screen and with sleep, as well as when it is idle
            let locker = Arc::clone(&engine);
            oso_core::lockwatch::start(Arc::new(move || {
                if let Ok(mut e) = locker.lock() {
                    e.vault_lock();
                }
            }));
            app.manage(AppState { engine, approvals });
            // The vault locks itself after a while without use.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(30));
                    if let Some(state) = handle.try_state::<AppState>() {
                        if let Ok(mut e) = state.engine.lock() {
                            let minutes = oso_core::settings::Settings::load().vault_minutes.clamp(5, 24 * 60);
                            e.vault.lock_if_idle(Duration::from_secs(minutes * 60));
                        }
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tree,
            vault_status,
            list_dir,
            vault_minutes,
            allow_all,
            set_allow_all,
            set_vault_minutes,
            agents_paused,
            set_agents_paused,
            server_ping,
            backup_now,
            vault_unlock,
            close_unlock_window,
            vault_lock,
            vault_reveal,
            vault_set,
            vault_change_master,
            set_active_space,
            space_account_changes,
            space_settings,
            space_set_settings,
            move_to_space,
            secret_spaces,
            local_sudo_secret,
            space_profile_migration,
            accounts,
            network_set,
            account_use,
            network_accept,
            set_view_all,
            proxy_save,
            proxy_delete,
            approval_answer,
            allow_prod,
            set_allow_prod,
            audit_recent,
            agent_activity,
            agent_activity_detail,
            local_user,
            notify_agent,
            agent_status,
            agent_ack,
            agent_kinds,
            agent_kinds_save,
            worktree_add,
            focus_update,
            sound_load,
            integration_status,
            integration_plan,
            integration_apply,
            totp_code,
            server_set_totp,
            env_preview,
            env_import,
            env_delete,
            proton_preview,
            proton_import,
            cloud_options,
            import_preview,
            import_apply,
            import_delete_originals,
            server_set_key,
            secret_list,
            secret_save,
            secret_delete,
            secret_reveal,
            save_server,
            add_folder,
            rename_folder,
            set_folder_open,
            delete_node,
            move_into,
            open_session,
            space_list,
            cluster_list,
            cluster_save,
            cluster_delete,
            project_colors,
            project_colors_save,
            cluster_tunnel_start,
            cluster_tunnel_stop,
            cluster_read,
            cluster_line,
            space_save,
            space_delete,
            space_migration,
            reconnect_session,
            restore_sessions,
            write_session,
            write_session_bytes,
            resize_session,
            close_session,
            set_meta,
            fill_sudo,
            forget_host_key,
            notify,
            open_url,
            set_forwards,
            tunnel_start,
            tunnel_stop,
            tunnels,
            transfer_start,
            transfers,
            transfer_clear,
            read_config,
            write_config,
        ])
        .run(tauri::generate_context!())
        .expect("error while running oso");
}

#[cfg(test)]
mod open_url_tests {
    use super::is_local_url;

    #[test]
    fn only_a_local_address_with_a_port_is_opened() {
        assert!(is_local_url("http://localhost:8080"));
        assert!(is_local_url("https://127.0.0.1:8443/path?x=1"));
        assert!(!is_local_url("http://localhost"));
        assert!(!is_local_url("http://evil.com:80"));
        assert!(!is_local_url("http://localhost:80@evil.com"));
        assert!(!is_local_url("file:///etc/passwd"));
        assert!(!is_local_url("-oProxyCommand=x"));
    }
}
