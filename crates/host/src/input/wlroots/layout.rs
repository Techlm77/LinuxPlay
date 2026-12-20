//! Which of its keyboard layouts the desktop is using, and whether Num Lock and
//! Caps Lock are on.
//!
//! Wayland tells only the window in focus. Without it, a person whose desktop
//! is on its second layout would get the first one's characters, and the
//! keypad would move the cursor where it types digits here. Hyprland tells all
//! of it on a socket of its own; sway tells the layout there, and its setting
//! for Num Lock; labwc only its setting. Otherwise typing starts on the first
//! layout with no locks.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tracing::debug;

const TIMEOUT: Duration = Duration::from_millis(500);
/// Largest answer read: a list of input devices.
const MAX_ANSWER: u64 = 1 << 20;
/// sway's IPC: every message starts with this, its length and its type.
const SWAY_MAGIC: &[u8] = b"i3-ipc";
const SWAY_GET_INPUTS: u32 = 100;
const SWAY_GET_CONFIG: u32 = 9;

/// Where typing starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Start {
    /// The index of the layout in use.
    pub layout: u32,
    pub num_lock: bool,
    pub caps_lock: bool,
}

/// What the desktop tells of where typing starts.
pub fn start() -> Start {
    let env = |name| std::env::var_os(name).map(PathBuf::from);
    let told = if let Some(socket) = env("SWAYSOCK") {
        ask_sway(&socket, SWAY_GET_INPUTS).map(|devices| Start {
            layout: layout_of(&devices).unwrap_or(0),
            num_lock: ask_sway(&socket, SWAY_GET_CONFIG).is_ok_and(|c| sway_num_lock(c["config"].as_str().unwrap_or(""))),
            caps_lock: false,
        })
    } else if let (Some(runtime), Some(instance)) = (env("XDG_RUNTIME_DIR"), env("HYPRLAND_INSTANCE_SIGNATURE")) {
        ask_hyprland(&runtime.join("hypr").join(instance).join(".socket.sock")).map(|devices| hyprland_start(&devices))
    } else if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_lowercase().contains("labwc")) {
        Ok(Start { num_lock: labwc_num_lock(), ..Start::default() })
    } else {
        return Start::default();
    };
    told.unwrap_or_else(|e| {
        debug!("the desktop doesn't tell its keyboard layout: {e:#}");
        Start::default()
    })
}

/// Does sway's configuration turn Num Lock on (`xkb_numlock enabled`)?
fn sway_num_lock(config: &str) -> bool {
    config.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).any(|words| {
        let at = words.iter().position(|&w| w == "xkb_numlock");
        at.and_then(|i| words.get(i + 1)).is_some_and(|v| matches!(*v, "enabled" | "enable" | "yes" | "on" | "true"))
    })
}

/// Does labwc's configuration turn Num Lock on (`<numlock>on</numlock>`)? The
/// user's file overrides the system's.
fn labwc_num_lock() -> bool {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let user = config.or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))).map(|d| d.join("labwc/rc.xml"));
    let files = user.into_iter().chain([PathBuf::from("/etc/xdg/labwc/rc.xml")]);
    files.filter_map(|f| std::fs::read_to_string(f).ok()).find_map(|rc| xml_num_lock(&rc)).unwrap_or(false)
}

fn xml_num_lock(rc: &str) -> Option<bool> {
    let value = rc.split("<numlock>").nth(1)?.split("</numlock>").next()?.trim().to_lowercase();
    Some(matches!(value.as_str(), "on" | "yes" | "true"))
}

/// Hyprland's main keyboard, or else its first real one.
fn hyprland_start(devices: &Value) -> Start {
    let keyboards = devices["keyboards"].as_array().map(Vec::as_slice).unwrap_or_default();
    let real: Vec<&Value> = keyboards.iter().filter(|k| !is_virtual(k)).collect();
    let main = real.iter().find(|k| k["main"].as_bool() == Some(true)).or(real.first());
    Start {
        layout: layout_of(devices).unwrap_or(0),
        num_lock: main.is_some_and(|k| k["numLock"].as_bool() == Some(true)),
        caps_lock: main.is_some_and(|k| k["capsLock"].as_bool() == Some(true)),
    }
}

fn is_virtual(keyboard: &Value) -> bool {
    keyboard["name"].as_str().is_some_and(|name| name.replace('_', "-").contains("virtual-keyboard"))
}

