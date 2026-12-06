//! Input through libei. The RemoteDesktop portal's `ConnectToEIS` hands over
//! a socket to the compositor's own input server, and events go straight
//! there instead of as one D-Bus call each through the portal.
//!
//! Besides being quicker, it skips the portal's own translation of the
//! events, which is where things go wrong: KDE Plasma 6.8's portal turns a
//! wheel notch into 1/15 of one, so scrolling barely moves. Over libei a
//! notch is 120 units, which KWin and Mutter both take as one notch.
//!
//! One connection serves the whole portal session; each stream sends its
//! events here with the rectangle of the monitor it shows.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability, EiEvent, Region};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// How long the compositor gets to answer the handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Events waiting for the connection; the streams' own queues sit in front.
const QUEUE: usize = 256;

/// Where a stream's picture is on the desktop, for absolute motion.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    /// The monitor's rectangle, in the desktop's logical coordinates.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The portal's id for the stream; a compositor may give the region of
    /// the same monitor this id too.
    pub mapping_id: Option<String>,
}

/// One input event, in the terms libei uses.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// A point in the picture, each axis a fraction from 0 to 1.
    Abs { fx: f64, fy: f64, target: Target },
    Rel { dx: f32, dy: f32 },
    /// A Linux button code (`BTN_LEFT` …).
    Button { code: u32, pressed: bool },
    /// In 1/120ths of a wheel notch; positive is down and right.
    Scroll { dx: i32, dy: i32 },
    /// A Linux key code.
    Key { code: u32, pressed: bool },
}

/// The sending side of a libei connection. Cloning it shares the connection.
#[derive(Clone)]
pub struct EiInput {
    tx: mpsc::Sender<Command>,
}

impl EiInput {
    /// Shake hands on the socket from `ConnectToEIS` and start serving it.
    /// The connection's event stream can't move between threads, so it gets
    /// a thread (and a small runtime) of its own.
    pub async fn connect(fd: OwnedFd) -> Result<Self> {
        let (tx, rx) = mpsc::channel(QUEUE);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
        std::thread::Builder::new()
            .name("libei".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.into()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    match handshake(fd).await {
                        Ok((connection, events)) => {
                            let _ = ready_tx.send(Ok(()));
                            serve(connection, events, rx).await;
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                });
            })
            .context("starting the libei thread")?;
        ready_rx.await.map_err(|_| anyhow!("the libei thread stopped"))??;
        Ok(Self { tx })
    }

    /// Queue one event. Fails once the connection has ended.
    pub async fn send(&self, command: Command) -> Result<()> {
        self.tx.send(command).await.map_err(|_| anyhow!("the libei connection has ended"))
    }
}

async fn handshake(fd: OwnedFd) -> Result<(Connection, reis::tokio::EiConvertEventStream)> {
    let context = ei::Context::new(UnixStream::from(fd)).context("opening the libei socket")?;
    let handshake = context.handshake_tokio("LinuxPlay", ei::handshake::ContextType::Sender);
    tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| anyhow!("the compositor didn't answer the libei handshake"))?
        .map_err(|e| anyhow!("libei handshake: {e}"))
}

/// Keep the connection going: track the compositor's devices and send the
/// streams' events, until either side stops.
async fn serve(connection: Connection, mut events: reis::tokio::EiConvertEventStream, mut rx: mpsc::Receiver<Command>) {
    let mut state = State { connection, devices: Vec::new(), sequence: 0, pointer: None, announced: false, missing_warned: false };
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => {
                    if !state.handle(event) {
                        break;
                    }
                }
                Some(Err(e)) => {
                    warn!("libei connection failed: {e}");
                    break;
                }
                None => {
                    warn!("the compositor closed the libei connection");
                    break;
                }
            },
            command = rx.recv() => match command {
                Some(command) => state.apply(command),
                // The portal session is gone.
                None => break,
            },
        }
        if let Err(e) = state.connection.flush() {
            warn!("libei: {e}");
            break;
        }
    }
    debug!("libei connection closed");
}

struct Slot {
    device: Device,
    /// Resumed by the compositor and told we are emulating: events may go.
    emulating: bool,
}

struct State {
    connection: Connection,
    devices: Vec<Slot>,
    sequence: u32,
    /// The device the pointer was last moved with; buttons and scrolling
    /// go to it when it can take them, as on a real mouse.
    pointer: Option<Device>,
    announced: bool,
    missing_warned: bool,
}

