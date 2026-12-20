//! Input on wlroots desktops (sway, labwc, Wayfire …) and Hyprland, whose
//! portals share the screen but take no input.
//!
//! Those compositors let a program be a pointer and a keyboard of its own
//! with the virtual pointer and virtual keyboard protocols. The pointer is
//! bound to the shared monitor, so the compositor itself places it, whatever
//! the layout and scale. Most of them keep these protocols from sandboxed
//! applications such as Flatpaks, which then can only show the screen.

mod keyboard;
mod layout;
mod outputs;

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use linuxplay_proto::input::{MouseButton, POINTER_MAX};
use tracing::{debug, warn};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use self::keyboard::{Keyboard, Modifiers};
use self::outputs::Output;
pub use self::outputs::Shared;
use super::Injector;
use super::x11::notches;

/// Absolute positions are sent in this fraction of a pixel.
const SUBPIXEL: u32 = 256;
/// How far one wheel notch scrolls, as compositors report a real wheel.
const NOTCH_DISTANCE: f64 = 15.0;
/// Largest keymap read; real ones are well under 100 kB.
const MAX_KEYMAP: u32 = 4 << 20;

/// What is shared is not one of the desktop's monitors, as far as can be told.
#[derive(Debug)]
struct UnknownMonitor;

impl std::error::Error for UnknownMonitor {}

impl std::fmt::Display for UnknownMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("can't tell which of the desktop's monitors is shared")
    }
}

/// The size in pixels of each of the `shared` monitors' pictures, where the
/// desktop tells it. A turned monitor's picture comes as it is sent the
/// monitor, on its side, and the pointer is placed on it the same way.
pub fn pixels(shared: &[Shared]) -> Vec<Option<(u32, u32)>> {
    let outputs = Desktop::connect()
        .inspect_err(|e| debug!("no word from the desktop about its monitors: {e:#}"))
        .map_or(Vec::new(), |desktop| desktop.seen.outputs);
    let pixels = |monitor| Some(outputs[outputs::find(&outputs, monitor)?].mode).filter(|&(w, h)| w > 0 && h > 0);
    shared.iter().map(pixels).collect()
}

/// Why the `shared` monitors can't be controlled from this program, worded for
/// the people at both computers; `None` when the desktop would take a virtual
/// pointer and keyboard for them.
pub fn refusal(shared: &[Shared]) -> Option<String> {
    shared.iter().find_map(|monitor| Access::to(monitor).err()).map(|e| explain(&e))
}

/// [`refusal`] for a pointer and keyboard that couldn't be made.
pub fn explain(error: &anyhow::Error) -> String {
    debug!("no input: {error:#}");
    wording(error, Path::new("/.flatpak-info").exists())
}

fn wording(error: &anyhow::Error, flatpak: bool) -> String {
    let why = if error.is::<UnknownMonitor>() {
        "the mouse and keyboard only work when a whole monitor is shared, and LinuxPlay can't tell which one this is"
    } else if flatpak {
        "the shared computer's desktop doesn't let Flatpak apps use its mouse and keyboard. LinuxPlay's AppImage can be \
         controlled there"
    } else {
        "the shared computer's desktop has no way to control its mouse and keyboard"
    };
    format!("View only: {why}.")
}

/// A connection to the desktop this process runs in.
struct Desktop {
    connection: Connection,
    globals: GlobalList,
    queue: EventQueue<Seen>,
    seen: Seen,
    /// In the order of `seen.outputs`.
    outputs: Vec<WlOutput>,
}

impl Desktop {
    fn connect() -> Result<Self> {
        let connection = Connection::connect_to_env().context("connecting to the Wayland desktop")?;
        let (globals, mut queue) = registry_queue_init::<Seen>(&connection).context("listing the desktop's protocols")?;
        let mut seen = Seen::default();
        let outputs = seen.watch_outputs(&globals, &queue.handle());
        queue.roundtrip(&mut seen).context("asking the desktop for its monitors")?;
        Ok(Self { connection, globals, queue, seen, outputs })
    }

