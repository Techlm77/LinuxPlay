//! Screen encoding: picks the best encoder for the agreed codec and runs
//! capture → convert → encode → appsink, handing each frame to the session.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use linuxplay_net::SessionHandle;
use linuxplay_proto::signal::VideoCodec;
use tracing::{debug, info, warn};

use crate::cast_source;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Va,
    Nvenc,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoder {
    pub element: &'static str,
    pub codec: VideoCodec,
    pub backend: Backend,
}

/// Every encoder we know how to drive, best first within each codec.
const ENCODERS: &[Encoder] = {
    use Backend::*;
    use VideoCodec::*;
    const fn e(element: &'static str, codec: VideoCodec, backend: Backend) -> Encoder {
        Encoder { element, codec, backend }
    }
    &[
        // GStreamer before 1.26 names its current NVENC encoders nvcuda*; its
        // nvh26*enc are the old ones, whose presets current drivers refuse.
        e("nvcudah264enc", H264, Nvenc),
        e("nvh264enc", H264, Nvenc),
        e("vah264enc", H264, Va),
        e("vah264lpenc", H264, Va),
        e("x264enc", H264, Software),
        e("openh264enc", H264, Software),
        e("nvcudah265enc", H265, Nvenc),
        e("nvh265enc", H265, Nvenc),
        e("vah265enc", H265, Va),
        e("vah265lpenc", H265, Va),
        e("x265enc", H265, Software),
        e("nvav1enc", Av1, Nvenc),
        e("vaav1enc", Av1, Va),
        e("vaav1lpenc", Av1, Va),
        e("svtav1enc", Av1, Software),
    ]
};

fn has(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

/// Encoders whose GStreamer element is installed and usable on this machine.
pub fn available() -> Vec<Encoder> {
    ENCODERS.iter().copied().filter(|e| has(e.element) && !superseded(e.element)).collect()
}

/// The old NVENC element, where GStreamer also has the current one.
fn superseded(element: &str) -> bool {
    current_nvenc(element).is_some_and(has)
}

/// The current NVENC element standing in for an old name, on GStreamer
/// before 1.26: `nvh265enc` → `nvcudah265enc`.
fn current_nvenc(element: &str) -> Option<&'static str> {
    match element {
        "nvh264enc" => Some("nvcudah264enc"),
        "nvh265enc" => Some("nvcudah265enc"),
        _ => None,
    }
}

/// An encoder asked for by name: an old NVENC name means its current twin
/// where the old element would be refused.
pub fn resolve(element: &str) -> &str {
    current_nvenc(element).filter(|_| superseded(element)).unwrap_or(element)
}

/// The conversion in front of the encoder, chosen so the colour conversion
/// happens on the same device that encodes.
fn converter(enc: &Encoder) -> &'static str {
    match enc.backend {
        Backend::Va => "vapostproc ! video/x-raw(memory:VAMemory),format=NV12",
        Backend::Nvenc if has("cudaupload") && has("cudaconvert") => {
            "cudaupload ! cudaconvert ! video/x-raw(memory:CUDAMemory),format=NV12"
        }
        // Converting to NV12 on the CPU is quicker end to end than handing
        // NVENC the RGB frames (measured: 4.2 against 6.4 ms at 1080p60, for
        // about the same CPU).
        Backend::Nvenc => "videoconvert n-threads=4 ! video/x-raw,format=NV12",
        Backend::Software => "videoconvert n-threads=4 ! video/x-raw,format=I420",
    }
}

/// The conversion in front of the encoder when the capture hands over GPU
/// buffers (DMA-BUF): the picture is imported where it is and converted
/// there, so no CPU copy or conversion happens at all. NVENC takes OpenGL
/// textures (converted by a shader); VA-API imports the buffer itself.
fn gpu_converter(enc: &Encoder) -> Option<&'static str> {
    match enc.backend {
        Backend::Nvenc if has("glupload") && has("glcolorconvert") => {
            Some("glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12")
        }
        Backend::Va => Some("vapostproc ! video/x-raw(memory:VAMemory),format=NV12"),
        _ => None,
    }
}

