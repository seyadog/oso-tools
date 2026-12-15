//! Private networks that can be switched on and off with a button: every Tailscale daemon of this computer (the personal
//! tailnet, a Headscale one, each with its own socket) and the VPNs that NetworkManager knows (WireGuard, OpenVPN...).
//! Wi-Fi and ethernet are the desktop's business, and Mullvad is left alone on purpose. oso keeps no keys: it asks the
//! tools (`tailscale up|down`, `nmcli connection up|down`). Every call goes through the same `Runner` as the accounts.

use crate::accounts::Runner;
use serde::Serialize;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Network {
    /// What to give back to switch it: `ts:<socket>` or `nm:<connection name>`.
    pub id: String,
    /// What a person calls it (the tailnet, or the connection).
    pub name: String,
    /// `tailscale`, `headscale` or `vpn`.
    pub kind: String,
    /// Interface, daemon... for the small line under the name.
    pub detail: String,
    pub on: bool,
}

/// The sockets of the Tailscale daemons of this computer: `/run/tailscale*/tailscaled.sock`.
pub fn tailscale_sockets() -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir("/run")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("tailscale"))
        .map(|e| e.path().join("tailscaled.sock"))
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn ts<'a>(socket: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    let mut a = vec!["--socket", socket];
    a.extend_from_slice(rest);
    a
}

/// One Tailscale daemon from `status --json` and `debug prefs`.
pub fn parse_tailscale(socket: &str, status: &str, prefs: &str) -> Option<Network> {
    let v: serde_json::Value = serde_json::from_str(status).ok()?;
    let state = v.get("BackendState")?.as_str()?;
    let tailnet = v.get("CurrentTailnet").and_then(|t| t.get("Name")).and_then(|n| n.as_str()).unwrap_or("");
    let host = v.get("Self").and_then(|s| s.get("HostName")).and_then(|n| n.as_str()).unwrap_or("");
    let control = serde_json::from_str::<serde_json::Value>(prefs).ok().and_then(|p| p.get("ControlURL").and_then(|c| c.as_str().map(str::to_string))).unwrap_or_default();
    let own = control.is_empty() || control.contains("tailscale.com");
    let dir = std::path::Path::new(socket).parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = if !tailnet.is_empty() { tailnet.to_string() } else if !host.is_empty() { host.to_string() } else { dir.clone() };
    Some(Network { id: format!("ts:{socket}"), name, kind: if own { "tailscale".into() } else { "headscale".into() }, detail: dir, on: state == "Running" || state == "Starting" || state == "NeedsMachineAuth" })
}

/// `nmcli -t -f NAME,TYPE,ACTIVE connection show`: the VPN and WireGuard ones, without Mullvad.
pub fn parse_nm(text: &str) -> Vec<Network> {
    let mut out = vec![];
    for line in text.lines() {
        // terse mode: fields split by `:`, a `:` inside a name is written `\:`; NAME is whatever is left of the last two
        let mut parts: Vec<&str> = line.rsplitn(3, ':').collect();
        if parts.len() != 3 {
            continue;
        }
        parts.reverse();
        let name = parts[0].replace("\\:", ":");
        let (kind, active) = (parts[1], parts[2]);
        if !(kind == "vpn" || kind == "wireguard") || name.to_lowercase().contains("mullvad") {
            continue;
        }
        out.push(Network { id: format!("nm:{name}"), name, kind: "vpn".into(), detail: kind.to_string(), on: active == "yes" });
    }
    out
}

pub fn list(r: &dyn Runner, sockets: &[String]) -> Vec<Network> {
    let mut out = vec![];
    for s in sockets {
        let Some(st) = r.run("tailscale", &ts(s, &["status", "--json"])) else { continue };
        let prefs = r.run("tailscale", &ts(s, &["debug", "prefs"])).map(|p| p.stdout).unwrap_or_default();
        if let Some(n) = parse_tailscale(s, &st.stdout, &prefs) {
            out.push(n);
        }
    }
    add_nm(&mut out, r);
    out
}

fn add_nm(out: &mut Vec<Network>, r: &dyn Runner) {
    if let Some(nm) = r.run("nmcli", &["-t", "-f", "NAME,TYPE,ACTIVE", "connection", "show"]).filter(|o| o.ok) {
        out.extend(parse_nm(&nm.stdout));
    }
}

/// The flags of the line `tailscale up ...` that tailscale suggests when a bare `up` is refused (each one a `--flag[=value]`).
pub fn repeat_flags(stderr: &str) -> Option<Vec<String>> {
    let line = stderr.lines().map(str::trim).find(|l| l.starts_with("tailscale up "))?;
    let flags: Vec<String> = line.split_whitespace().skip(2).map(str::to_string).collect();
    (!flags.is_empty() && flags.iter().all(|f| f.starts_with("--") && !f.contains(['\'', '"', ';', '`', '$']))).then_some(flags)
}