    /// The keymap of the seat's keyboard, if it has one.
    fn keymap(&mut self, seat: &WlSeat) -> Result<Option<String>> {
        self.queue.roundtrip(&mut self.seen).context("asking the desktop for its keyboard")?;
        if self.seen.has_keyboard {
            let keyboard = seat.get_keyboard(&self.queue.handle(), ());
            self.queue.roundtrip(&mut self.seen).context("asking the desktop for its keymap")?;
            keyboard.release();
        }
        Ok(self.seen.keymap.take())
    }

    /// Take in what the compositor says, which nothing here acts on, so it
    /// doesn't pile up on its side, and send what is queued. Never waits.
    fn flush(&mut self) -> Result<()> {
        if let Some(events) = self.queue.prepare_read() {
            match events.read() {
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                read => drop(read?),
            }
        }
        self.queue.dispatch_pending(&mut self.seen)?;
        Ok(self.connection.flush()?)
    }
}

/// The means to control one monitor, as far as the desktop offers them.
struct Access {
    desktop: Desktop,
    pointers: ZwlrVirtualPointerManagerV1,
    keyboards: ZwpVirtualKeyboardManagerV1,
    seat: WlSeat,
    /// The monitor, among the desktop's outputs.
    monitor: usize,
    /// Its size in the desktop's coordinates.
    size: (u32, u32),
}

impl Access {
    /// Fails where the compositor doesn't offer the two protocols to this
    /// program, or when the `shared` monitor can't be told from the others.
    fn to(shared: &Shared) -> Result<Self> {
        let desktop = Desktop::connect()?;
        let qh = desktop.queue.handle();
        // Version 2 can bind a pointer to one monitor.
        let pointers =
            desktop.globals.bind(&qh, 2..=2, ()).context("the desktop offers this program no virtual pointer")?;
        let keyboards =
            desktop.globals.bind(&qh, 1..=1, ()).context("the desktop offers this program no virtual keyboard")?;
        let seat = desktop.globals.bind(&qh, 3..=5, ()).context("the desktop has no seat")?;

        let monitor = outputs::find(&desktop.seen.outputs, shared).ok_or_else(|| {
            debug!("no telling which of {:?} is {shared:?}", desktop.seen.outputs);
            UnknownMonitor
        })?;
        let output = &desktop.seen.outputs[monitor];
        let size = if output.width > 0 && output.height > 0 { (output.width, output.height) } else { output.mode };
        if size.0 == 0 || size.1 == 0 {
            bail!("the shared monitor has no size");
        }
        Ok(Self { desktop, pointers, keyboards, seat, monitor, size })
    }

    /// A new pointer, bound to the monitor.
    fn pointer(&self) -> ZwlrVirtualPointerV1 {
        let output = &self.desktop.outputs[self.monitor];
        self.pointers.create_virtual_pointer_with_output(Some(&self.seat), Some(output), &self.desktop.queue.handle(), ())
    }
}

/// A virtual keyboard no longer used, with its connection.
struct Retired {
    desktop: Desktop,
    keyboard: ZwpVirtualKeyboardV1,
}

impl Retired {
    fn destroy(self) {
        self.keyboard.destroy();
        let _ = self.desktop.connection.flush();
    }
}

/// The keyboards that may be the one the desktop holds for its seat's: the
/// last one typed on, and on labwc the last one made. Once that keyboard is
/// gone there is no keymap for new windows until someone presses a key of
/// another, and some crash without one: slurp, for one, which asks what to
/// share the next time. So these two stay until the next one takes over, or
/// this process ends. Their connections are read now and then, so what the
/// compositor tells them (monitors coming and going) doesn't pile up there.
#[derive(Default)]
struct Kept {
    typed: Option<Retired>,
    newest: Option<Retired>,
}

