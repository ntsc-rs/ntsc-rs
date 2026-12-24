use std::{
    future::Future,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    task::{Poll, Waker},
};

use futures_lite::FutureExt;
use gstreamer::{ClockTime, prelude::*};
use gstreamer_video::VideoFormat;
use log::debug;
use snafu::ResultExt;

use crate::{
    app::render_settings::RenderPipelineSettings,
    gst_utils::{
        gstreamer_error::GstreamerError,
        multi_file_path::format_path_for_multi_file,
        ntsc_pipeline::{NtscPipeline, VideoElemMetadata, VideoScale},
        ntscrs_filter::NtscFilterSettings,
    },
};

use super::{
    error::{ApplicationError, CreatePipelineSnafu, CreateRenderJobSnafu, RenderJobPipelineSnafu},
    executor::ApplessExecutor,
    render_settings::{
        Ffv1BitDepth, H264Settings, PngSettings, RenderPipelineCodec, StillImageSettings,
    },
    ui_context::UIContext,
};

#[derive(Debug, Clone, Copy)]
pub struct RenderJobProgress {
    /// Fractional progress.
    pub progress: f64,
    /// Current rendered position in the stream.
    pub position: Option<ClockTime>,
    /// Total duration of the stream.
    pub duration: Option<ClockTime>,
    /// Estimated time remaining, in seconds.
    pub estimated_time_remaining: Option<f64>,
}

impl RenderJobProgress {
    const WAITING: Self = Self {
        progress: 0.0,
        position: None,
        duration: None,
        estimated_time_remaining: None,
    };

    const COMPLETE: Self = Self {
        progress: 1.0,
        position: None,
        duration: None,
        estimated_time_remaining: None,
    };
}

#[derive(Debug, Clone)]
pub enum RenderJobState {
    Waiting,
    Rendering,
    Paused,
    Complete { end_time: f64 },
    Error(Arc<GstreamerError>),
}

#[derive(Debug)]
struct Eta {
    /// EMA bias-correction weight.
    correction_weight: f64,
    /// Previous absolute progress value.
    prev_progress: f64,
    /// Previous absolute time value.
    prev_time: Option<f64>,
    /// EMA of the rate.
    rate: f64,
    /// Half-life in seconds.
    half_life: f64,
}

impl Eta {
    /// Minimum delta time for an update to be considered.
    const MIN_DELTA_TIME: f64 = 1.0 / 10.0;

    fn new(half_life: f64) -> Self {
        Self {
            correction_weight: 0.0,
            prev_progress: 0.0,
            prev_time: None,
            rate: 0.0,
            half_life,
        }
    }

    fn update(&mut self, progress: f64, time: f64) -> Option<f64> {
        let Some(prev_time) = self.prev_time.as_mut() else {
            self.prev_time = Some(time);
            self.prev_progress = progress;
            return None;
        };

        if time - *prev_time < Self::MIN_DELTA_TIME || progress == self.prev_progress {
            return None;
        }

        let delta_progress = progress - std::mem::replace(&mut self.prev_progress, progress);
        let delta_time = time - std::mem::replace(prev_time, time);

        // Since we're using the half-life formulation, the ln(2) and exp cancel out and we can just use exp2 instead.
        let t = (-delta_time / self.half_life).exp2();

        let new_rate = delta_progress / delta_time;
        self.rate = new_rate + ((self.rate - new_rate) * t);
        self.correction_weight = 1.0 + t * (self.correction_weight - 1.0);

        let time_remaining = (1.0 - progress) * self.correction_weight / self.rate;

        if !time_remaining.is_finite() {
            return None;
        }

        Some(time_remaining)
    }

    fn resume(&mut self, time: f64) {
        self.prev_time = Some(time);
    }
}

