//! Wayland capture and input through the desktop portals.
//!
//! One RemoteDesktop session carries the screen cast and input injection.
//! The user approves which monitors to share in the compositor's dialog; each
//! shared monitor becomes a PipeWire stream the client can pick. Opening a
//! stream hands back a `pipewiresrc` fragment and an input channel bound to
//! that monitor.
//!
//! The session is only created once a client has been approved, and in
//! attended mode it is closed again when the last client leaves, and the
//! grant is never saved: the next client brings up the compositor's dialog
//! again. Only `--unattended` asks the compositor to remember the grant.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions, StartOptions};
use ashpd::desktop::screencast::{CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType};
use ashpd::enumflags2::BitFlags;
use linuxplay_net::fsutil;
use linuxplay_proto::input::{InputEvent, MouseButton, POINTER_MAX};
use linuxplay_proto::signal::MonitorInfo;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::clipboard::{self, Port};
use crate::input::gamepad::{Feedback, Gamepads};
use ashpd::desktop::clipboard::Clipboard as ClipboardPortal;
use crate::ei::{Command, EiInput, Target};
use crate::input::{self, InputTx};

/// The size of a virtual screen. The compositor makes it as large as the
/// stream asks for when PipeWire negotiates the format.
pub const VIRTUAL_SIZE: (u32, u32) = (1920, 1080);
/// How long the trial run that reads a stream's real picture size may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// A monitor shared through the portal.
struct PortalMonitor {
    info: MonitorInfo,
    node: u32,
    /// The portal's id for the stream, matching a libei region.
    mapping_id: Option<String>,
    /// The compositor reported no size (a virtual screen): ask for ours.
    choose_size: bool,
}

/// The host-wide portal session, created once and shared by every stream.
pub struct PortalHost {
    remote: Arc<RemoteDesktop>,
    screencast: Arc<Screencast>,
    session: Arc<Session<RemoteDesktop>>,
    monitors: Vec<PortalMonitor>,
    /// Input straight to the compositor, when it offers libei.
    ei: Option<EiInput>,
    /// Shares the desktop's clipboard, when the portal offers it.
    clipboard_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for PortalHost {
    fn drop(&mut self) {
        if let Some(task) = &self.clipboard_task {
            task.abort();
        }
    }
}

/// How to set up the portal session.
pub struct PortalOptions {
    /// Ask the compositor to remember the grant (unattended hosts).
    pub persist: bool,
    /// Also offer a new virtual screen, made just for the stream.
    pub virtual_display: bool,
    /// Where the desktop's clipboard is shared.
    pub clipboard: Port,
}

/// One running screen-cast stream for a single monitor.
pub struct PortalStream {
    pub source: String,
    /// The same stream handing over GPU buffers (DMA-BUF).
    pub gpu_source: String,
    pub width: u32,
    pub height: u32,
    /// `None` for a view-only session: no input task runs at all.
    pub input: Option<InputTx>,
    /// Where rumble from the session's virtual gamepads goes.
    pub feedback: Feedback,
    /// Keeps the PipeWire fd open and the input task running; dropping it
    /// stops the stream (the session itself stays on the [`PortalHost`]).
    pub _keep: StreamKeep,
}

pub struct StreamKeep {
    _fd: OwnedFd,
    _remote: Arc<RemoteDesktop>,
    _session: Arc<Session<RemoteDesktop>>,
}

fn token_path() -> PathBuf {
    linuxplay_net::tls::config_dir("host").join("portal-restore-token")
}

/// Forget the saved grant, so the next session asks the user again.
pub fn remove_token() -> Result<()> {
    fsutil::remove(&token_path())
}

impl PortalHost {
    /// Set up the portal and ask the user which monitors to share. With
    /// `persist` (unattended mode) a saved restore token may let it start
    /// silently and the grant is saved for next time; without it the
    /// compositor dialog always appears and nothing is saved.
    pub async fn create(options: PortalOptions) -> Result<Arc<Self>> {
        let remote = RemoteDesktop::new().await.context("connecting to the RemoteDesktop portal")?;
        let screencast = Screencast::new().await.context("connecting to the ScreenCast portal")?;
        let session = remote.create_session(Default::default()).await.context("creating a portal session")?;
        let PortalOptions { persist, virtual_display, clipboard } = options;
        let sources = if virtual_display { SourceType::Monitor | SourceType::Virtual } else { SourceType::Monitor.into() };

        if !persist {
            let (r, clip) = request(&remote, &screencast, &session, None, false, sources).await?;
            return Self::from_response(remote, screencast, session, r, clip, clipboard).await;
        }
        let saved = match fsutil::read_private_text(&token_path()) {
            Ok(t) => t.filter(|s| !s.trim().is_empty()),
            Err(e) => {
                warn!("ignoring the saved portal grant: {e:#}");
                None
            }
        };
        let (response, clip) = match request(&remote, &screencast, &session, saved.as_deref(), true, sources).await {
            Ok(r) => r,
            Err(e) => {
                debug!("portal persist attempt failed, retrying without persistence: {e:#}");
                let session = remote.create_session(Default::default()).await.context("recreating a portal session")?;
                let (r, clip) = request(&remote, &screencast, &session, None, false, sources).await?;
                return Self::from_response(remote, screencast, session, r, clip, clipboard).await;
            }
        };
        if let Some(token) = response.restore_token() {
            save_token(token);
        }
        Self::from_response(remote, screencast, session, response, clip, clipboard).await
    }