static KEPT: Mutex<Kept> = Mutex::new(Kept { typed: None, newest: None });
/// How often the kept keyboards' connections are read.
const KEPT_READ: Duration = Duration::from_secs(5);

impl Kept {
    fn retire(&mut self, keyboard: Retired, typed: bool) {
        // Made before this one, and not typed on since.
        let mut gone = vec![self.newest.take()];
        if typed {
            gone.push(self.typed.replace(keyboard));
        } else {
            self.newest = Some(keyboard);
        }
        gone.into_iter().flatten().for_each(Retired::destroy);
        static READER: Once = Once::new();
        READER.call_once(|| {
            let reader = std::thread::Builder::new().name("linuxplay-kept".into()).spawn(|| loop {
                std::thread::sleep(KEPT_READ);
                KEPT.lock().unwrap().read();
            });
            if let Err(e) = reader {
                warn!("can't keep the last keyboard's connection read: {e}");
            }
        });
    }

    /// Take in what the compositor sent; a connection it closed goes.
    fn read(&mut self) {
        for kept in [&mut self.typed, &mut self.newest] {
            if kept.as_mut().is_some_and(|k| k.desktop.flush().is_err()) {
                debug!("the desktop closed a kept keyboard's connection");
                *kept = None;
            }
        }
    }
}

/// A pointer and a keyboard on the desktop this process runs in.
pub struct WlrootsInjector {
    /// Always there until the injector is dropped.
    desktop: Option<Desktop>,
    pointer: ZwlrVirtualPointerV1,
    virtual_keyboard: ZwpVirtualKeyboardV1,
    keyboard: Keyboard,
    /// The modifiers the compositor was last told.
    modifiers: Modifiers,
    /// A key was pressed.
    typed: bool,
    /// The shared monitor's size in the desktop's coordinates.
    size: (u32, u32),
    scroll: (i32, i32),
    started: Instant,
    /// The connection to the compositor is gone.
    broken: bool,
}

impl WlrootsInjector {
    /// Connect to the desktop, with the pointer on the `shared` monitor. Where
    /// [`refusal`] found nothing against it this works.
    pub fn connect(shared: &Shared) -> Result<Self> {
        let mut access = Access::to(shared)?;
        debug!("the pointer goes to {:?}", access.desktop.seen.outputs[access.monitor]);
        let pointer = access.pointer();
        let keymap = access.desktop.keymap(&access.seat)?;
        let keyboard = Keyboard::new(keymap, layout::start())?;
        let Access { mut desktop, keyboards, seat, size, .. } = access;
        let virtual_keyboard = keyboards.create_virtual_keyboard(&seat, &desktop.queue.handle(), ());
        let (keymap, length) = keymap_file(keyboard.keymap()).context("passing the keymap on")?;
        virtual_keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), keymap.as_fd(), length);
        // A compositor that refuses either device says so now.
        desktop.queue.roundtrip(&mut desktop.seen).context("the desktop refused a virtual pointer or keyboard")?;
        Ok(Self {
            desktop: Some(desktop),
            pointer,
            virtual_keyboard,
            keyboard,
            modifiers: Modifiers::default(),
            typed: false,
            size,
            scroll: (0, 0),
            started: Instant::now(),
            broken: false,
        })
    }

    /// The protocols' timestamps: milliseconds from any start.
    fn now(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    /// Tell the compositor the modifiers and the layout, if they changed.
    fn tell_modifiers(&mut self) {
        let now = self.keyboard.modifiers();
        if now != self.modifiers {
            self.modifiers = now;
            self.virtual_keyboard.modifiers(now.depressed, now.latched, now.locked, now.group);
        }
    }

    fn turn_wheel(&self, axis: Axis, notches: i32) {
        if notches != 0 {
            self.pointer.axis_discrete(self.now(), axis, notches as f64 * NOTCH_DISTANCE, notches);
            self.pointer.axis_source(AxisSource::Wheel);
            self.pointer.frame();
        }
    }
}