impl State {
    /// Follow the compositor's devices. `false` once it has disconnected.
    fn handle(&mut self, event: EiEvent) -> bool {
        match event {
            EiEvent::SeatAdded(e) => {
                e.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard,
                );
            }
            EiEvent::DeviceAdded(e) => {
                debug!("libei device added: {:?} with {} region(s)", e.device, e.device.regions().len());
                self.devices.push(Slot { device: e.device, emulating: false });
            }
            EiEvent::DeviceResumed(e) => {
                if let Some(slot) = self.devices.iter_mut().find(|s| s.device == e.device) {
                    slot.device.device().start_emulating(self.connection.serial(), self.sequence);
                    self.sequence = self.sequence.wrapping_add(1);
                    slot.emulating = true;
                    debug!("libei device ready: {:?}", slot.device);
                    if !std::mem::replace(&mut self.announced, true) {
                        info!("input through libei");
                    }
                }
            }
            EiEvent::DevicePaused(e) => {
                if let Some(slot) = self.devices.iter_mut().find(|s| s.device == e.device) {
                    slot.emulating = false;
                }
            }
            // Removed devices are forgotten for good: the compositor makes
            // new ones (for example when the monitors change).
            EiEvent::DeviceRemoved(e) => {
                self.devices.retain(|s| s.device != e.device);
                if self.pointer.as_ref() == Some(&e.device) {
                    self.pointer = None;
                }
            }
            EiEvent::Disconnected(e) => {
                let why = format!("{:?} {}", e.reason, e.explanation.unwrap_or_default());
                // `Disconnected` is the ordinary end, when the session closes.
                if e.reason == ei::connection::DisconnectReason::Disconnected {
                    debug!("the compositor closed the libei connection");
                } else {
                    warn!("the compositor ended the libei connection: {why}");
                }
                return false;
            }
            _ => {}
        }
        true
    }

    fn ready(&self, capability: DeviceCapability) -> impl Iterator<Item = &Device> {
        self.devices.iter().filter(move |s| s.emulating && s.device.has_capability(capability)).map(|s| &s.device)
    }

    /// The device for `capability`: the pointer's own if it has it.
    fn pick(&self, capability: DeviceCapability) -> Option<Device> {
        let own = self.pointer.as_ref().filter(|d| {
            d.has_capability(capability) && self.devices.iter().any(|s| s.emulating && &s.device == *d)
        });
        own.cloned().or_else(|| self.ready(capability).next().cloned())
    }

    fn apply(&mut self, command: Command) {
        let sent = match command {
            Command::Abs { fx, fy, target } => self.absolute(fx, fy, &target),
            Command::Rel { dx, dy } => self.pick(DeviceCapability::Pointer).and_then(|d| {
                d.interface::<ei::Pointer>()?.motion_relative(dx, dy);
                self.pointer = Some(d.clone());
                Some(d)
            }),
            Command::Button { code, pressed } => self.pick(DeviceCapability::Button).and_then(|d| {
                let state = if pressed { ei::button::ButtonState::Press } else { ei::button::ButtonState::Released };
                d.interface::<ei::Button>()?.button(code, state);
                Some(d)
            }),
            Command::Scroll { dx, dy } => self.pick(DeviceCapability::Scroll).and_then(|d| {
                d.interface::<ei::Scroll>()?.scroll_discrete(dx, dy);
                Some(d)
            }),
            Command::Key { code, pressed } => self.pick(DeviceCapability::Keyboard).and_then(|d| {
                let state = if pressed { ei::keyboard::KeyState::Press } else { ei::keyboard::KeyState::Released };
                d.interface::<ei::Keyboard>()?.key(code, state);
                Some(d)
            }),
        };
        match sent {
            Some(device) => device.device().frame(self.connection.serial(), now_us()),
            None if !self.missing_warned => {
                self.missing_warned = true;
                warn!("the compositor offers no libei device for some input yet; dropping it");
            }
            None => {}
        }
    }

    /// Move the absolute pointer to a point of `target`'s picture.
    fn absolute(&mut self, fx: f64, fy: f64, target: &Target) -> Option<Device> {
        let devices: Vec<Device> = self.ready(DeviceCapability::PointerAbsolute).cloned().collect();
        let (device, (x, y)) = place(&devices, fx, fy, target)?;
        device.interface::<ei::PointerAbsolute>()?.motion_absolute(x, y);
        self.pointer = Some(device.clone());
        Some(device)
    }
}