/// Switches one network. `id` must be one of the listed ones: nothing else is ever run.
pub fn set(r: &dyn Runner, sockets: &[String], id: &str, on: bool) -> Result<(), String> {
    let shown = list(r, sockets);
    let Some(n) = shown.iter().find(|n| n.id == id) else { return Err("that network is not here (any more)".into()) };
    let out = if let Some(socket) = id.strip_prefix("ts:") {
        if on {
            let first = r.run("tailscale", &ts(socket, &["up", "--timeout=6s"]));
            // a daemon with settings that are not the default (`--netfilter-mode=off`, a login server...) refuses a bare `up`
            // and prints the command that repeats them: run exactly that one
            match first.as_ref().and_then(|o| repeat_flags(&o.stderr)) {
                Some(flags) if !first.as_ref().is_some_and(|o| o.ok) => {
                    let mut args = vec!["up"];
                    args.extend(flags.iter().map(String::as_str));
                    r.run("tailscale", &ts(socket, &args))
                }
                _ => first,
            }
        } else {
            r.run("tailscale", &ts(socket, &["down"]))
        }
    } else if let Some(name) = id.strip_prefix("nm:") {
        r.run("nmcli", &["connection", if on { "up" } else { "down" }, "id", name])
    } else {
        return Err("unknown network".into());
    };
    let out = out.ok_or("the program is not installed")?;
    if out.ok {
        Ok(())
    } else if id.starts_with("ts:") && (out.stderr.to_lowercase().contains("access denied") || out.stderr.to_lowercase().contains("permission")) {
        let socket = id.trim_start_matches("ts:");
        let flag = if socket == "/run/tailscale/tailscaled.sock" { String::new() } else { format!("--socket={socket} ") };
        Err(format!("{}: Tailscale lets only root change this. Once, in a terminal: sudo tailscale {flag}set --operator=$USER", n.name))
    } else {
        let why = out.stderr.lines().chain(out.stdout.lines()).find(|l| !l.trim().is_empty()).unwrap_or("it did not answer");
        Err(format!("{}: {}", n.name, why.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Out;
    use std::sync::Mutex;

    struct Fake(Mutex<Vec<String>>);
    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> Option<Out> {
            self.0.lock().unwrap().push(format!("{program} {}", args.join(" ")));
            let line = args.join(" ");
            let (ok, stdout) = if line.contains("status --json") && line.contains("tailscale-oci") {
                (true, r#"{"BackendState":"Running","CurrentTailnet":{"Name":"office.example"},"Self":{"HostName":"pc"}}"#.to_string())
            } else if line.contains("status --json") {
                (true, r#"{"BackendState":"Stopped","Self":{"HostName":"pc"}}"#.to_string())
            } else if line.contains("debug prefs") && line.contains("tailscale-oci") {
                (true, r#"{"ControlURL":"https://hs.example.com"}"#.to_string())
            } else if line.contains("debug prefs") {
                (true, r#"{"ControlURL":"https://controlplane.tailscale.com"}"#.to_string())
            } else if program == "nmcli" && line.starts_with("-t") {
                (true, "cable:802-3-ethernet:yes\nwork vpn:vpn:no\nMullvad wg:wireguard:yes\nhome\\:lab:wireguard:yes\n".to_string())
            } else {
                (true, String::new())
            };
            Some(Out { ok, stdout, stderr: String::new() })
        }
    }

    fn socks() -> Vec<String> {
        vec!["/run/tailscale/tailscaled.sock".into(), "/run/tailscale-oci/tailscaled.sock".into()]
    }

    #[test]
    fn it_lists_each_daemon_and_the_vpns_but_not_mullvad_nor_wifi() {
        let l = list(&Fake(Default::default()), &socks());
        let view: Vec<(&str, &str, bool)> = l.iter().map(|n| (n.name.as_str(), n.kind.as_str(), n.on)).collect();
        assert_eq!(view, vec![("pc", "tailscale", false), ("office.example", "headscale", true), ("work vpn", "vpn", false), ("home:lab", "vpn", true)]);
    }

    #[test]
    fn it_reads_the_flags_tailscale_asks_to_repeat() {
        let msg = "Error: changing settings via 'tailscale up' requires mentioning all\nnon-default flags.\n\n\ttailscale up --timeout=6s --accept-routes --login-server=https://hs.example.com/ --netfilter-mode=off\n";
        assert_eq!(repeat_flags(msg).unwrap(), vec!["--timeout=6s", "--accept-routes", "--login-server=https://hs.example.com/", "--netfilter-mode=off"]);
        assert!(repeat_flags("tailscale up --x; reboot").is_none() && repeat_flags("nothing").is_none());
    }

    #[test]
    fn it_switches_only_what_it_listed() {
        let f = Fake(Default::default());
        assert!(set(&f, &socks(), "ts:/run/tailscale-oci/tailscaled.sock", false).is_ok());
        assert!(set(&f, &socks(), "nm:work vpn", true).is_ok());
        let calls = f.0.lock().unwrap().clone();
        assert!(calls.contains(&"tailscale --socket /run/tailscale-oci/tailscaled.sock down".to_string()), "{calls:?}");
        assert!(calls.contains(&"nmcli connection up id work vpn".to_string()), "{calls:?}");
        assert!(set(&f, &socks(), "nm:Mullvad wg", false).is_err(), "Mullvad is never touched");
        assert!(set(&f, &socks(), "ts:/etc/evil.sock", true).is_err());
    }
}