impl Injector for WlrootsInjector {
    fn pointer_abs(&mut self, x: u16, y: u16) {
        let ((x, x_extent), (y, y_extent)) = (along(x, self.size.0), along(y, self.size.1));
        self.pointer.motion_absolute(self.now(), x, y, x_extent, y_extent);
        self.pointer.frame();
    }

    fn pointer_rel(&mut self, dx: f32, dy: f32) {
        self.pointer.motion(self.now(), dx as f64, dy as f64);
        self.pointer.frame();
    }

    fn button(&mut self, button: MouseButton, pressed: bool) {
        let state = if pressed { ButtonState::Pressed } else { ButtonState::Released };
        self.pointer.button(self.now(), button.evdev() as u32, state);
        self.pointer.frame();
    }

    fn scroll(&mut self, dx: i32, dy: i32) {
        let vertical = notches(&mut self.scroll.1, dy);
        self.turn_wheel(Axis::VerticalScroll, vertical);
        let horizontal = notches(&mut self.scroll.0, dx);
        self.turn_wheel(Axis::HorizontalScroll, horizontal);
    }

    fn key(&mut self, code: u16, pressed: bool) {
        // The layout typing starts on is news to the compositor.
        self.tell_modifiers();
        if !self.keyboard.key(code, pressed) {
            return;
        }
        self.typed = true;
        let state = if pressed { wl_keyboard::KeyState::Pressed } else { wl_keyboard::KeyState::Released };
        self.virtual_keyboard.key(self.now(), code as u32, state.into());
        self.tell_modifiers();
    }

    fn flush(&mut self) {
        if self.broken {
            return;
        }
        if let Err(e) = self.desktop.as_mut().map_or(Ok(()), Desktop::flush) {
            self.broken = true;
            warn!("the desktop no longer takes input: {e:#}");
        }
    }
}

impl Drop for WlrootsInjector {
    fn drop(&mut self) {
        self.pointer.destroy();
        let Some(desktop) = self.desktop.take() else { return };
        let _ = desktop.connection.flush();
        let retired = Retired { desktop, keyboard: self.virtual_keyboard.clone() };
        KEPT.lock().unwrap().retire(retired, self.typed);
    }
}

/// A normalised coordinate on a side of `size` pixels, as a position and the
/// extent it is out of. The far end is the last pixel: the one after it
/// belongs to the next monitor.
fn along(v: u16, size: u32) -> (u32, u32) {
    let last = (size - 1) as u64 * SUBPIXEL as u64;
    ((v as u64 * last / POINTER_MAX as u64) as u32, size * SUBPIXEL)
}

/// The keymap in a file to hand over, and its length: the text and the zero
/// byte it must end with.
fn keymap_file(keymap: &str) -> Result<(OwnedFd, u32)> {
    // SAFETY: a new descriptor that nothing else owns, checked before use.
    let fd = unsafe {
        let raw = libc::memfd_create(c"linuxplay-keymap".as_ptr(), libc::MFD_CLOEXEC);
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(raw)
    };
    let mut file = File::from(fd);
    file.write_all(keymap.as_bytes())?;
    file.write_all(&[0])?;
    Ok((file.into(), keymap.len() as u32 + 1))
}

/// The keymap text a compositor handed over.
fn read_keymap(fd: OwnedFd, size: u32) -> Result<String> {
    if size > MAX_KEYMAP {
        bail!("a keymap of {size} bytes");
    }
    let mut text = vec![0; size as usize];
    File::from(fd).read_exact_at(&mut text, 0)?;
    let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    text.truncate(end);
    Ok(String::from_utf8(text)?)
}

/// What the compositor has told about itself.
#[derive(Default)]
struct Seen {
    outputs: Vec<Output>,
    has_keyboard: bool,
    keymap: Option<String>,
}

