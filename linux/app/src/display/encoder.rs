// SPDX-License-Identifier: GPL-3.0-or-later
//! Low-latency H.264 encoding of the virtual output's PipeWire stream with GStreamer.
use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use lava_core::VideoFrame;
use std::sync::Once;

/// Hardware encoders first; the software ones always work but cost CPU.
const ENCODERS: [&str; 5] = [
    "vah264lpenc",
    "vah264enc",
    "nvh264enc",
    "x264enc",
    "openh264enc",
];
/// Keyframe interval: a lost frame is recovered within this time even without a request.
const KEYFRAME_SECONDS: u32 = 2;
/// KWin only produces frames when the screen changes; resend the last one this often so a
/// static desktop still yields frames (and keyframe requests get answered).
const KEEPALIVE_MS: u32 = 250;

pub fn pick_encoder(available: impl Fn(&str) -> bool) -> Option<&'static str> {
    ENCODERS.into_iter().find(|name| available(name))
}

/// About 0.07 bits per pixel per frame, within 4–40 Mbit/s.
pub fn bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let bits = width as f64 * height as f64 * fps as f64 * 0.07;
    ((bits / 1000.0) as u32).clamp(4_000, 40_000)
}

fn encoder_element(name: &str, kbps: u32, fps: u32) -> String {
    let gop = fps * KEYFRAME_SECONDS;
    match name {
        "vah264lpenc" | "vah264enc" => format!(
            "{name} rate-control=cbr bitrate={kbps} key-int-max={gop} b-frames=0 target-usage=7"
        ),
        "nvh264enc" => format!(
            "nvh264enc preset=low-latency-hp rc-mode=cbr bitrate={kbps} gop-size={gop} bframes=0 zerolatency=true"
        ),
        "x264enc" => format!(
            "x264enc tune=zerolatency speed-preset=ultrafast bitrate={kbps} key-int-max={gop} bframes=0 sliced-threads=true"
        ),
        _ => format!(
            "openh264enc bitrate={} gop-size={gop} complexity=low rate-control=bitrate",
            kbps * 1000
        ),
    }
}

/// The pipeline for PipeWire node `node`, scaled to exactly `width`×`height`.
pub fn pipeline_description(node: u32, width: u32, height: u32, fps: u32, encoder: &str) -> String {
    // `path` takes the node ID that KWin reports (`target-object` wants a serial or name).
    format!(
        "pipewiresrc path={node} do-timestamp=true keepalive-time={KEEPALIVE_MS} \
         ! videoconvert n-threads=4 ! videoscale \
         ! video/x-raw,format=NV12,width={width},height={height} \
         ! queue leaky=downstream max-size-buffers=1 max-size-time=0 max-size-bytes=0 \
         ! {} \
         ! h264parse config-interval=-1 \
         ! video/x-h264,stream-format=byte-stream,alignment=au \
         ! appsink name=sink sync=false max-buffers=2 drop=true",
        encoder_element(encoder, bitrate_kbps(width, height, fps), fps)
    )
}

pub struct Encoder {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    pub name: &'static str,
}

impl Encoder {
    /// Starts encoding; `on_frame` runs on a GStreamer streaming thread for every access unit.
    pub fn start(
        node: u32,
        width: u32,
        height: u32,
        fps: u32,
        on_frame: impl Fn(VideoFrame) + Send + Sync + 'static,
    ) -> Result<Self> {
        static INIT: Once = Once::new();
        let mut init = Ok(());
        INIT.call_once(|| init = gst::init());
        init.context("GStreamer is not available")?;
        if gst::ElementFactory::find("pipewiresrc").is_none() {
            bail!("the GStreamer PipeWire plugin (pipewiresrc) is not installed");
        }
        let name = pick_encoder(|name| gst::ElementFactory::find(name).is_some()).context(
            "no H.264 encoder found; install gst-plugins-ugly (x264) or gst-plugins-bad",
        )?;
        let description = pipeline_description(node, width, height, fps, name);
        tracing::info!(%description, "starting second-screen encoder");
        let pipeline = gst::parse::launch(&description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .context("missing appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("not an appsink"))?;
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    on_frame(VideoFrame {
                        pts_us: buffer.pts().map(|t| t.useconds()).unwrap_or(0),
                        keyframe: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
                        data: map.as_slice().to_vec(),
                    });
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self {
            pipeline,
            sink,
            name,
        })
    }

    /// Asks the encoder for a keyframe with SPS/PPS.
    pub fn force_keyframe(&self) {
        let event = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        self.sink.send_event(event);
    }

    /// The first pipeline error, if any (non-blocking).
    pub fn error(&self) -> Option<String> {
        let bus = self.pipeline.bus()?;
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Error(error) => {
                    return Some(format!("{} ({:?})", error.error(), error.debug()));
                }
                gst::MessageView::Eos(_) => return Some("the screen stream ended".into()),
                _ => {}
            }
        }
        None
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_encoders_are_preferred_and_software_is_the_fallback() {
        assert_eq!(pick_encoder(|_| true), Some("vah264lpenc"));
        assert_eq!(
            pick_encoder(|n| n == "x264enc" || n == "openh264enc"),
            Some("x264enc")
        );
        assert_eq!(pick_encoder(|n| n == "openh264enc"), Some("openh264enc"));
        assert_eq!(pick_encoder(|_| false), None);
    }

    #[test]
    fn bitrate_scales_with_resolution_within_limits() {
        assert_eq!(bitrate_kbps(1920, 1080, 60), 8709);
        assert_eq!(bitrate_kbps(640, 480, 30), 4000);
        assert_eq!(bitrate_kbps(7680, 4320, 60), 40000);
    }

    #[test]
    fn pipeline_has_low_latency_settings() {
        let description = pipeline_description(42, 1728, 1080, 60, "x264enc");
        for part in [
            "pipewiresrc path=42",
            "keepalive-time=250",
            "width=1728,height=1080",
            "tune=zerolatency",
            "bframes=0",
            "key-int-max=120",
            "config-interval=-1",
            "stream-format=byte-stream,alignment=au",
            "sync=false",
        ] {
            assert!(description.contains(part), "{part} missing: {description}");
        }
    }

    /// Runs the real pipeline on a test source when GStreamer and x264 are installed.
    #[test]
    fn software_encoder_produces_a_keyframe_first() {
        if gst::init().is_err()
            || gst::ElementFactory::find("x264enc").is_none()
            || gst::ElementFactory::find("videotestsrc").is_none()
        {
            return;
        }
        let description = pipeline_description(0, 320, 240, 30, "x264enc").replace(
            "pipewiresrc path=0 do-timestamp=true keepalive-time=250",
            "videotestsrc is-live=true num-buffers=10",
        );
        let pipeline = gst::parse::launch(&description)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let sink = pipeline
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("encoded frame");
        let buffer = sample.buffer().unwrap();
        assert!(!buffer.flags().contains(gst::BufferFlags::DELTA_UNIT));
        let map = buffer.map_readable().unwrap();
        assert!(map.starts_with(&[0, 0, 0, 1]) || map.starts_with(&[0, 0, 1]));
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