/// How long the zero-copy trial run may take to deliver its first picture.
const ZERO_COPY_TRIAL: Duration = Duration::from_secs(2);

/// Whether `gpu_source` can feed `enc` without copies: a short trial run of
/// the import and conversion must deliver a picture. It fails, for one, when
/// the compositor draws on one GPU and the encoder is on another (their
/// buffers don't cross). `LINUXPLAY_ZERO_COPY=0` turns it off, for comparisons.
pub fn zero_copy_works(gpu_source: &str, enc: &Encoder) -> bool {
    if std::env::var_os("LINUXPLAY_ZERO_COPY").is_some_and(|v| v == "0") {
        info!("zero-copy capture is turned off (LINUXPLAY_ZERO_COPY=0)");
        return false;
    }
    let Some(conv) = gpu_converter(enc) else { return false };
    let trial = || -> Result<bool> {
        let pipeline = gst::parse::launch(&format!("{gpu_source} ! {conv} ! fakesink name=probe sync=false"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let arrived = Arc::new(AtomicBool::new(false));
        let flag = arrived.clone();
        let pad = pipeline.by_name("probe").and_then(|s| s.static_pad("sink")).context("no probe")?;
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            flag.store(true, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        let bus = pipeline.bus().context("no bus")?;
        pipeline.set_state(gst::State::Playing)?;
        let deadline = Instant::now() + ZERO_COPY_TRIAL;
        let mut failed = None;
        while !arrived.load(Ordering::Relaxed) && failed.is_none() && Instant::now() < deadline {
            if let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(10), &[gst::MessageType::Error])
                && let gst::MessageView::Error(e) = msg.view()
            {
                failed = Some(e.error().to_string());
            }
        }
        let _ = pipeline.set_state(gst::State::Null);
        if let Some(why) = failed {
            debug!("zero-copy trial failed: {why}");
        }
        Ok(arrived.load(Ordering::Relaxed))
    };
    let works = trial().unwrap_or_else(|e| {
        debug!("zero-copy trial: {e:#}");
        false
    });
    info!("zero-copy capture: {}", if works { "on (GPU buffers straight to the encoder)" } else { "off (pictures go through memory)" });
    works
}

fn parser(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au",
        VideoCodec::H265 => "h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au",
        VideoCodec::Av1 => "av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu",
    }
}

/// Set a property from a string if the element has it; encoders differ
/// between GStreamer versions, so a missing knob is not an error.
fn set(el: &gst::Element, name: &str, value: &str) {
    let Some(pspec) = el.find_property(name) else {
        debug!("{} has no property {name}", el.name());
        return;
    };
    if !pspec.flags().contains(gst::glib::ParamFlags::WRITABLE) {
        warn!("{}: {name} is read-only", el.name());
        return;
    }
    // Parsing against the pspec yields the property's exact type, so the
    // set below can't hit a type mismatch.
    match gst::glib::Value::deserialize_with_pspec(value, &pspec) {
        Ok(v) => el.set_property_from_value(name, &v),
        Err(e) => warn!("{}: {name}={value}: {e}", el.name()),
    }
}

/// Low-latency settings: no B-frames, no lookahead, and a long GOP because
/// lost frames are repaired with on-demand keyframes. Variable bitrate, with
/// the bitrate as the ceiling, so a still desktop costs next to nothing.
fn configure(el: &gst::Element, enc: &Encoder, fps: u32) {
    let gop = (fps * 10).to_string();
    match enc.backend {
        Backend::Va => {
            set(el, "rate-control", "vbr");
            set(el, "target-percentage", "95");
            // 1 (best quality) .. 7 (fastest). The fastest preset blocks up
            // badly on video; 4 is a good balance and costs no extra delay.
            set(el, "target-usage", "4");
            // Spread bits to the busy blocks so motion doesn't smear.
            set(el, "mbbrc", "1");
            set(el, "b-frames", "0");
            // A second reference frame makes the encoder hold every frame
            // back until the next one arrives: a whole frame of delay.
            set(el, "ref-frames", "1");
            set(el, "key-int-max", &gop);
        }
        Backend::Nvenc => {
            set(el, "preset", "p1");
            set(el, "tune", "ultra-low-latency");
            set(el, "rate-control", "vbr");
            set(el, "gop-size", &gop);
            set(el, "bframes", "0");
            set(el, "b-frames", "0");
            set(el, "rc-lookahead", "0");
            set(el, "zero-reorder-delay", "true");
        }
        Backend::Software => match enc.element {
            "x264enc" | "x265enc" => {
                set(el, "tune", "zerolatency");
                set(el, "speed-preset", "ultrafast");
                set(el, "key-int-max", &gop);
                set(el, "bframes", "0");
                set(el, "sliced-threads", "true");
                set(el, "vbv-buf-capacity", "120");
            }
            "openh264enc" => {
                set(el, "usage-type", "screen");
                set(el, "complexity", "low");
                set(el, "rate-control", "bitrate");
                set(el, "gop-size", &gop);
            }
            "svtav1enc" => {
                set(el, "preset", "12");
                set(el, "intra-period-length", &gop);
                // SVT-AV1's defaults look far ahead: about 760 ms of delay at
                // 1366x768. No look-ahead and a shallow hierarchy bring it to
                // about 120 ms; its true low-delay mode stalls in GStreamer
                // 1.28. Only used when no better encoder exists here.
                set(el, "parameters-string", "rc=1:lookahead=0:hierarchical-levels=2");
            }
            _ => {}
        },
    }
}

fn set_bitrate(el: &gst::Element, enc: &Encoder, kbps: u32) {
    let (name, value) = match enc.element {
        "openh264enc" => ("bitrate", kbps.saturating_mul(1000)),
        "svtav1enc" => ("target-bitrate", kbps),
        _ => ("bitrate", kbps),
    };
    set(el, name, &value.to_string());
}

/// Frames the encoder has taken in and not yet put out, at most. A hardware
/// encoder holds a frame or two; more than this means it has stalled.
const MAX_FRAMES_IN_ENCODER: usize = 32;

/// Remembers when each frame entered the encoder, to stamp what comes out.
///
/// Encoders can't be trusted with timestamps: some shift them by a constant,
/// some by a frame. With no B-frames, though, frames leave in the order they
/// entered, so the capture times queue up on the way in and are matched
/// again on the way out.
#[derive(Default)]
struct CaptureTimes {
    entered: Mutex<VecDeque<gst::ClockTime>>,
}

impl CaptureTimes {
    /// Note the capture time (as running time) of every frame entering `encoder`.
    fn watch(self: &Arc<Self>, encoder: &gst::Element) {
        let Some(pad) = encoder.static_pad("sink") else { return };
        let times = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            if let Some(captured) = info.buffer().and_then(|b| b.pts()).and_then(|pts| running_time(pad, pts)) {
                let mut entered = times.entered.lock().unwrap();
                if entered.len() == MAX_FRAMES_IN_ENCODER {
                    entered.pop_front();
                }
                entered.push_back(captured);
            }
            gst::PadProbeReturn::Ok
        });
    }

    /// The capture time of the frame now leaving the encoder.
    fn next(&self) -> Option<gst::ClockTime> {
        self.entered.lock().unwrap().pop_front()
    }
}