    async fn from_response(
        remote: RemoteDesktop,
        screencast: Screencast,
        session: Session<RemoteDesktop>,
        response: ashpd::desktop::remote_desktop::SelectedDevices,
        clipboard_portal: Option<ClipboardPortal>,
        clipboard: Port,
    ) -> Result<Arc<Self>> {
        let mut monitors = Vec::new();
        for (index, stream) in response.streams().iter().enumerate() {
            // A virtual screen has no size until the stream negotiates one.
            let reported = stream.size().map(|(w, h)| (w as u32, h as u32)).filter(|&(w, h)| w > 0 && h > 0);
            let (width, height) = reported.unwrap_or(VIRTUAL_SIZE);
            let (x, y) = stream.position().unwrap_or((0, 0));
            let name = match stream.source_type() {
                Some(SourceType::Virtual) => format!("Virtual display {}", index + 1),
                _ => format!("Display {}", index + 1),
            };
            monitors.push(PortalMonitor {
                info: MonitorInfo {
                    index: index as u32,
                    name,
                    width,
                    height,
                    x,
                    y,
                    primary: index == 0,
                },
                node: stream.pipe_wire_node_id(),
                mapping_id: stream.mapping_id().map(str::to_string),
                choose_size: reported.is_none(),
            });
        }
        if monitors.is_empty() {
            return Err(anyhow!("the portal shared no monitors"));
        }
        info!(
            "portal sharing {} monitor(s): {}",
            monitors.len(),
            monitors.iter().map(|m| format!("{} {}x{}", m.info.name, m.info.width, m.info.height)).collect::<Vec<_>>().join(", "),
        );
        let ei = connect_ei(&remote, &session).await;
        let session = Arc::new(session);
        let clipboard_task = clipboard_portal.map(|portal| tokio::spawn(clipboard::portal::serve(portal, session.clone(), clipboard)));
        Ok(Arc::new(Self {
            remote: Arc::new(remote),
            screencast: Arc::new(screencast),
            session,
            monitors,
            ei,
            clipboard_task,
        }))
    }

    pub fn monitors(&self) -> Vec<MonitorInfo> {
        self.monitors.iter().map(|m| m.info.clone()).collect()
    }

    /// End the portal session: the compositor stops the share and its
    /// indicator goes away.
    pub async fn close(&self) {
        if let Some(task) = &self.clipboard_task {
            task.abort();
        }
        if let Err(e) = self.session.close().await {
            debug!("closing the portal session: {e}");
        }
        info!("screen share ended");
    }

