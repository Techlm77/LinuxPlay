//! Capturing from a portal that shares the screen alone: that of sway and
//! labwc, or Hyprland's.
//!
//! These send a picture only when the screen changes, and `pipewiresrc` is
//! made for ones that always do. When it starts it also stops the stream for a
//! moment, and goes by the time of the first picture to tell when the next
//! ones are due. xdg-desktop-portal-wlr 0.8 takes that badly: it hands over an
//! unfinished picture without a time, after which `pipewiresrc` waits for years,
//! or it asks the compositor for a second picture before it has the first, and
//! is thrown out. So such a capture is started by hand, and the times of its
//! pictures are set here.

use std::time::Duration;

use anyhow::{Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use tracing::debug;

/// What a `pipewiresrc` is named in a pipeline to be started with [`start`].
pub const NAME: &str = "cast-source";
/// How long the stream rests after its first start, for the picture asked for
/// then to come: a few frames of any screen.
const FIRST_PICTURE: Duration = Duration::from_millis(150);
/// A picture older than this, or from the future, has no usable time.
const OLDEST: gst::ClockTime = gst::ClockTime::from_seconds(1);

/// The capture in `pipeline` that needs [`start`], if it has one.
pub fn find(pipeline: &gst::Pipeline) -> Option<gst::Element> {
    pipeline.by_name(NAME)
}

/// Start `pipeline` with its capture `source`.
pub fn start(pipeline: &gst::Pipeline, source: &gst::Element) -> Result<()> {
    let pad = source.static_pad("src").context("a capture without an output")?;
    keep_format(&pad);
    set_times(&pad, pipeline);
    // The rest first, then the capture on its own.
    source.set_locked_state(true);
    let result = pipeline.set_state(gst::State::Playing).map(drop).and_then(|()| {
        // Without a clock it passes pictures on as they come.
        let _ = source.set_clock(None::<&gst::Clock>);
        source.set_state(gst::State::Paused)?;
        std::thread::sleep(FIRST_PICTURE);
        source.set_state(gst::State::Playing)
    });
    source.set_locked_state(false);
    if result.is_err() {
        let _ = pipeline.set_state(gst::State::Null);
    }
    result.map(drop).context("starting the screen capture")
}

/// Keep later elements from having the capture negotiate again: it would leave
/// the stream and join it anew. They take its pictures as they are either way.
fn keep_format(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| match info.event().map(|e| e.type_()) {
        Some(gst::EventType::Reconfigure) => gst::PadProbeReturn::Drop,
        _ => gst::PadProbeReturn::Ok,
    });
}

/// Give every picture its time on `pipeline`'s clock, and leave out unfinished
/// ones.
fn set_times(pad: &gst::Pad, pipeline: &gst::Pipeline) {
    let pipeline = pipeline.downgrade();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let (Some(pipeline), Some(picture)) = (pipeline.upgrade(), info.buffer_mut()) else { return gst::PadProbeReturn::Ok };
        if picture.flags().contains(gst::BufferFlags::CORRUPTED) {
            debug!("left out an unfinished picture");
            return gst::PadProbeReturn::Drop;
        }
        let Some((clock, started)) = pipeline.clock().zip(pipeline.base_time()) else { return gst::PadProbeReturn::Ok };
        let time = captured_at(picture.pts(), clock.time()).saturating_sub(started);
        // The memory goes back to the compositor with the original.
        let original = picture.clone();
        let picture = picture.make_mut();
        gst::ParentBufferMeta::add(picture, &original);
        picture.set_pts(time);
        picture.set_dts(gst::ClockTime::NONE);
        gst::PadProbeReturn::Ok
    });
}

/// When a picture was captured: the compositor's time for it, which is on the
/// same monotonic clock, if it is believable.
fn captured_at(stamp: Option<gst::ClockTime>, now: gst::ClockTime) -> gst::ClockTime {
    stamp.filter(|&t| t <= now && now - t < OLDEST).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_believable_time_is_taken() {
        let ms = gst::ClockTime::from_mseconds;
        let now = ms(1_458_678);
        assert_eq!(captured_at(Some(now - ms(4)), now), now - ms(4));
        for odd in [None, Some(gst::ClockTime::ZERO), Some(now - ms(1_000)), Some(now + ms(1))] {
            assert_eq!(captured_at(odd, now), now);
        }
    }

    #[test]
    fn pictures_come_with_the_pipelines_time() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc name={NAME} is-live=true ! video/x-raw,width=64,height=64,framerate=30/1 \
             ! appsink name=sink sync=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let source = find(&pipeline).unwrap();
        start(&pipeline, &source).unwrap();
        assert_eq!(source.state(gst::ClockTime::from_seconds(2)).1, gst::State::Playing);
        let sink = pipeline.by_name("sink").unwrap().downcast::<gstreamer_app::AppSink>().unwrap();
        for _ in 0..3 {
            let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(2)).expect("a picture");
            let late = sink.current_running_time().unwrap().saturating_sub(sample.buffer().unwrap().pts().unwrap());
            assert!(late < gst::ClockTime::from_mseconds(500), "{late} late");
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert_eq!(source.current_state(), gst::State::Null, "the capture stops with the rest");
    }
}
