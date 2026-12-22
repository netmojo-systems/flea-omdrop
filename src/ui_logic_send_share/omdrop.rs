//! AirDrop through Omdrop (https://github.com/netmojo-systems/omdrop-plugin, MIT) when Broadcom native AWDL hardware is present,
//! falling back to Flea's bundled `flea-airdrop` otherwise.
use super::airdrop::{Adapter, Peer, Readiness, Verdict, DOCTOR_TIMEOUT_SECS};
use super::airdrop_browse::browse_name_is_phone;
use crate::bytename::ExactText as _;
use crate::jsondoc::{self, Json};
use std::ffi::OsStr;
use std::path::Path;

pub const PROGRAM: &str = "omdrop";
// What the adapter fact names, since Omdrop reports no card of its own.
pub const STACK: &str = "Omdrop";
// What a cancelled send prints last, which says nothing of why a send failed.
const CANCELLED: &str = "Cancelled.";
// Omdrop's own stderr line for a refused Ask, the only refusal it words.
const DECLINED: &str = "They declined it.";

// Which AirDrop stack runs: Omdrop when native AWDL hardware and omdrop are present, else bundled flea-airdrop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stack {
    Flea,
    Omdrop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    pub stack: Stack,
    pub path: String,
}

// Broadcom native AWDL is present when brcmfmac exposes an enabled AWDL parameter or a non-TUN awdl0 netdev.
pub fn has_native_awdl_at(root: &Path) -> bool {
    let brcm = root.join("sys/module/brcmfmac/parameters");
    let awdl = brcm.join("awdl");
    if let Ok(value) = std::fs::read_to_string(&awdl) {
        return value.trim() != "0";
    }
    if awdl.exists() || brcm.join("awdl_create_flags").exists() {
        return true;
    }
    let iface = root.join("sys/class/net/awdl0");
    iface.exists() && !iface.join("tun_flags").exists()
}

pub fn has_native_awdl() -> bool {
    has_native_awdl_at(Path::new("/"))
}

// Omdrop wins when native AWDL hardware is present and omdrop is installed; otherwise fall back to bundled flea-airdrop.
pub fn pick(flea_airdrop: &str, omdrop: &str, native_awdl: bool) -> Option<Tool> {
    if native_awdl && !omdrop.is_empty() {
        return Some(Tool {
            stack: Stack::Omdrop,
            path: omdrop.into(),
        });
    }
    if !flea_airdrop.is_empty() {
        return Some(Tool {
            stack: Stack::Flea,
            path: flea_airdrop.into(),
        });
    }
    if !omdrop.is_empty() {
        return Some(Tool {
            stack: Stack::Omdrop,
            path: omdrop.into(),
        });
    }
    None
}

pub fn find_program(path: Option<&OsStr>) -> Option<String> {
    crate::runtime_program::find_in(OsStr::new(PROGRAM), path)
        .map(|found| found.exact_text().into_owned())
}

// Resolve the active AirDrop tool without backend facts, honoring native AWDL detection first.
pub fn discover() -> Option<Tool> {
    let omdrop = find_program(std::env::var_os("PATH").as_deref()).unwrap_or_default();
    let flea = super::airdrop::discover().unwrap_or_default();
    pick(&flea, &omdrop, has_native_awdl())
}

// What one `omdrop status --json` says: whether sends can work, the radio, the receiver, and how it receives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub adapter: Adapter,
    // The radio is visible nearby, which discovery and sending need.
    pub on: bool,
    // The receiver runs; it can while the radio is down, and the radio can be up without it.
    pub receiving: bool,
    // Only known senders may send, Omdrop's saved Contacts Only.
    pub contacts: bool,
    pub name: String,
    pub dir: String,
}

// Sample input: {"receiving": true, "visible": true, "remaining": null, "name": "Omarchy", "dir": "/home/u/Downloads", "mode": "forever", "reason": "ok", "visibility": "everyone"}
// A null `visible` is a radio backend Omdrop cannot find, so nothing can be sent; None when the run failed and said nothing.
pub fn status(stdout: &str, exit_code: i32) -> Option<Status> {
    let card = STACK.to_string();
    let doc = jsondoc::parse(stdout.trim()).ok().filter(|_| exit_code == 0)?;
    let visible = doc.get("visible").and_then(Json::as_bool);
    let text = |key: &str| doc.get(key).and_then(Json::as_str).unwrap_or_default().to_string();
    let readiness = match visible {
        Some(_) => Readiness::Ready,
        None => Readiness::NotReady,
    };
    Some(Status {
        adapter: Adapter { readiness, card },
        on: visible == Some(true),
        receiving: doc.get("receiving").and_then(Json::as_bool) == Some(true),
        contacts: text("visibility") == "contacts",
        name: text("name"),
        dir: text("dir"),
    })
}