/// A timestamp on `pad` as running time, using the segment in force there.
fn running_time(pad: &gst::Pad, pts: gst::ClockTime) -> Option<gst::ClockTime> {
    let segment = pad.sticky_event::<gst::event::Segment>(0)?;
    segment.segment().downcast_ref::<gst::ClockTime>()?.to_running_time(pts)
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    bytes: AtomicU64,
    /// Total time frames spent between capture and the network, microseconds.
    encode_us: AtomicU64,
}

pub struct VideoPipeline {
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    rate: gst::Element,
    sink: gst_app::AppSink,
    pub enc: Encoder,
    session: Arc<OnceLock<SessionHandle>>,
    counters: Arc<Counters>,
    bitrate_kbps: AtomicU32,
    max_kbps: AtomicU32,
    fps_cap: AtomicU32,
    fps: AtomicU32,
    stopped: Arc<AtomicBool>,
}

/// Encoder output shared with the stats logger.
pub struct Stats {
    pub fps: f64,
    pub kbps: f64,
    /// Average time from capture to the network, microseconds.
    pub encode_us: u32,
}

/// Lowest bitrate the adaptation will go to, kbit/s.
const MIN_KBPS: u32 = 1_000;
/// After the session drops a frame, ask for a keyframe at most this often.
const KEYFRAME_RECOVERY_INTERVAL: Duration = Duration::from_millis(100);

