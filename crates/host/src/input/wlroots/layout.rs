//! Which of its keyboard layouts the desktop is using.
//!
//! Wayland tells only the window in focus. Without it, a person whose desktop
//! is on its second layout would get the first one's characters. sway and
//! Hyprland answer on sockets of their own; elsewhere (labwc) the first layout
//! is where typing starts.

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

/// The index of the layout in use, where the desktop tells.
pub fn active() -> Option<u32> {
    let env = |name| std::env::var_os(name).map(PathBuf::from);
    let answer = if let Some(socket) = env("SWAYSOCK") {
        ask_sway(&socket)
    } else if let (Some(runtime), Some(instance)) = (env("XDG_RUNTIME_DIR"), env("HYPRLAND_INSTANCE_SIGNATURE")) {
        ask_hyprland(&runtime.join("hypr").join(instance).join(".socket.sock"))
    } else {
        return None;
    };
    match answer {
        Ok(devices) => layout_of(&devices),
        Err(e) => {
            debug!("the desktop doesn't tell its keyboard layout: {e:#}");
            None
        }
    }
}

fn open(socket: &Path) -> Result<UnixStream> {
    let stream = UnixStream::connect(socket).with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

fn ask_sway(socket: &Path) -> Result<Value> {
    let mut stream = open(socket)?;
    stream.write_all(&[SWAY_MAGIC, &0u32.to_ne_bytes(), &SWAY_GET_INPUTS.to_ne_bytes()].concat())?;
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
    let is_virtual = |k: &Value| k["name"].as_str().is_some_and(|name| name.replace('_', "-").contains("virtual-keyboard"));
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
        assert_eq!(layout_of(&ask_sway(&path).unwrap()), Some(3));
        sway.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(ask_hyprland(&path).is_err());
    }
}