impl Seen {
    /// Follow every monitor; the returned proxies line up with `outputs`.
    fn watch_outputs(&mut self, globals: &GlobalList, qh: &QueueHandle<Self>) -> Vec<WlOutput> {
        let manager: Option<ZxdgOutputManagerV1> = globals.bind(qh, 2..=3, ()).ok();
        let monitors = globals.contents().with_list(|list| {
            list.iter().filter(|g| g.interface == WlOutput::interface().name).map(|g| (g.name, g.version)).collect::<Vec<_>>()
        });
        self.outputs = vec![Output::default(); monitors.len()];
        let bind = |(index, (name, version)): (usize, (u32, u32))| {
            let output: WlOutput = globals.registry().bind(name, version.min(2), qh, index);
            if let Some(manager) = &manager {
                manager.get_xdg_output(&output, qh, index);
            }
            output
        };
        monitors.into_iter().enumerate().map(bind).collect()
    }
}

impl Dispatch<WlOutput, usize> for Seen {
    fn event(seen: &mut Self, _: &WlOutput, event: wl_output::Event, &index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, .. } = event
            && flags.contains(wl_output::Mode::Current) {
                seen.outputs[index].mode = (width.max(0) as u32, height.max(0) as u32);
            }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Seen {
    fn event(seen: &mut Self, _: &ZxdgOutputV1, event: zxdg_output_v1::Event, &index: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let output = &mut seen.outputs[index];
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (output.x, output.y) = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                (output.width, output.height) = (width.max(0) as u32, height.max(0) as u32);
            }
            zxdg_output_v1::Event::Name { name } => output.name = name,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Seen {
    fn event(seen: &mut Self, _: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(capabilities) } = event {
            seen.has_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Seen {
    fn event(seen: &mut Self, _: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } = event {
            seen.keymap = read_keymap(fd, size).inspect_err(|e| debug!("the seat's keymap: {e:#}")).ok();
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Seen {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Seen: ZxdgOutputManagerV1);
delegate_noop!(Seen: ZwlrVirtualPointerManagerV1);
delegate_noop!(Seen: ZwlrVirtualPointerV1);
delegate_noop!(Seen: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Seen: ZwpVirtualKeyboardV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_stay_on_the_monitor() {
        for size in [1, 2, 1080, 1920, 16384] {
            assert_eq!(along(0, size), (0, size * SUBPIXEL));
            let (far, extent) = along(POINTER_MAX, size);
            assert_eq!(far, (size - 1) * SUBPIXEL);
            assert!(far < extent, "the far edge is still this monitor's");
        }
        let (middle, extent) = along(POINTER_MAX / 2, 1001);
        assert!((middle as f64 / extent as f64 * 1001.0 - 500.0).abs() < 0.02);
    }

    #[test]
    fn the_reason_fits_the_case() {
        let refused = || anyhow::anyhow!("not offered").context("binding");
        assert!(wording(&refused(), true).contains("AppImage"));
        assert!(!wording(&refused(), false).contains("Flatpak"));
        assert!(wording(&UnknownMonitor.into(), true).contains("whole monitor"));
        assert!(wording(&refused(), false).starts_with("View only: "));
    }

    #[test]
    fn a_keymap_survives_the_hand_over() {
        let (fd, length) = keymap_file("xkb_keymap { é };").unwrap();
        assert_eq!(length as usize, "xkb_keymap { é };".len() + 1);
        assert_eq!(read_keymap(fd.try_clone().unwrap(), length).unwrap(), "xkb_keymap { é };");
        // Reading again starts over: the offset is not shared state.
        assert!(read_keymap(fd.try_clone().unwrap(), length).is_ok());
        assert!(read_keymap(fd.try_clone().unwrap(), length + 1).is_err(), "shorter than it claims");
        assert!(read_keymap(fd, MAX_KEYMAP + 1).is_err());
    }
}