/// Which device, and where in desktop coordinates, a point of the picture
/// is. The region the compositor marked with the stream's id wins; then the
/// one holding the monitor's rectangle; then a device's only region.
fn place(devices: &[Device], fx: f64, fy: f64, target: &Target) -> Option<(Device, (f32, f32))> {
    let list: Vec<(&Device, &[Region])> = devices.iter().map(|d| (d, d.regions())).collect();
    place_in(&list, fx, fy, target).map(|(d, at)| (d.clone(), at))
}

fn place_in<D: Copy>(devices: &[(D, &[Region])], fx: f64, fy: f64, target: &Target) -> Option<(D, (f32, f32))> {
    let within = |x: f64, y: f64, w: u32, h: u32| {
        let at = |o: f64, f: f64, len: u32| o + f.clamp(0.0, 1.0) * f64::from(len.saturating_sub(1));
        (at(x, fx, w) as f32, at(y, fy, h) as f32)
    };
    let monitor = within(f64::from(target.x), f64::from(target.y), target.width, target.height);
    let contains = |r: &Region, (x, y): (f32, f32)| {
        let (x, y) = (f64::from(x), f64::from(y));
        x >= f64::from(r.x) && y >= f64::from(r.y) && x < f64::from(r.x + r.width) && y < f64::from(r.y + r.height)
    };
    if let Some(id) = &target.mapping_id {
        for &(d, regions) in devices {
            if let Some(r) = regions.iter().find(|r| r.mapping_id.as_deref() == Some(id.as_str())) {
                return Some((d, within(f64::from(r.x), f64::from(r.y), r.width, r.height)));
            }
        }
    }
    if let Some(&(d, _)) = devices.iter().find(|(_, regions)| regions.iter().any(|r| contains(r, monitor))) {
        return Some((d, monitor));
    }
    for &(d, regions) in devices {
        if let [r] = regions {
            return Some((d, within(f64::from(r.x), f64::from(r.y), r.width, r.height)));
        }
    }
    // No regions at all: the desktop's coordinates are the device's.
    devices.first().map(|&(d, _)| (d, monitor))
}

/// libei timestamps: microseconds of the monotonic clock.
fn now_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime only writes the timespec it is given.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(x: u32, y: u32, width: u32, height: u32, id: Option<&str>) -> Region {
        Region { x, y, width, height, scale: 1.0, mapping_id: id.map(str::to_string) }
    }

    fn target(x: i32, width: u32, id: Option<&str>) -> Target {
        Target { x, y: 0, width, height: 1000, mapping_id: id.map(str::to_string) }
    }

    #[test]
    fn the_monitors_rectangle_picks_the_region() {
        // Two monitors side by side, one device each (as KWin makes them).
        let (left, right) = ([region(0, 0, 1000, 1000, None)], [region(1000, 0, 1000, 1000, None)]);
        let devices = [("left", &left[..]), ("right", &right[..])];
        let (d, (x, y)) = place_in(&devices, 0.5, 0.5, &target(1000, 1000, None)).unwrap();
        assert_eq!((d, x, y), ("right", 1499.5, 499.5));
        let (d, (x, _)) = place_in(&devices, 1.0, 0.0, &target(0, 1000, None)).unwrap();
        assert_eq!((d, x), ("left", 999.0), "the far edge stays on the monitor");
    }

    #[test]
    fn the_streams_id_beats_the_rectangle() {
        // A virtual screen the portal gave no position: only the id finds it.
        let regions = [region(0, 0, 1000, 1000, Some("a")), region(1000, 0, 1920, 1080, Some("virtual"))];
        let (_, (x, y)) = place_in(&[("abs", &regions[..])], 0.0, 1.0, &target(0, 1000, Some("virtual"))).unwrap();
        assert_eq!((x, y), (1000.0, 1079.0));
    }

    #[test]
    fn a_single_region_or_none_still_places_the_pointer() {
        let one = [region(0, 0, 1422, 800, None)];
        let (_, (x, y)) = place_in(&[("abs", &one[..])], 1.0, 1.0, &target(5000, 1000, None)).unwrap();
        assert_eq!((x, y), (1421.0, 799.0));
        let (_, (x, _)) = place_in(&[("abs", &[][..])], 0.5, 0.0, &target(100, 1001, None)).unwrap();
        assert_eq!(x, 600.0);
        assert!(place_in::<&str>(&[], 0.5, 0.5, &target(0, 10, None)).is_none());
    }

    #[test]
    fn the_clock_moves_forward() {
        let a = now_us();
        std::thread::sleep(Duration::from_millis(2));
        assert!(now_us() > a);
    }
}