#[derive(Debug)]
pub struct RenderJob {
    pub settings: RenderPipelineSettings,
    pub pipeline: NtscPipeline,
    pub state: Arc<Mutex<RenderJobState>>,
    /// Start time + all time spent paused.
    pub start_time: Option<f64>,
    /// Time at which we paused.
    pause_time: Option<f64>,
    last_position: Option<ClockTime>,
    last_duration: Option<ClockTime>,
    eta_tracker: Eta,
    pub smoothed_eta: Option<f64>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl RenderJob {
    /// Only update the ETA if it's this many seconds longer than the current one.
    const PROGRESS_ETA_HYSTERESIS: f64 = 1.0;

    fn new(
        settings: RenderPipelineSettings,
        pipeline: NtscPipeline,
        state: Arc<Mutex<RenderJobState>>,
        waker: Arc<Mutex<Option<Waker>>>,
    ) -> Self {
        Self {
            settings,
            pipeline,
            state,
            start_time: None,
            pause_time: None,
            last_position: None,
            last_duration: None,
            eta_tracker: Eta::new(10.0),
            smoothed_eta: None,
            waker,
        }
    }

    pub fn create(
        executor: &(impl ApplessExecutor + Clone + 'static),
        ctx: &(impl UIContext + 'static),
        src_path: &Path,
        settings: RenderPipelineSettings,
        still_image_settings: &StillImageSettings,
        scale: Option<VideoScale>,
    ) -> Result<Self, GstreamerError> {
        let src = gstreamer::ElementFactory::make("filesrc")
            .property("location", src_path)
            .build()?;

        let settings = Arc::new(settings);
        let settings_audio_closure = Arc::clone(&settings);
        let settings_video_closure = Arc::clone(&settings);
        let seek_to = match settings.codec_settings {
            RenderPipelineCodec::Png(PngSettings { seek_to, .. }) => Some(seek_to),
            _ => None,
        };

        let output_elems_cell = Arc::new(OnceLock::new());
        let output_elems_cell_video = Arc::clone(&output_elems_cell);
        let closure_settings = settings.clone();
        let create_output_elems = move |pipeline: &gstreamer::Pipeline| -> Result<
            (Option<gstreamer::Element>, gstreamer::Element),
            GstreamerError,
        > {
            let video_mux = match &closure_settings.codec_settings {
                RenderPipelineCodec::H264(_) => Some(
                    gstreamer::ElementFactory::make("mp4mux")
                        .name("output_muxer")
                        .build()?,
                ),
                RenderPipelineCodec::Ffv1(_) => Some(
                    gstreamer::ElementFactory::make("matroskamux")
                        .name("output_muxer")
                        .build()?,
                ),
                RenderPipelineCodec::Png(_) | RenderPipelineCodec::PngSequence(_) => None,
            };

            let file_sink = match &closure_settings.codec_settings {
                RenderPipelineCodec::PngSequence(_) => {
                    gstreamer::ElementFactory::make("multifilesink")
                        .property(
                            "location",
                            format_path_for_multi_file(closure_settings.output_path.as_path()),
                        )
                        .build()?
                }
                _ => gstreamer::ElementFactory::make("filesink")
                    .property("location", closure_settings.output_path.as_path())
                    .build()?,
            };

            pipeline.add(&file_sink)?;
            file_sink.sync_state_with_parent()?;

            if let Some(video_mux) = video_mux {
                pipeline.add(&video_mux)?;
                video_mux.link(&file_sink)?;
                video_mux.sync_state_with_parent()?;

                Ok((Some(video_mux.clone()), video_mux))
            } else {
                Ok((None, file_sink))
            }
        };

        let create_output_elems_audio = create_output_elems.clone();
        let create_output_elems_video = create_output_elems.clone();

        let job_state = Arc::new(Mutex::new(RenderJobState::Waiting));
        let job_state_for_handler = Arc::clone(&job_state);
        let exec = executor.clone();
        let exec_for_handler = executor.clone();
        let ctx_for_handler = ctx.clone();
        let waker = Arc::new(Mutex::new(None::<Waker>));
        let waker_for_handler = waker.clone();

        let is_png = matches!(settings.codec_settings, RenderPipelineCodec::Png(_));

        let pipeline = NtscPipeline::try_new(
            src,
            move |pipeline| {
                let (audio_out, _) = output_elems_cell
                    .get_or_init(|| create_output_elems_audio(pipeline))
                    .as_ref()
                    .map_err(|err| err.clone())?;
                if let Some(audio_out) = audio_out {
                    let audio_enc = match settings_audio_closure.codec_settings {
                        RenderPipelineCodec::H264(_) => {
                            gstreamer::ElementFactory::make("avenc_aac").build()?
                        }
                        RenderPipelineCodec::Ffv1(_) => {
                            gstreamer::ElementFactory::make("flacenc").build()?
                        }
                        RenderPipelineCodec::Png(_) | RenderPipelineCodec::PngSequence(_) => {
                            return Ok(None);
                        }
                    };

                    pipeline.add(&audio_enc)?;
                    audio_enc.link(audio_out)?;
                    audio_enc.sync_state_with_parent()?;
                    Ok(Some(audio_enc))
                } else {
                    Ok(None)
                }
            },
            move |pipeline, VideoElemMetadata { .. }| {
                let (_, video_out) = output_elems_cell_video
                    .get_or_init(|| create_output_elems_video(pipeline))
                    .as_ref()
                    .map_err(|err| err.clone())?;

                let (video_enc, pixel_formats) = match &settings_video_closure.codec_settings {
                    RenderPipelineCodec::H264(h264_settings) => {
                        // Load the x264enc plugin so the enum classes exist. Nothing seems to work except actually instantiating an Element.
                        let _ = gstreamer::ElementFactory::make("x264enc").build().unwrap();
                        #[allow(non_snake_case)]
                        let GstX264EncPass = gstreamer::glib::EnumClass::with_type(
                            gstreamer::glib::Type::from_name("GstX264EncPass").unwrap(),
                        )
                        .unwrap();
                        #[allow(non_snake_case)]
                        let GstX264EncPreset = gstreamer::glib::EnumClass::with_type(
                            gstreamer::glib::Type::from_name("GstX264EncPreset").unwrap(),
                        )
                        .unwrap();

                        let video_enc = gstreamer::ElementFactory::make("x264enc")
                            // CRF mode
                            .property("pass", GstX264EncPass.to_value_by_nick("quant").unwrap())
                            // invert CRF (so that low numbers = low quality)
                            .property("quantizer", 50 - h264_settings.quality as u32)
                            .property(
                                "speed-preset",
                                GstX264EncPreset
                                    .to_value(9 - h264_settings.encode_speed as i32)
                                    .unwrap(),
                            )
                            .build()?;

                        let pixel_formats = Self::pixel_formats_for(
                            if h264_settings.ten_bit { 10 } else { 8 },
                            h264_settings.chroma_subsampling,
                        );

                        (video_enc, pixel_formats)
                    }
                    RenderPipelineCodec::Ffv1(ffv1_settings) => {
                        // Load the plugin so the avcodeccontext-threads enum class exists
                        let _ = gstreamer::ElementFactory::make("avenc_ffv1")
                            .build()
                            .unwrap();
                        let avcodeccontext_threads = gstreamer::glib::EnumClass::with_type(
                            gstreamer::glib::Type::from_name("avcodeccontext-threads").unwrap(),
                        )
                        .unwrap();

                        let video_enc = gstreamer::ElementFactory::make("avenc_ffv1")
                            // Enable multithreaded encoding (0 means "auto-detect number of threads")
                            .property("threads", avcodeccontext_threads.to_value(0).unwrap())
                            // 16 slices (improves multithreading capability)
                            .property("slices", 16i32)
                            .build()?;

                        let pixel_formats = Self::pixel_formats_for(
                            match ffv1_settings.bit_depth {
                                Ffv1BitDepth::Bits8 => 8,
                                Ffv1BitDepth::Bits10 => 10,
                                Ffv1BitDepth::Bits12 => 12,
                            },
                            ffv1_settings.chroma_subsampling,
                        );

                        (video_enc, pixel_formats)
                    }
                    RenderPipelineCodec::Png(PngSettings { settings, .. })
                    | RenderPipelineCodec::PngSequence(settings) => {
                        let mut builder = gstreamer::ElementFactory::make("pngenc")
                            .property("compression-level", settings.compression_level as u32);

                        if matches!(
                            &settings_video_closure.codec_settings,
                            RenderPipelineCodec::Png(_)
                        ) {
                            builder = builder.property("snapshot", true)
                        }

                        let video_enc = builder.build()?;

                        let pixel_formats: &[VideoFormat] = &[VideoFormat::Rgb];

                        (video_enc, pixel_formats)
                    }
                };

                let mut elems = Vec::<gstreamer::Element>::new();

                let video_ntsc = gstreamer::ElementFactory::make("ntscfilter")
                    .property(
                        "settings",
                        NtscFilterSettings(settings_video_closure.effect_settings.clone()),
                    )
                    .property(
                        "force-interlaced-output",
                        settings_video_closure.interlaced_output,
                    )
                    .build()?;
                elems.push(video_ntsc.clone());

                // libx264 can't encode 4:2:0 subsampled videos with odd dimensions. Pad them out to even dimensions.
                if let RenderPipelineCodec::H264(H264Settings {
                    chroma_subsampling: true,
                    ..
                }) = &settings_video_closure.codec_settings
                {
                    let video_padding =
                        gstreamer::ElementFactory::make("videopadfilter").build()?;
                    elems.push(video_padding);
                }

                let ntsc_caps_filter = gstreamer::ElementFactory::make("capsfilter")
                    .property(
                        "caps",
                        gstreamer_video::VideoCapsBuilder::new()
                            .format(gstreamer_video::VideoFormat::Argb64)
                            .build(),
                    )
                    .build()?;
                elems.push(ntsc_caps_filter);

                let video_convert = gstreamer::ElementFactory::make("videoconvert").build()?;
                elems.push(video_convert);

                let video_caps = gstreamer_video::VideoCapsBuilder::new()
                    .format_list(pixel_formats.iter().copied())
                    .build();
                let caps_filter = gstreamer::ElementFactory::make("capsfilter")
                    .property("caps", &video_caps)
                    .build()?;
                elems.push(caps_filter);

                elems.push(video_enc.clone());

                pipeline.add_many(elems.iter())?;
                gstreamer::Element::link_many(elems.iter())?;

                video_enc.link(video_out)?;

                for elem in elems.iter() {
                    elem.sync_state_with_parent()?;
                }
                video_enc.sync_state_with_parent()?;

                Ok(video_ntsc)
            },
            move |bus, msg| {
                let job_state = &job_state_for_handler;
                let exec = &exec;
                let ctx = &ctx_for_handler;
                let waker = &waker_for_handler;

                let handle_msg = move |_bus, msg: &gstreamer::Message| -> Option<()> {
                    debug!("{:?}", msg);
                    let src = msg.src()?;

                    if let gstreamer::MessageView::Error(err) = msg.view() {
                        let mut job_state = job_state.lock().unwrap();
                        if !matches!(*job_state, RenderJobState::Error(_)) {
                            *job_state = RenderJobState::Error(Arc::new(err.error().into()));
                            ctx.request_repaint();
                            if let Some(waker) = &*waker.lock().unwrap() {
                                waker.wake_by_ref();
                            }
                        }
                    }

                    // Make sure we're listening to a pipeline event
                    if let Some(pipeline) = src.downcast_ref::<gstreamer::Pipeline>() {
                        let pipeline_for_handler = pipeline.clone();
                        if let gstreamer::MessageView::Eos(_) = msg.view() {
                            let job_state_inner = Arc::clone(job_state);
                            let end_time = ctx.current_time();
                            exec.spawn(async move {
                                let _ = pipeline_for_handler.set_state(gstreamer::State::Null);
                                *job_state_inner.lock().unwrap() =
                                    RenderJobState::Complete { end_time };
                                None
                            })
                        }

                        if let gstreamer::MessageView::StateChanged(state_changed) = msg.view() {
                            if state_changed.pending() == gstreamer::State::Null {
                                let end_time = ctx.current_time();
                                *job_state.lock().unwrap() = RenderJobState::Complete { end_time };
                            } else {
                                *job_state.lock().unwrap() = match state_changed.current() {
                                    gstreamer::State::Paused => RenderJobState::Paused,
                                    gstreamer::State::Playing => RenderJobState::Rendering,
                                    gstreamer::State::Ready => RenderJobState::Waiting,
                                    gstreamer::State::Null => {
                                        let end_time = ctx.current_time();
                                        RenderJobState::Complete { end_time }
                                    }
                                    gstreamer::State::VoidPending => {
                                        unreachable!("current state should never be VOID_PENDING")
                                    }
                                };
                            }
                            ctx.request_repaint();
                            if let Some(waker) = &*waker.lock().unwrap() {
                                waker.wake_by_ref();
                            }
                        }
                    }

                    Some(())
                };

                handle_msg(bus, msg);

                gstreamer::BusSyncReply::Drop
            },
            if is_png {
                None
            } else {
                Some(still_image_settings.duration)
            },
            scale,
            still_image_settings.framerate,
            Some(move |p: Result<gstreamer::Pipeline, _>| {
                exec_for_handler.spawn(async move {
                    Some(Box::new(move || -> Result<(), ApplicationError> {
                        let pipeline = p.context(CreatePipelineSnafu)?;

                        if let Some(seek_to) = seek_to {
                            pipeline
                                .seek_simple(
                                    gstreamer::SeekFlags::FLUSH | gstreamer::SeekFlags::ACCURATE,
                                    seek_to,
                                )
                                .map_err(|e| e.into())
                                .context(CreateRenderJobSnafu)?;
                        }

                        pipeline
                            .set_state(gstreamer::State::Playing)
                            .map_err(|e| e.into())
                            .context(CreateRenderJobSnafu)?;
                        Ok(())
                    }) as _)
                });
            }),
        )?;

        pipeline.set_state(gstreamer::State::Paused)?;

        Ok(RenderJob::new(
            settings.as_ref().clone(),
            pipeline,
            job_state,
            waker,
        ))
    }

    fn pixel_formats_for(bit_depth: usize, chroma_subsampling: bool) -> &'static [VideoFormat] {
        match (bit_depth, chroma_subsampling) {
            (8, false) => &[
                VideoFormat::Y444,
                VideoFormat::V308,
                VideoFormat::Iyu2,
                VideoFormat::Nv24,
            ],
            (8, true) => &[
                VideoFormat::I420,
                VideoFormat::Yv12,
                VideoFormat::Nv12,
                VideoFormat::Nv21,
            ],
            (10, false) => &[VideoFormat::Y44410be, VideoFormat::Y44410le],
            (10, true) => &[VideoFormat::I42010be, VideoFormat::I42010le],
            (12, false) => &[VideoFormat::Y44412be, VideoFormat::Y44412le],
            (12, true) => &[VideoFormat::I42012be, VideoFormat::I42012le],
            _ => panic!("No pixel format for bit depth {bit_depth}"),
        }
    }

    pub fn update_progress(&mut self, ctx: &(impl UIContext + 'static)) -> RenderJobProgress {
        let job_state = self.state.lock().unwrap().clone();

        match job_state {
            RenderJobState::Waiting => RenderJobProgress::WAITING,
            RenderJobState::Complete { .. } => RenderJobProgress::COMPLETE,
            RenderJobState::Paused | RenderJobState::Rendering | RenderJobState::Error(_) => {
                if let Some(position) = self.pipeline.query_position::<ClockTime>() {
                    self.last_position = Some(position);
                };
                if let Some(duration) = self.pipeline.query_duration::<ClockTime>() {
                    self.last_duration = Some(duration);
                };

                let (progress, estimated_time_remaining) =
                    match (self.last_position, self.last_duration) {
                        (Some(position), Some(duration)) => {
                            let progress = position.nseconds() as f64 / duration.nseconds() as f64;
                            let current_time = ctx.current_time();
                            let estimated_time_remaining =
                                matches!(job_state, RenderJobState::Rendering)
                                    .then(|| self.eta_tracker.update(progress, current_time))
                                    .flatten();

                            if let Some(estimated_time_remaining) = estimated_time_remaining {
                                // We want to avoid the countdown flickering up and down. There would sometimes be cases where
                                // the countdown ticks down a second, the ETA is recalculated and is 0.1 seconds longer, the
                                // countdown ticks back up to the next second for that 0.1s, then it ticks back down. We can
                                // avoid this by doing hysteresis: if the calculated ETA is close enough to the one we
                                // calculated last time, don't update it. However, we don't want to get stuck with whatever
                                // random sample happens to first fall within the hysteresis range. So, we allow calculated
                                // ETAs that are earlier than the current one by *any* amount, or longer by the hysteresis
                                // threshold amount. This biases the countdown and makes it lose about a second by ticking a
                                // bit fast, but is relatively consistent.
                                let should_update_eta =
                                    self.smoothed_eta.is_none_or(|smoothed_eta| {
                                        !(0.0..Self::PROGRESS_ETA_HYSTERESIS)
                                            .contains(&(estimated_time_remaining - smoothed_eta))
                                    });
                                if should_update_eta {
                                    self.smoothed_eta = Some(estimated_time_remaining);
                                }
                            }

                            (progress, self.smoothed_eta)
                        }
                        _ => (0.0, None),
                    };

                RenderJobProgress {
                    progress,
                    position: self.last_position,
                    duration: self.last_duration,
                    estimated_time_remaining,
                }
            }
        }
    }

    pub fn pause_at_time(&mut self, time: f64) -> Result<(), ApplicationError> {
        self.pipeline
            .set_state(gstreamer::State::Paused)
            .map_err(GstreamerError::from)
            .context(RenderJobPipelineSnafu)?;

        self.pause_time = Some(time);

        Ok(())
    }

    pub fn resume_at_time(&mut self, time: f64) -> Result<(), ApplicationError> {
        self.pipeline
            .set_state(gstreamer::State::Playing)
            .map_err(GstreamerError::from)
            .context(RenderJobPipelineSnafu)?;

        if let Some(pause_time) = self.pause_time.take()
            && let Some(start_time) = self.start_time
        {
            self.start_time = Some(start_time + (time - pause_time));
        }

        self.eta_tracker.resume(time);

        Ok(())
    }
}

impl Drop for RenderJob {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

impl Future for RenderJob {
    type Output = RenderJobState;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        *self.waker.lock().unwrap() = Some(cx.waker().clone());

        let state = self.state.lock().unwrap();
        match &*state {
            RenderJobState::Waiting | RenderJobState::Rendering | RenderJobState::Paused => {
                Poll::Pending
            }
            RenderJobState::Complete { .. } | RenderJobState::Error(..) => {
                Poll::Ready(state.clone())
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SharedRenderJob(Arc<Mutex<RenderJob>>);

impl SharedRenderJob {
    pub fn new(render_job: RenderJob) -> Self {
        Self(Arc::new(Mutex::new(render_job)))
    }

    pub fn lock(&self) -> MutexGuard<'_, RenderJob> {
        self.0.lock().unwrap()
    }
}

impl Future for SharedRenderJob {
    type Output = RenderJobState;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.as_ref();
        let mut this = this.0.lock().unwrap();
        this.poll(cx)
    }
}