    /// Start streaming one monitor: a fresh PipeWire fd, a `pipewiresrc`
    /// fragment capped at `fps`, and (with `control`) an input task bound to
    /// that monitor's node.
    pub async fn open_stream(&self, index: u32, fps: u32, control: bool) -> Result<PortalStream> {
        let mon = self
            .monitors
            .iter()
            .find(|m| m.info.index == index)
            .ok_or_else(|| anyhow!("no such monitor {index}"))?;

        let fd = self
            .screencast
            .open_pipe_wire_remote(&self.session, OpenPipeWireRemoteOptions::default())
            .await
            .context("opening the PipeWire remote")?;
        let (width, height) = (mon.info.width, mon.info.height);
        // Cap the framerate during PipeWire negotiation: a high-refresh
        // monitor otherwise delivers (and we'd encode) far more than needed.
        // A virtual screen takes its size from the same negotiation.
        let size = if mon.choose_size { format!(",width={width},height={height}") } else { String::new() };
        let pipewire = format!("pipewiresrc fd={} path={} do-timestamp=true keepalive-time=1000", fd.as_raw_fd(), mon.node);
        let source = format!("{pipewire} ! video/x-raw,max-framerate={fps}/1{size}");
        let gpu_source = format!("{pipewire} ! video/x-raw(memory:DMABuf),max-framerate={fps}/1{size}");

        // The portal gives a monitor's size in the desktop's coordinates, which
        // a scaled desktop (say 1920x1080 at 135 %) makes smaller than the
        // pixels the compositor sends. The bitrate and the size the client is
        // told follow the picture, so read its real size from PipeWire.
        // Pointer positions are fractions of the picture: they keep the
        // desktop's coordinates.
        let picture = if mon.choose_size {
            (width, height)
        } else {
            let probe = source.clone();
            match tokio::task::spawn_blocking(move || negotiated_size(&probe)).await.ok().flatten() {
                Some(size) => {
                    if size != (width, height) {
                        info!("{} is {}x{} pixels ({width}x{height} in desktop coordinates)", mon.info.name, size.0, size.1);
                    }
                    size
                }
                None => (width, height),
            }
        };

        let feedback = Feedback::default();
        let input = control.then(|| {
            let (tx, rx) = input::channel();
            let gamepads = Gamepads::new(feedback.clone());
            let sink = match &self.ei {
                Some(ei) => Sink::Ei {
                    ei: ei.clone(),
                    target: Target { x: mon.info.x, y: mon.info.y, width, height, mapping_id: mon.mapping_id.clone() },
                },
                None => Sink::Portal {
                    remote: self.remote.clone(),
                    session: self.session.clone(),
                    node: mon.node,
                    size: (width as f64, height as f64),
                },
            };
            tokio::spawn(inject(sink, rx, gamepads));
            tx
        });

        Ok(PortalStream {
            source,
            gpu_source,
            width: picture.0,
            height: picture.1,
            input,
            feedback,
            _keep: StreamKeep { _fd: fd, _remote: self.remote.clone(), _session: self.session.clone() },
        })
    }
}

/// The picture size a PipeWire source delivers, from a short trial run (the
/// size is agreed before the first frame).
fn negotiated_size(source: &str) -> Option<(u32, u32)> {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    let pipeline = gst::parse::launch(&format!("{source} ! fakesink name=probe sync=false")).ok()?;
    let pipeline = pipeline.downcast::<gst::Pipeline>().ok()?;
    let pad = pipeline.by_name("probe")?.static_pad("sink")?;
    pipeline.set_state(gst::State::Playing).ok()?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut size = None;
    while size.is_none() && Instant::now() < deadline {
        size = pad.current_caps().and_then(|caps| {
            let s = caps.structure(0)?;
            let (w, h) = (s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?);
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        });
        if size.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    size
}

/// `linuxplay-host input-test`: share the first monitor, then send a pointer
/// move to its middle, `notches` wheel notches down and back up, and three
/// typed keys (a, Shift+a, Shift+1) through the same path a client's input
/// takes. Prints which path that was.
pub async fn input_test(notches: u32) -> Result<()> {
    let clipboard = clipboard::Clipboard::default();
    let host = PortalHost::create(PortalOptions { persist: false, virtual_display: false, clipboard: clipboard.port() }).await?;
    let path = if host.ei.is_some() { "libei" } else { "dbus" };
    let stream = host.open_stream(0, 30, true).await?;
    let input = stream.input.clone().context("the stream took no input")?;
    let send = |ev: InputEvent| input.push(ev).map(drop).map_err(|_| anyhow!("the input queue is full"));
    let pause = |ms| tokio::time::sleep(Duration::from_millis(ms));
    // Let the compositor set its input devices up.
    pause(2000).await;
    send(InputEvent::PointerAbs { x: POINTER_MAX / 2, y: POINTER_MAX / 2 })?;
    pause(500).await;
    for dy in [120, -120] {
        for _ in 0..notches {
            send(InputEvent::Scroll { dx: 0, dy })?;
            pause(300).await;
        }
        pause(500).await;
    }
    // Type a, then Shift+a and Shift+1: the window should see "aA!", or
    // "aA\"" on a UK layout. Shift is held across the key, as a person types.
    const SHIFT: u16 = 42;
    for (key, shifted) in [(30, false), (30, true), (2, true)] {
        if shifted {
            send(InputEvent::Key { code: SHIFT, pressed: true })?;
            pause(100).await;
        }
        send(InputEvent::Key { code: key, pressed: true })?;
        pause(100).await;
        send(InputEvent::Key { code: key, pressed: false })?;
        if shifted {
            pause(100).await;
            send(InputEvent::Key { code: SHIFT, pressed: false })?;
        }
        pause(300).await;
    }
    pause(1000).await;
    println!("INPUT_TEST_SENT path={path} notches={notches} typed=a,shift+a,shift+1");
    drop(stream);
    host.close().await;
    Ok(())
}

/// Ask the portal for a libei connection to the compositor. Without one
/// (an older portal or desktop) input goes through the portal's D-Bus
/// calls. `LINUXPLAY_NO_LIBEI=1` chooses those on purpose, for comparing.
async fn connect_ei(remote: &RemoteDesktop, session: &Session<RemoteDesktop>) -> Option<EiInput> {
    if std::env::var_os("LINUXPLAY_NO_LIBEI").is_some_and(|v| v != "0") {
        info!("input through the portal's D-Bus calls (LINUXPLAY_NO_LIBEI is set)");
        return None;
    }
    let fd = match remote.connect_to_eis(session, Default::default()).await {
        Ok(fd) => fd,
        Err(e) => {
            info!("input through the portal's D-Bus calls; this desktop offers no libei ({e})");
            return None;
        }
    };
    match EiInput::connect(fd).await {
        Ok(ei) => Some(ei),
        Err(e) => {
            // The portal may refuse its D-Bus input calls from now on.
            warn!("libei didn't start ({e:#}); trying the portal's D-Bus calls instead");
            None
        }
    }
}

fn save_token(token: &str) {
    if let Err(e) = fsutil::write_private(&token_path(), token.as_bytes()) {
        warn!("couldn't save the portal restore token: {e:#}");
    }
}

/// Select devices and all monitors, then start. `persist` asks the compositor
/// to remember the grant (not every compositor allows it).
async fn request(
    remote: &RemoteDesktop,
    screencast: &Screencast,
    session: &Session<RemoteDesktop>,
    token: Option<&str>,
    persist: bool,
    sources: BitFlags<SourceType>,
) -> Result<(ashpd::desktop::remote_desktop::SelectedDevices, Option<ClipboardPortal>)> {
    let mode = if persist { PersistMode::ExplicitlyRevoked } else { PersistMode::DoNot };
    remote
        .select_devices(
            session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
                .set_restore_token(token)
                .set_persist_mode(mode),
        )
        .await
        .context("selecting input devices")?;
    screencast
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::Embedded)
                .set_sources(sources)
                // Let the user pick more than one monitor to make available.
                .set_multiple(true)
                .set_restore_token(token)
                .set_persist_mode(mode),
        )
        .await
        .context("selecting the screens to share")?;
    if token.is_none() {
        info!("waiting for the screen-share dialog to be accepted…");
    }
    // Clipboard access has to be asked for before the session starts.
    let clipboard = clipboard::portal::request(session).await;
    let selected = remote
        .start(session, None, StartOptions::default())
        .await
        .context("starting the portal session")?
        .response()
        .context("the screen-share request was denied")?;
    // The compositor may share the screen but not the clipboard.
    let clipboard = clipboard.filter(|_| {
        let enabled = selected.is_clipboard_enabled();
        info!("clipboard sharing {}", if enabled { "allowed" } else { "not allowed by the desktop" });
        enabled
    });
    Ok((selected, clipboard))
}