// Sample input: {"mac": "f2:f2:ee:c4:5a:f7", "rssi": null, "name": "Jane's iPhone"}; a device that gave no name is not listed.
pub fn peer_line(line: &str) -> Option<Peer> {
    let doc = jsondoc::parse(line.trim()).ok()?;
    let mac = doc.get("mac").and_then(Json::as_str).filter(|m| !m.is_empty())?;
    let name = doc.get("name").and_then(Json::as_str).filter(|n| !n.is_empty())?;
    Some(Peer {
        id: mac.into(),
        name: name.into(),
        phone: browse_name_is_phone(name),
    })
}

// Sample input: stdout "Sent b.png (2.3 MB)" exit 0; stderr "They declined it." exit 1; stderr "They never answered: timed out" exit 1.
pub fn verdict(stderr: &str, exit_code: i32) -> Verdict {
    if exit_code == 0 {
        return Verdict::Delivered;
    }
    if stderr.lines().any(|line| line.trim() == DECLINED) {
        return Verdict::Declined;
    }
    Verdict::Failed(reason(stderr))
}

// Sample input: "100 / 400 bytes" (written with leading '\r' on stderr while uploading).
pub fn progress(step: &str) -> Option<(u64, u64)> {
    let (sent, rest) = step.trim().split_once(" / ")?;
    let total = rest.strip_suffix(" bytes")?;
    Some((sent.parse().ok()?, total.parse().ok()?))
}

// Omdrop's last sentence on stderr, its own words for why a run failed; empty when it said none.
pub fn reason(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && *line != CANCELLED)
        .unwrap_or_default()
        .to_string()
}

pub fn status_argv(omdrop: &str) -> Vec<String> {
    let mut argv = vec!["timeout".into(), "--signal=KILL".into(), DOCTOR_TIMEOUT_SECS.to_string()];
    argv.extend([omdrop.to_string(), "status".into(), "--json".into()]);
    argv
}

// 1Password refuses op from a session whose leader has exited, as Flea's has. Flea's children lead no process group,
// so setsid execs in place and the pid a cancel signals stays omdrop's.
fn own_session(mut argv: Vec<String>) -> Vec<String> {
    argv.splice(0..0, ["setsid".to_string(), "-w".to_string()]);
    argv
}

// Omdrop's own default window, ten minutes, preserving saved visibility when audience is None.
pub fn on_argv(omdrop: &str) -> Vec<String> {
    on_audience_argv(omdrop, None)
}

pub fn on_audience_argv(omdrop: &str, audience: Option<&str>) -> Vec<String> {
    let mut argv = vec![omdrop.to_string(), "on".into()];
    match audience {
        Some("everyone") => argv.push("-e".into()),
        Some("contacts") => argv.push("-c".into()),
        _ => {}
    }
    own_session(argv)
}

// Only Receiving set to Off asks this; a closing window leaves Omdrop as the user set it.
pub fn off_argv(omdrop: &str) -> Vec<String> {
    vec![omdrop.into(), "off".into()]
}

// Each device as it gives its name, one JSON object a line; the lookup ends on its own and an open menu runs it again.
pub fn peers_argv(omdrop: &str) -> Vec<String> {
    vec![omdrop.into(), "peers".into(), "-n".into(), "--json".into(), "--stream".into()]
}

// The device is its address on --to=, so two devices with one name stay apart; files go after "--".
// Backend sends spawn in their own session via pre_exec(setsid), so no setsid wrapper is needed here.
pub fn send_argv(omdrop: &str, peer: &str, paths: &[String]) -> Vec<String> {
    let mut argv = vec![omdrop.to_string(), "send".into(), format!("--to={peer}"), "--".into()];
    argv.extend(paths.iter().cloned());
    argv
}

// Save received files to, chosen on the page, is Omdrop's own folder setting.
// `omdrop dir` may restart the receiver; one that hangs past this is killed, so the next folder choice can run.
pub const DIR_TIMEOUT_SECS: u64 = 30;

pub fn dir_argv(omdrop: &str, folder: &str) -> Vec<String> {
    let mut argv = vec!["timeout".into(), "--signal=KILL".into(), DIR_TIMEOUT_SECS.to_string()];
    argv.extend([omdrop.into(), "dir".into(), folder.into()]);
    argv
}

#[cfg(test)]
#[path = "omdrop_tests.rs"]
mod tests;