/// Some captures (GNOME's virtual screens) send frames only when the
/// picture changes, and with no duration. videorate in drop-only mode aborts
/// the whole process on such a frame, so each one gets a duration here:
/// three quarters of the current frame period. videorate then drops frames
/// that come sooner than that after the last one, which keeps the live
/// framerate cap working without halving the rate on a little jitter.
fn give_frames_a_duration(rate: &gst::Element) {
    let Some(pad) = rate.static_pad("sink") else { return };
    let weak = rate.downgrade();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data
            && buffer.duration().is_none()
            && let Some(rate) = weak.upgrade()
        {
            let fps = rate.property::<i32>("max-rate").max(1) as u64;
            buffer.make_mut().set_duration(gst::ClockTime::from_nseconds(750_000_000 / fps));
        }
        gst::PadProbeReturn::Ok
    });
}

impl VideoPipeline {
    /// Build and start the pipeline. `source` is a gst-launch fragment that
    /// produces raw video. `on_error` is called once if the pipeline fails.
    /// Start encoding from `source`; with `gpu`, it hands over GPU buffers
    /// that [`zero_copy_works`] found usable.
    pub fn start(
        source: &str,
        gpu: bool,
        enc: Encoder,
        fps: u32,
        start_kbps: u32,
        max_kbps: u32,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Result<Arc<Self>> {
        // videorate (drop-only) lets us lower the framerate live under
        // bandwidth pressure without rebuilding the pipeline.
        let rate = format!(
            "videorate name=rate drop-only=true max-rate={fps} \
             ! queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream"
        );
        let tail = format!(
            "{el} name=enc ! {parse} ! appsink name=sink sync=false async=false max-buffers=8 enable-last-sample=false",
            el = enc.element,
            parse = parser(enc.codec),
        );
        let desc = match gpu_converter(&enc).filter(|_| gpu) {
            // The compositor shares only a few GPU buffers (three, on KWin)
            // and can't draw the next frame into one we still hold: convert
            // straight away, which hands it back, and let videorate and the
            // queue hold the converted copies. Holding the compositor's own
            // buffer there halved the framerate.
            Some(conv) => format!("{source} ! {conv} ! {rate} ! {tail}"),
            None => format!("{source} ! {rate} ! {conv} ! {tail}", conv = converter(&enc)),
        };
        info!("video pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)
            .context("building the video pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        // Timestamp against the monotonic system clock (a capture source may
        // offer its own), so capture times can be compared with the client's.
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        let encoder = pipeline.by_name("enc").context("no encoder")?;
        let rate = pipeline.by_name("rate").context("no videorate")?;
        give_frames_a_duration(&rate);
        let sink = pipeline
            .by_name("sink")
            .and_then(|s| s.downcast::<gst_app::AppSink>().ok())
            .context("no appsink")?;

        configure(&encoder, &enc, fps);
        let start_kbps = start_kbps.clamp(MIN_KBPS, max_kbps);
        set_bitrate(&encoder, &enc, start_kbps);

        let session: Arc<OnceLock<SessionHandle>> = Arc::default();
        let counters: Arc<Counters> = Arc::default();
        let capture_times: Arc<CaptureTimes> = Arc::default();
        capture_times.watch(&encoder);
        {
            let session = session.clone();
            let counters = counters.clone();
            let mut last_recovery: Option<Instant> = None;
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                        // When this frame was captured, as running time.
                        let captured = capture_times.next().unwrap_or(gst::ClockTime::ZERO);
                        let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                        counters.frames.fetch_add(1, Ordering::Relaxed);
                        counters.bytes.fetch_add(map.len() as u64, Ordering::Relaxed);
                        if let Some(now) = sink.current_running_time() {
                            counters.encode_us.fetch_add(now.saturating_sub(captured).useconds(), Ordering::Relaxed);
                        }
                        if let Some(h) = session.get() {
                            let sent = h.write_video(map.as_slice().to_vec(), Duration::from_nanos(captured.nseconds()));
                            // The session is behind and dropped this frame; the
                            // frames after it can't be decoded until a keyframe.
                            if !sent && last_recovery.is_none_or(|t| t.elapsed() >= KEYFRAME_RECOVERY_INTERVAL) {
                                last_recovery = Some(Instant::now());
                                let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
                                sink.send_event(event);
                            }
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
        }

        let stopped = Arc::new(AtomicBool::new(false));
        watch_bus(&pipeline, stopped.clone(), on_error);
        match cast_source::find(&pipeline) {
            Some(source) => cast_source::start(&pipeline, &source)?,
            None => drop(pipeline.set_state(gst::State::Playing).context("starting the video pipeline")?),
        }

        Ok(Arc::new(Self {
            pipeline,
            encoder,
            rate,
            sink,
            enc,
            session,
            counters,
            bitrate_kbps: AtomicU32::new(start_kbps),
            max_kbps: AtomicU32::new(max_kbps),
            fps_cap: AtomicU32::new(fps),
            fps: AtomicU32::new(fps),
            stopped,
        }))
    }

    /// Start sending frames to this session.
    pub fn attach(&self, session: SessionHandle) {
        let _ = self.session.set(session);
    }

    pub fn force_keyframe(&self) {
        let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
        if !self.sink.send_event(event) {
            debug!("keyframe request not handled");
        }
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    pub fn fps(&self) -> u32 {
        self.fps.load(Ordering::Relaxed)
    }

    pub fn max_kbps(&self) -> u32 {
        self.max_kbps.load(Ordering::Relaxed)
    }

    /// Lower (or raise) this stream's bitrate ceiling while running, used when
    /// the bandwidth budget is shared with another display.
    pub fn set_max_kbps(&self, max_kbps: u32) {
        let max_kbps = max_kbps.max(MIN_KBPS);
        self.max_kbps.store(max_kbps, Ordering::Relaxed);
        if self.bitrate_kbps() > max_kbps {
            set_bitrate(&self.encoder, &self.enc, max_kbps);
            self.bitrate_kbps.store(max_kbps, Ordering::Relaxed);
        }
    }

    /// Lower (or raise) the framerate cap while running, used to keep several
    /// displays within the encoder's capacity.
    pub fn set_fps_cap(&self, cap: u32) {
        let cap = cap.max(15);
        self.fps_cap.store(cap, Ordering::Relaxed);
        if self.fps() > cap {
            self.rate.set_property("max-rate", cap as i32);
            self.fps.store(cap, Ordering::Relaxed);
        }
    }

    /// Follow the bandwidth estimate, leaving headroom for audio, data and
    /// retransmissions. Small changes are ignored so the encoder isn't
    /// reconfigured constantly.
    pub fn on_bandwidth_estimate(&self, bps: u64) {
        let target = ((bps / 1000) as f64 * 0.85) as u32;
        let target = target.clamp(MIN_KBPS, self.max_kbps());
        let current = self.bitrate_kbps();
        let change = (target as f64 - current as f64).abs() / current as f64;
        if change >= 0.1 {
            debug!("video bitrate {current} → {target} kbit/s");
            set_bitrate(&self.encoder, &self.enc, target);
            self.bitrate_kbps.store(target, Ordering::Relaxed);
        }
        self.adapt_fps(target);
    }

    /// Drop the framerate when the bitrate sinks so low that spending it on
    /// 60 fps would make each frame mushy; raise it again when there's room.
    /// Steps are sticky (hysteresis) so the rate doesn't oscillate.
    fn adapt_fps(&self, target_kbps: u32) {
        let cap = self.fps_cap.load(Ordering::Relaxed);
        let full = self.max_kbps().max(MIN_KBPS) as f64;
        let ratio = target_kbps as f64 / full;
        let current = self.fps();
        // Raise thresholds above the lowering ones so a value that just
        // triggered a drop doesn't immediately trigger a rise.
        let desired = if ratio < 0.25 {
            (cap / 2).max(30)
        } else if ratio < 0.45 {
            (cap * 3 / 4).max(30)
        } else if ratio > 0.6 {
            cap
        } else {
            current
        };
        let desired = desired.min(cap);
        if desired != current {
            debug!("video {current} → {desired} fps (bitrate at {:.0}% of ceiling)", ratio * 100.0);
            self.rate.set_property("max-rate", desired as i32);
            self.fps.store(desired, Ordering::Relaxed);
        }
    }

    /// Frames and bitrate since the last call.
    pub fn take_stats(&self, elapsed: Duration) -> Stats {
        let frames = self.counters.frames.swap(0, Ordering::Relaxed);
        let bytes = self.counters.bytes.swap(0, Ordering::Relaxed);
        let encode_us = self.counters.encode_us.swap(0, Ordering::Relaxed);
        let secs = elapsed.as_secs_f64().max(0.001);
        Stats {
            fps: frames as f64 / secs,
            kbps: bytes as f64 * 8.0 / 1000.0 / secs,
            encode_us: (encode_us / frames.max(1)) as u32,
        }
    }

    /// The host's monotonic clock, in microseconds, at the moment the video's
    /// timestamps (and so its RTP clock) read zero. `None` until the pipeline
    /// is running.
    pub fn clock_base_us(&self) -> Option<u64> {
        self.pipeline.base_time().map(|t| t.useconds())
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Report the first error on the pipeline's bus. Polls so the thread ends
/// soon after `stopped` is set.
pub fn watch_bus(pipeline: &gst::Pipeline, stopped: Arc<AtomicBool>, on_error: impl Fn(String) + Send + 'static) {
    let bus = pipeline.bus().expect("pipeline bus");
    let name = pipeline.name();
    std::thread::spawn(move || {
        let started = Instant::now();
        while !stopped.load(Ordering::Relaxed) {
            let Some(msg) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(200),
                &[gst::MessageType::Error, gst::MessageType::Eos, gst::MessageType::Warning],
            ) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Error(e) => {
                    let text = format!(
                        "{}: {} ({})",
                        e.src().map(|s| s.path_string().to_string()).unwrap_or_default(),
                        e.error(),
                        e.debug().unwrap_or_default()
                    );
                    warn!("{name} failed after {:?}: {text}", started.elapsed());
                    on_error(text);
                    return;
                }
                gst::MessageView::Eos(_) => {
                    on_error("capture ended".into());
                    return;
                }
                gst::MessageView::Warning(w) => debug!("{name}: {}", w.error()),
                _ => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames with no duration on a variable-rate stream, as GNOME's virtual
    /// screens send them, pass videorate without aborting, and the framerate
    /// cap still holds: 60 frames a second capped at 30 keeps every other one.
    #[test]
    fn frames_without_a_duration_survive_videorate() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "appsrc name=src format=time caps=video/x-raw,format=I420,width=16,height=16,framerate=0/1 \
             ! videorate name=rate drop-only=true max-rate=30 ! appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        give_frames_a_duration(&pipeline.by_name("rate").unwrap());
        let src = pipeline.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        for i in 0..20u64 {
            let mut buffer = gst::Buffer::from_mut_slice(vec![0u8; 16 * 16 * 3 / 2]);
            buffer.get_mut().unwrap().set_pts(gst::ClockTime::from_nseconds(i * 16_666_667));
            src.push_buffer(buffer).unwrap();
        }
        src.end_of_stream().unwrap();
        let mut frames = 0;
        while sink.pull_sample().is_ok() {
            frames += 1;
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(frames, 10);
    }
}