/// Where one stream's input goes: straight to the compositor over libei, or
/// one D-Bus call per event through the portal where libei isn't offered.
enum Sink {
    Ei { ei: EiInput, target: Target },
    Portal { remote: Arc<RemoteDesktop>, session: Arc<Session<RemoteDesktop>>, node: u32, size: (f64, f64) },
}

impl Sink {
    async fn pointer_abs(&self, x: u16, y: u16) -> Result<()> {
        let (fx, fy) = (x as f64 / POINTER_MAX as f64, y as f64 / POINTER_MAX as f64);
        match self {
            Sink::Ei { ei, target } => ei.send(Command::Abs { fx, fy, target: target.clone() }).await,
            Sink::Portal { remote, session, node, size: (w, h) } => {
                let (px, py) = (fx * (w - 1.0).max(0.0), fy * (h - 1.0).max(0.0));
                Ok(remote.notify_pointer_motion_absolute(session, *node, px, py, Default::default()).await?)
            }
        }
    }

    async fn pointer_rel(&self, dx: f32, dy: f32) -> Result<()> {
        match self {
            Sink::Ei { ei, .. } => ei.send(Command::Rel { dx, dy }).await,
            Sink::Portal { remote, session, .. } => {
                Ok(remote.notify_pointer_motion(session, dx as f64, dy as f64, Default::default()).await?)
            }
        }
    }