fn open(socket: &Path) -> Result<UnixStream> {
    let stream = UnixStream::connect(socket).with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

fn ask_sway(socket: &Path, request: u32) -> Result<Value> {
    let mut stream = open(socket)?;
    stream.write_all(&[SWAY_MAGIC, &0u32.to_ne_bytes(), &request.to_ne_bytes()].concat())?;
    let mut header = [0; 14];
    stream.read_exact(&mut header)?;
    let length = u32::from_ne_bytes([header[6], header[7], header[8], header[9]]) as u64;
    if !header.starts_with(SWAY_MAGIC) || length > MAX_ANSWER {
        bail!("not an answer of sway's");
    }
    let mut answer = Vec::new();
    stream.take(length).read_to_end(&mut answer)?;
    Ok(serde_json::from_slice(&answer)?)
}

fn ask_hyprland(socket: &Path) -> Result<Value> {
    let mut stream = open(socket)?;
    stream.write_all(b"j/devices")?;
    let mut answer = Vec::new();
    stream.take(MAX_ANSWER).read_to_end(&mut answer)?;
    Ok(serde_json::from_slice(&answer)?)
}

/// The layout the real keyboards are on, from either desktop's device list.
/// One that was never switched stays on the first, so the highest counts.
fn layout_of(devices: &Value) -> Option<u32> {
    let sways = devices.as_array().map(|all| (all, "xkb_active_layout_index"));
    let (keyboards, index) = sways.or_else(|| Some((devices["keyboards"].as_array()?, "active_layout_index")))?;
    keyboards.iter().filter(|k| !is_virtual(k)).filter_map(|k| k[index].as_u64()?.try_into().ok()).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_keyboards_layout_is_found() {
        let sway = r#"[
            {"type": "keyboard", "name": "wlr_virtual_keyboard_v1", "xkb_active_layout_index": 2},
            {"type": "pointer", "name": "Mouse"},
            {"type": "keyboard", "name": "AT Translated Set 2 keyboard", "xkb_active_layout_index": 1}]"#;
        assert_eq!(layout_of(&serde_json::from_str(sway).unwrap()), Some(1));
        let hyprland = r#"{"mice": [], "keyboards": [
            {"name": "power-button", "active_layout_index": 0, "main": false},
            {"name": "at-translated-set-2-keyboard", "active_layout_index": 1, "main": true},
            {"name": "hl-virtual-keyboard-linuxplay-host", "active_layout_index": 2, "main": false}]}"#;
        assert_eq!(layout_of(&serde_json::from_str(hyprland).unwrap()), Some(1));
        // Older Hyprlands name the layout only; nothing sensible at all.
        assert_eq!(layout_of(&serde_json::json!({"keyboards": [{"name": "kb", "active_keymap": "German"}]})), None);
        assert_eq!(layout_of(&serde_json::json!("unknown request")), None);
        assert_eq!(layout_of(&serde_json::json!([{"name": "kb", "xkb_active_layout_index": -1}])), None);
    }

    #[test]
    fn the_locks_are_read_where_the_desktop_tells() {
        assert!(sway_num_lock("input type:keyboard {\n    xkb_layout us\n    xkb_numlock enabled\n}"));
        assert!(sway_num_lock("input * xkb_numlock enable"));
        assert!(!sway_num_lock("input * xkb_numlock disabled\n# xkb_numlock"));
        assert_eq!(xml_num_lock("<keyboard>\n  <numlock> on </numlock>\n</keyboard>"), Some(true));
        assert_eq!(xml_num_lock("<keyboard><numlock>off</numlock></keyboard>"), Some(false));
        assert_eq!(xml_num_lock("<keyboard/>"), None);
        let hyprland = serde_json::json!({"keyboards": [
            {"name": "power-button", "numLock": false, "main": false},
            {"name": "hl-virtual-keyboard-x", "numLock": false, "capsLock": true, "main": true},
            {"name": "at-translated-set-2-keyboard", "active_layout_index": 1, "numLock": true, "capsLock": false, "main": false}]});
        assert_eq!(hyprland_start(&hyprland), Start { layout: 1, num_lock: false, caps_lock: false }, "the first real one");
        let hyprland = serde_json::json!({"keyboards": [
            {"name": "power-button", "numLock": false, "main": false},
            {"name": "at-translated-set-2-keyboard", "numLock": true, "capsLock": true, "main": true}]});
        assert_eq!(hyprland_start(&hyprland), Start { layout: 0, num_lock: true, caps_lock: true });
    }

    #[test]
    fn sways_answer_is_read_to_its_end() {
        let dir = std::env::temp_dir().join(format!("linuxplay-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sway.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let sway = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut request = [0; 14];
            client.read_exact(&mut request).unwrap();
            assert_eq!(&request[10..], SWAY_GET_INPUTS.to_ne_bytes());
            let body = br#"[{"name": "kb", "xkb_active_layout_index": 3}]"#;
            let length = (body.len() as u32).to_ne_bytes();
            client.write_all(&[SWAY_MAGIC, &length, &SWAY_GET_INPUTS.to_ne_bytes(), body].concat()).unwrap();
            // The connection stays open, as sway's does.
            let _ = client.read(&mut request);
        });
        assert_eq!(layout_of(&ask_sway(&path, SWAY_GET_INPUTS).unwrap()), Some(3));
        sway.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(ask_hyprland(&path).is_err());
    }
}