    async fn button(&self, button: MouseButton, pressed: bool) -> Result<()> {
        match self {
            Sink::Ei { ei, .. } => ei.send(Command::Button { code: button.evdev() as u32, pressed }).await,
            Sink::Portal { remote, session, .. } => {
                Ok(remote.notify_pointer_button(session, button.evdev() as i32, state(pressed), Default::default()).await?)
            }
        }
    }

    /// Whole wheel notches on one axis.
    async fn scroll(&self, axis: Axis, steps: i32) -> Result<()> {
        match self {
            Sink::Ei { ei, .. } => {
                let units = steps * 120;
                let (dx, dy) = if axis == Axis::Horizontal { (units, 0) } else { (0, units) };
                ei.send(Command::Scroll { dx, dy }).await
            }
            Sink::Portal { remote, session, .. } => {
                Ok(remote.notify_pointer_axis_discrete(session, axis, steps, Default::default()).await?)
            }
        }
    }

    async fn key(&self, code: u16, pressed: bool) -> Result<()> {
        match self {
            Sink::Ei { ei, .. } => ei.send(Command::Key { code: code as u32, pressed }).await,
            Sink::Portal { remote, session, .. } => {
                Ok(remote.notify_keyboard_keycode(session, code as i32, state(pressed), Default::default()).await?)
            }
        }
    }
}

/// Pump one monitor's input into `sink` until the channel closes, then
/// release anything still held. Absolute motion is placed on this monitor;
/// buttons and keys are global to the session.
async fn inject(sink: Sink, mut rx: mpsc::Receiver<InputEvent>, mut gamepads: Gamepads) {
    use std::collections::HashSet;
    let mut keys: HashSet<u16> = HashSet::new();
    let mut buttons: HashSet<MouseButton> = HashSet::new();
    let mut scroll = (0i32, 0i32);

    let mut next = None;
    while let Some(first) = match next.take() {
        Some(ev) => Some(ev),
        None => rx.recv().await,
    } {
        // Each portal call is a D-Bus round trip, so merge motion that piled
        // up meanwhile instead of replaying it.
        let ev = merge_motion(first, &mut rx, &mut next);
        // The portal knows nothing of gamepads; they are devices of their own.
        if gamepads.handle(&ev) {
            continue;
        }
        if let Err(e) = apply(&sink, &mut keys, &mut buttons, &mut scroll, ev).await {
            debug!("portal input: {e:#}");
        }
    }

    for code in keys.drain().collect::<Vec<_>>() {
        release_key(&sink, code).await;
    }
    for b in buttons.drain().collect::<Vec<_>>() {
        release_button(&sink, b).await;
    }
}

/// Fold queued motion of the same kind into `ev`; the first event of another
/// kind is left in `next`.
fn merge_motion(mut ev: InputEvent, rx: &mut mpsc::Receiver<InputEvent>, next: &mut Option<InputEvent>) -> InputEvent {
    loop {
        if !matches!(ev, InputEvent::PointerAbs { .. } | InputEvent::PointerRel { .. }) {
            return ev;
        }
        let Ok(more) = rx.try_recv() else { return ev };
        ev = match (ev, more) {
            (InputEvent::PointerAbs { .. }, m @ InputEvent::PointerAbs { .. }) => m,
            (InputEvent::PointerRel { dx, dy }, InputEvent::PointerRel { dx: x, dy: y }) => {
                InputEvent::PointerRel { dx: dx + x, dy: dy + y }
            }
            (ev, other) => {
                *next = Some(other);
                return ev;
            }
        };
    }
}

/// Release a key, retrying once: a key left down on the host is worse than
/// a duplicate release.
async fn release_key(sink: &Sink, code: u16) {
    for _ in 0..2 {
        if sink.key(code, false).await.is_ok() {
            return;
        }
    }
    warn!("couldn't release key {code} on the host");
}

async fn release_button(sink: &Sink, b: MouseButton) {
    for _ in 0..2 {
        if sink.button(b, false).await.is_ok() {
            return;
        }
    }
    warn!("couldn't release mouse button {b:?} on the host");
}

async fn apply(
    sink: &Sink,
    keys: &mut std::collections::HashSet<u16>,
    buttons: &mut std::collections::HashSet<MouseButton>,
    scroll: &mut (i32, i32),
    ev: InputEvent,
) -> Result<()> {
    match ev {
        InputEvent::PointerAbs { x, y } => sink.pointer_abs(x, y).await?,
        InputEvent::PointerRel { dx, dy } => sink.pointer_rel(dx, dy).await?,
        InputEvent::Button { button, pressed } => {
            let changed = if pressed { buttons.insert(button) } else { buttons.remove(&button) };
            if changed {
                sink.button(button, pressed).await?;
            }
        }
        InputEvent::Scroll { dx, dy } => {
            let v = take_steps(&mut scroll.1, dy);
            if v != 0 {
                sink.scroll(Axis::Vertical, v).await?;
            }
            let h = take_steps(&mut scroll.0, dx);
            if h != 0 {
                sink.scroll(Axis::Horizontal, h).await?;
            }
        }
        InputEvent::Key { code, pressed } => {
            if pressed {
                // Only track a key as held once the press actually went through.
                sink.key(code, true).await?;
                keys.insert(code);
            } else if keys.remove(&code) {
                release_key(sink, code).await;
            }
        }
        InputEvent::ReleaseAll => {
            for code in keys.drain().collect::<Vec<_>>() {
                release_key(sink, code).await;
            }
            for b in buttons.drain().collect::<Vec<_>>() {
                release_button(sink, b).await;
            }
        }
        // Handled before this is called; see `inject`.
        InputEvent::GamepadAttach { .. } | InputEvent::Gamepad(_) | InputEvent::GamepadDetach { .. } => {}
    }
    Ok(())
}

fn state(pressed: bool) -> KeyState {
    if pressed { KeyState::Pressed } else { KeyState::Released }
}

/// Most discrete steps one scroll event may become.
const MAX_STEPS: i32 = crate::input::MAX_SCROLL / 120;

/// 1/120th-notch units in; whole steps out (at most [`MAX_STEPS`] either
/// way), keeping a remainder under one notch. Saturates, never overflows.
fn take_steps(acc: &mut i32, delta: i32) -> i32 {
    *acc = acc.saturating_add(delta);
    let steps = (*acc / 120).clamp(-MAX_STEPS, MAX_STEPS);
    *acc = (*acc - steps * 120).clamp(-119, 119);
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_scroll_steps_are_bounded() {
        let mut acc = 0;
        assert_eq!(take_steps(&mut acc, i32::MAX), MAX_STEPS);
        assert_eq!(take_steps(&mut acc, i32::MIN), -MAX_STEPS);
        assert!(acc.abs() < 120);
        let mut acc = 0;
        assert_eq!(take_steps(&mut acc, 60), 0);
        assert_eq!(take_steps(&mut acc, 60), 1);
        assert_eq!(acc, 0);
    }
}
