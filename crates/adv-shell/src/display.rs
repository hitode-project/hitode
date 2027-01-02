//! UI mailboxes and the frame boundary adapter; display owns rendering policy.
use adv_device::frame::{self, SwapImage};
use adv_display::{
    compositor::Compositor,
    display::{self, Display},
    plan,
};
use adv_gpu::{Device, Queue};
use adv_sync::WakeEvent;
pub use plan::{DisplayProfile, Upscaler};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[derive(Clone, Copy, Default)]
pub struct ViewSettings {
    pub scaling: crate::Scaling,
    pub dedither: bool,
    pub profile: DisplayProfile,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Placement {
    pub rectangle: [f32; 4],
    pub nearest: bool,
}
/// Where the view shows a guest window, in view pixels, and its size in
/// window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowLayer {
    pub id: u32,
    pub rectangle: [f32; 4],
    pub size: (u32, u32),
}
struct Mailbox {
    settings: plan::Settings,
    dirty: bool,
    trim: bool,
    window: Option<Option<Box<dyn Compositor>>>,
    wake: Option<frame::Waker>,
}
impl Mailbox {
    fn poke(&self) {
        if let Some(w) = &self.wake {
            w.poke();
        }
    }
}
#[derive(Default)]
struct FeedbackQueue {
    items: VecDeque<Result<Feedback, String>>,
    woken: bool,
}

pub(crate) struct Shared {
    settings: Mutex<Mailbox>,
    #[cfg(target_os = "macos")]
    pub(crate) damage_hud: display::DamageHud,
    /// Display refreshes the UI's frame clock counted.
    refreshes: AtomicU64,
    /// True when the display holds a deferred or held frame waiting on a refresh.
    needs_refresh: AtomicBool,
    feedback: Mutex<FeedbackQueue>,
    wake: WakeEvent,
}
impl Shared {
    pub(crate) fn damage(&self, enabled: bool) {
        let mut mailbox = self.settings.lock().unwrap();
        mailbox.settings.damage_overlay = enabled;
        #[cfg(target_os = "macos")]
        self.damage_hud.set_enabled(enabled);
        mailbox.dirty = true;
        mailbox.poke();
    }

    fn push_coalesced(q: &mut VecDeque<Result<Feedback, String>>, value: Result<Feedback, String>) {
        match &value {
            Ok(Feedback::Attached) => {
                if q.iter().any(|item| matches!(item, Ok(Feedback::Attached))) {
                    return;
                }
            }
            Ok(Feedback::Statistics(_)) => {
                if matches!(q.back(), Some(Ok(Feedback::Statistics(_)))) {
                    *q.back_mut().unwrap() = value;
                    return;
                }
            }
            Ok(Feedback::Presented(_)) => {
                if matches!(q.back(), Some(Ok(Feedback::Statistics(_)))) {
                    q.pop_back();
                }
            }
            Err(_) => {}
        }
        if q.len() == 128 {
            q.pop_front();
        }
        q.push_back(value);
    }

    fn send(&self, value: Result<Feedback, String>) {
        self.send_batch_with_wake([value], true);
    }

    #[cfg(test)]
    fn send_batch(&self, values: impl IntoIterator<Item = Result<Feedback, String>>) {
        self.send_batch_with_wake(values, true);
    }

    fn send_batch_with_wake(
        &self,
        values: impl IntoIterator<Item = Result<Feedback, String>>,
        wake_now: bool,
    ) {
        let should_wake = {
            let mut q = self.feedback.lock().unwrap();
            for value in values {
                Self::push_coalesced(&mut q.items, value);
            }
            if wake_now && !q.woken && !q.items.is_empty() {
                q.woken = true;
                true
            } else {
                false
            }
        };
        if should_wake {
            self.wake.signal();
        }
    }
}
pub(crate) struct Presented {
    pub serial: u64,
    pub canvas: (u32, u32),
    pub placement: Placement,
    pub windows: Arc<[WindowLayer]>,
    pub cursor_regions: Arc<[adv_runtime::VideoCursorRegion]>,
    pub elapsed: Duration,
    pub at: Instant,
    pub stats: crate::performance::NativePresentation,
}
pub(crate) enum Feedback {
    /// A present went to the compositor: the frame clock should fire on the
    /// next refresh, before the present latches.
    Attached,
    Presented(Presented),
    Statistics(crate::performance::NativePresentation),
}
pub struct Ui {
    shared: Arc<Shared>,
    #[cfg(target_os = "android")]
    caps: plan::CompositorCaps,
}
impl Ui {
    pub(crate) fn report_settings(&self) -> (adv_report::Upscaler, adv_report::Scaling) {
        let mailbox = self.shared.settings.lock().unwrap();
        let upscaler = match mailbox.settings.upscaler {
            Upscaler::Off => adv_report::Upscaler::Off,
            Upscaler::Anime4k => adv_report::Upscaler::Anime4k,
            Upscaler::Cunny => adv_report::Upscaler::Cunny,
            Upscaler::Artcnn => adv_report::Upscaler::Artcnn,
            Upscaler::K7 => adv_report::Upscaler::K7,
            _ => unreachable!(),
        };
        let scaling = match mailbox.settings.placement {
            crate::Scaling::Fit => adv_report::Scaling::Fit,
            crate::Scaling::Integer => adv_report::Scaling::Integer,
            crate::Scaling::Stretch => adv_report::Scaling::Stretch,
            crate::Scaling::Custom { .. } => adv_report::Scaling::Custom,
        };
        (upscaler, scaling)
    }

    pub fn set_upscaler(&mut self, value: Upscaler) {
        let mut m = self.shared.settings.lock().unwrap();
        if m.settings.upscaler != value {
            m.settings.upscaler = value;
            m.dirty = true;
            m.poke();
        }
    }
    pub fn set_view_settings(&mut self, value: ViewSettings) {
        let mut m = self.shared.settings.lock().unwrap();
        if m.settings.placement != value.scaling
            || m.settings.dedither != value.dedither
            || m.settings.profile != value.profile
        {
            m.settings.placement = value.scaling;
            m.settings.dedither = value.dedither;
            m.settings.profile = value.profile;
            m.dirty = true;
            m.poke();
        }
    }
    pub fn update(&mut self, view: (u32, u32), scale: f64) {
        let mut m = self.shared.settings.lock().unwrap();
        if m.settings.view != view || m.settings.scale != scale {
            m.settings.view = view;
            m.settings.scale = scale;
            m.dirty = true;
            m.poke();
        }
    }
    /// Drop free display buffers (memory pressure, background).
    /// One display refresh passed: a held frame may attach now.
    pub fn refreshed(&self) {
        self.shared.refreshes.fetch_add(1, Ordering::SeqCst);
        if self.shared.needs_refresh.load(Ordering::SeqCst) {
            self.shared.settings.lock().unwrap().poke();
        }
    }
    pub fn trim(&mut self) {
        let mut m = self.shared.settings.lock().unwrap();
        m.trim = true;
        m.poke();
    }
    pub(crate) fn poll(&mut self) -> Result<Option<Feedback>, String> {
        let mut q = self.shared.feedback.lock().unwrap();
        let item = q.items.pop_front();
        if q.items.is_empty() {
            q.woken = false;
        }
        item.transpose()
    }
    #[cfg(target_os = "android")]
    pub unsafe fn replace_window(
        &mut self,
        window: Option<std::ptr::NonNull<ndk_sys::ANativeWindow>>,
    ) -> Result<(), String> {
        let compositor = window
            .map(|w| {
                unsafe {
                    adv_display::compositor::android::SurfaceCompositor::new(w, self.caps.clone())
                }
                .map(|c| Box::new(c) as Box<dyn Compositor>)
                .map_err(|e| format!("display surface: {e}"))
            })
            .transpose()?;
        let mut m = self.shared.settings.lock().unwrap();
        m.window = Some(compositor);
        m.poke();
        Ok(())
    }
}
pub struct Startup {
    device: Device,
    queue: Queue,
    presenter: Presenter,
}
impl Startup {
    pub(crate) fn debug_settings(&self) -> Arc<Shared> {
        self.presenter.shared.clone()
    }

    pub(crate) fn set_timings(&mut self, enabled: bool) {
        self.presenter.display.set_timings(enabled);
    }

    pub fn start(self) -> Result<adv_device::gpu::Gpu, String> {
        adv_device::gpu::Gpu::request_with_presenter(
            self.device,
            self.queue,
            Box::new(self.presenter),
        )
        .map_err(|e| format!("display start: {e}"))
    }
}
struct Presenter {
    display: Display,
    shared: Arc<Shared>,
    reported: Option<(u64, u64, bool, bool, bool)>,
    /// Presents the UI has been told of.
    attached: u64,
    /// Refresh count observed at the last `Feedback::Attached` emission.
    last_attached_refresh: u64,
    /// The refresh count at which a pending-frame clock request was last sent.
    pending_refresh: Option<u64>,
    pipeline_cache: Option<(Arc<adv_gpu::pipeline::PipelineCache>, std::path::PathBuf)>,
}
impl Drop for Presenter {
    fn drop(&mut self) {
        if let Some((cache, path)) = self.pipeline_cache.take() {
            save_display_pipeline_cache(&cache, &path);
        }
    }
}
fn display_pipeline_cache_path(cache_dir: &std::path::Path) -> std::path::PathBuf {
    cache_dir.join("display-pipelines.bin")
}
fn load_display_pipeline_cache(
    cache_dir: Option<&std::path::Path>,
) -> (
    Arc<adv_gpu::pipeline::PipelineCache>,
    Option<std::path::PathBuf>,
) {
    let Some(dir) = cache_dir else {
        return (Arc::new(adv_gpu::pipeline::PipelineCache::load(&[])), None);
    };
    let path = display_pipeline_cache_path(dir);
    let bytes = std::fs::read(&path).unwrap_or_default();
    (
        Arc::new(adv_gpu::pipeline::PipelineCache::load(&bytes)),
        Some(path),
    )
}
fn save_display_pipeline_cache(cache: &adv_gpu::pipeline::PipelineCache, path: &std::path::Path) {
    let Ok(bytes) = cache.serialize() else {
        return;
    };
    if bytes.is_empty() {
        return;
    }
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let tmp = dir.join(format!("display-pipelines.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}
pub(crate) fn platform_caps(device: Option<&Device>) -> plan::CompositorCaps {
    plan::CompositorCaps {
        fractional_crops: !cfg!(target_os = "android"),
        scales: true,
        nearest: !cfg!(target_os = "android"),
        rotates: cfg!(target_os = "android"),
        yuv_layers: true,
        solid_color_layers: true,
        damage_hints: true,
        presentable_compressed: device.is_some_and(|d| {
            d.caps()
                .format(adv_gpu::present::COLOR_FORMAT)
                .contains(adv_gpu::FormatCaps::PRESENTABLE_COMPRESSED)
        }),
        tile: device.map_or((0, 0), |d| d.caps().limits.tile),
        warm_buffers: 0,
    }
}
#[allow(dead_code)]
pub(crate) fn open(
    software: bool,
    cache_dir: Option<std::path::PathBuf>,
) -> Result<(Device, Queue), String> {
    Device::open(&adv_gpu::queue::DeviceOptions {
        software,
        label: "session display",
        cache_dir,
        ..Default::default()
    })
    .map_err(|e| e.to_string())
}
#[cfg(any(
    target_os = "android",
    target_os = "macos",
    all(test, feature = "media")
))]
pub(crate) fn open_with<T>(
    software: bool,
    cache_dir: Option<std::path::PathBuf>,
    init: impl FnMut(Device, Queue) -> adv_gpu::Result<Result<T, String>>,
) -> Result<T, String> {
    Device::open_with(
        &adv_gpu::queue::DeviceOptions {
            software,
            label: "session display",
            cache_dir,
            ..Default::default()
        },
        init,
    )
    .map_err(|e| format!("display open: {e}"))?
}
#[allow(dead_code)]
pub(crate) fn channel(
    device: Device,
    queue: Queue,
    compositor: Box<dyn Compositor>,
    view: (u32, u32),
    wake: WakeEvent,
) -> adv_gpu::Result<(Startup, Ui)> {
    channel_with_cache(device, queue, compositor, view, wake, None)
}
pub(crate) fn channel_with_cache(
    device: Device,
    queue: Queue,
    compositor: Box<dyn Compositor>,
    view: (u32, u32),
    wake: WakeEvent,
    cache_dir: Option<&std::path::Path>,
) -> adv_gpu::Result<(Startup, Ui)> {
    let settings = plan::Settings {
        view,
        rotation: plan::Rotation::None,
        placement: plan::Placement::Fit,
        scale: 1.,
        upscaler: Upscaler::Off,
        dedither: false,
        profile: DisplayProfile::Original,
        background: [0.; 3],
        damage_overlay: false,
    };
    #[cfg(target_os = "android")]
    let caps = compositor.caps();
    let (cache, cache_path) = load_display_pipeline_cache(cache_dir);
    let display = Display::with_cache(
        device.clone(),
        compositor,
        settings.clone(),
        Some(cache.clone()),
    )?;
    let shared = Arc::new(Shared {
        #[cfg(target_os = "macos")]
        damage_hud: display.damage_hud(),
        settings: Mutex::new(Mailbox {
            settings,
            dirty: true,
            trim: false,
            window: None,
            wake: None,
        }),
        refreshes: AtomicU64::new(0),
        needs_refresh: AtomicBool::new(false),
        feedback: Mutex::new(FeedbackQueue::default()),
        wake,
    });
    Ok((
        Startup {
            device,
            queue,
            presenter: Presenter {
                display,
                shared: shared.clone(),
                reported: None,
                attached: 0,
                last_attached_refresh: 0,
                pending_refresh: None,
                pipeline_cache: cache_path.map(|path| (cache, path)),
            },
        },
        Ui {
            shared,
            #[cfg(target_os = "android")]
            caps,
        },
    ))
}
#[cfg(any(
    target_os = "macos",
    target_os = "android",
    all(test, feature = "media")
))]
pub(crate) fn headless(
    software: bool,
    view: (u32, u32),
    wake: WakeEvent,
    cache_dir: Option<std::path::PathBuf>,
) -> Result<Startup, String> {
    let pipeline_cache_dir = cache_dir.clone();
    open_with(software, cache_dir, |device, queue| {
        let c = Box::new(adv_display::compositor::HeadlessCompositor::new(
            platform_caps(Some(&device)),
        ));
        Ok(Ok(channel_with_cache(
            device,
            queue,
            c,
            view,
            wake.clone(),
            pipeline_cache_dir.as_deref(),
        )?
        .0))
    })
}
#[cfg(target_vendor = "apple")]
pub(crate) fn apple_channel(
    device: Device,
    queue: Queue,
    root: objc2::rc::Retained<objc2_quartz_core::CALayer>,
    scale: f64,
    view: (u32, u32),
    wake: WakeEvent,
    cache_dir: Option<&std::path::Path>,
) -> Result<(Startup, Ui), String> {
    let c = adv_display::compositor::LayerCompositor::new(
        root,
        scale,
        queue.main_notifier(),
        platform_caps(Some(&device)),
        objc2::MainThreadMarker::new().unwrap(),
    );
    let (startup, mut ui) = channel_with_cache(device, queue, Box::new(c), view, wake, cache_dir)
        .map_err(|e| e.to_string())?;
    ui.update(view, scale);
    Ok((startup, ui))
}
fn format(f: frame::PixelFormat) -> adv_display::stages::ingest::PixelFormat {
    use adv_display::stages::ingest::PixelFormat as P;
    match f {
        frame::PixelFormat::Bgra32 => P::Bgra32,
        frame::PixelFormat::Bgr24 => P::Bgr24,
        frame::PixelFormat::Rgb565 => P::Rgb565,
        frame::PixelFormat::Rgb555 => P::Rgb555,
        frame::PixelFormat::Indexed8 => P::Indexed8,
        frame::PixelFormat::Indexed4 => P::Indexed4,
        frame::PixelFormat::Indexed1 => P::Indexed1,
    }
}
fn map(frame: frame::Frame) -> (display::Frame, Option<frame::Slot>) {
    let (canvas, base, kind, changed, base_video, slot) = match frame.base {
        frame::Base::Gpu {
            image,
            base_video,
            damage: d,
            ready,
        } => {
            let size = match &image {
                SwapImage::Private(i) => i.desc().size,
                SwapImage::Presentable(i) => i.image().desc().size,
            };
            let presentable = matches!(image, SwapImage::Presentable(_));
            let base = match image {
                SwapImage::Private(i) => display::Base::Private(i),
                SwapImage::Presentable(i) => display::Base::Presentable { image: i, ready },
            };
            (
                (size.width, size.height),
                base,
                plan::BaseKind::Gpu { presentable },
                d,
                base_video,
                None,
            )
        }
        frame::Base::Software {
            slot,
            format: f,
            palette,
            damage: d,
        } => {
            let canvas = slot.extent();
            let base = display::Base::Software {
                buffer: slot.buffer().clone(),
                pitch: slot.pitch(),
                extent: canvas,
                format: format(f),
                palette,
            };
            (
                canvas,
                base,
                plan::BaseKind::Software {
                    indexed: matches!(
                        f,
                        frame::PixelFormat::Indexed8
                            | frame::PixelFormat::Indexed4
                            | frame::PixelFormat::Indexed1
                    ),
                },
                d,
                None,
                Some(slot),
            )
        }
    };
    let mut info = plan::FrameInfo {
        serial: frame.serial,
        canvas,
        base: kind,
        damage: changed,
        base_video,
        video: Default::default(),
        cursor_regions: Default::default(),
        windows: frame
            .windows
            .iter()
            .map(|w| plan::WindowGeometry {
                id: w.id,
                at: w.at,
                size: (w.width, w.height),
                changed: false,
            })
            .collect(),
    };
    let windows = frame
        .windows
        .iter()
        .map(|w| adv_display::windows::Window {
            id: w.id,
            size: (w.width, w.height),
            pixels: match &w.pixels {
                frame::WindowPixels::Software(bytes) => {
                    adv_display::windows::WindowPixels::Software(bytes.clone())
                }
                frame::WindowPixels::Gpu(image) => {
                    adv_display::windows::WindowPixels::Gpu(image.clone())
                }
            },
            layered: w.layered,
            version: w.version,
        })
        .collect();
    let video = frame
        .video
        .iter()
        .map(|v| {
            let update = match v.take_picture() {
                frame::VideoUpdate::Changed(i) => Some(i),
                frame::VideoUpdate::Retained => None,
            };
            let g = v.geometry;
            info.video.push(plan::VideoGeometry {
                id: v.id,
                source: g.source,
                rect: g.destination.into(),
                changed: update.is_some(),
                source_uv: Some(g.source_uv),
                background: g.background.map(|(r, c)| (r.into(), c)),
            });
            display::Video {
                id: v.id,
                image: v.picture.image().clone(),
                planes: (v.picture.image().desc().format == adv_gpu::Format::Nv12)
                    .then(|| v.picture.planes().clone()),
                geometry: adv_display::stages::video::Geometry {
                    destination: g.destination.into(),
                    source_uv: g.source_uv,
                    background: g.background.map(|(r, c)| (r.into(), c)),
                    color: v.picture.color(),
                },
                hide_cursor: g.hide_cursor,
                update,
            }
        })
        .collect();
    (
        display::Frame {
            info,
            base,
            video,
            windows,
            published_at: frame.published_at,
            on_read: None,
        },
        slot,
    )
}
impl Presenter {
    fn update(&mut self, queue: &mut Queue) -> Result<(), String> {
        let (settings, window, trim) = {
            let mut m = self.shared.settings.lock().unwrap();
            let settings = std::mem::take(&mut m.dirty).then(|| m.settings.clone());
            (settings, m.window.take(), std::mem::take(&mut m.trim))
        };
        if let Some(window) = window {
            match window {
                Some(c) => self
                    .display
                    .rebuild(c, queue)
                    .map_err(|e| format!("display rebuild: {e}"))?,
                None => self.display.suspend(),
            }
        }
        if let Some(settings) = settings {
            self.display
                .settings(queue, settings)
                .map_err(|e| format!("display settings: {e}"))?;
        }
        if trim {
            self.display.trim();
        }
        Ok(())
    }
    fn feedback(&mut self) {
        let mut batch: [Option<Result<Feedback, String>>; 3] = [None, None, None];
        let mut count = 0usize;
        let presents = self.display.totals().presents;
        let refresh = self.shared.refreshes.load(Ordering::Relaxed);
        let needs_refresh = self.display.needs_refresh();
        let notify_pending = needs_refresh && self.pending_refresh != Some(refresh);
        let mut defer_wake_for_latch = false;
        if presents != self.attached || notify_pending {
            let clock_running =
                !notify_pending && self.attached > 0 && refresh > self.last_attached_refresh;
            self.attached = presents;
            self.last_attached_refresh = refresh;
            self.pending_refresh = needs_refresh.then_some(refresh);
            batch[count] = Some(Ok(Feedback::Attached));
            count += 1;
            defer_wake_for_latch = clock_running;
        } else if !needs_refresh {
            self.pending_refresh = None;
        }
        let publication = self.display.take_publication();
        if let Some(p) = publication {
            defer_wake_for_latch = false;
            let record = self.display.recorder().get(p.presentation).unwrap();
            let totals = self.display.totals();
            let stats = statistics(record, totals, self.display.origin());
            self.reported = Some(stamp(record, totals));
            batch[count] = Some(Ok(Feedback::Presented(Presented {
                serial: p.serial,
                canvas: p.canvas,
                placement: Placement {
                    rectangle: [
                        p.placement.x as f32,
                        p.placement.y as f32,
                        p.placement.w as f32,
                        p.placement.h as f32,
                    ],
                    nearest: p.nearest,
                },
                windows: p
                    .windows
                    .iter()
                    .map(|&(id, r, size)| WindowLayer {
                        id,
                        rectangle: [r.x as f32, r.y as f32, r.w as f32, r.h as f32],
                        size,
                    })
                    .collect(),
                cursor_regions: p
                    .cursor_regions
                    .into_iter()
                    .map(|(r, hide_cursor)| adv_runtime::VideoCursorRegion {
                        rectangle: adv_device::surface::Rect {
                            x: r.x,
                            y: r.y,
                            w: r.w,
                            h: r.h,
                        },
                        hide_cursor,
                    })
                    .collect::<Vec<_>>()
                    .into(),
                elapsed: record.cpu_time,
                at: Instant::now(),
                stats,
            })));
            count += 1;
        }
        if let Some(record) = self.display.recorder().latest() {
            let totals = self.display.totals();
            let stamp = stamp(record, totals);
            if self.reported != Some(stamp) {
                self.reported = Some(stamp);
                batch[count] = Some(Ok(Feedback::Statistics(statistics(
                    record,
                    totals,
                    self.display.origin(),
                ))));
                count += 1;
            }
        }
        if count != 0 {
            self.shared.send_batch_with_wake(
                batch.into_iter().take(count).flatten(),
                !defer_wake_for_latch,
            );
        }
    }
}
fn stamp(
    record: &adv_display::recorder::PresentRecord,
    totals: &adv_display::recorder::Totals,
) -> (u64, u64, bool, bool, bool) {
    (
        totals.presents,
        totals.configurations,
        record.statistics.latched.is_some(),
        record.statistics.shown.is_some(),
        record.stage_times.iter().any(|d| !d.is_zero()),
    )
}
fn statistics(
    r: &adv_display::recorder::PresentRecord,
    t: &adv_display::recorder::Totals,
    origin: Instant,
) -> crate::performance::NativePresentation {
    let s = r.statistics;
    let mut stats = crate::performance::NativePresentation {
        consumed: r.frame.serial,
        uploads: t.software_frames,
        presented: t.presents,
        direct_presentations: t.direct_presents,
        gpu_transfer_bytes: t.software_bytes,
        software_started: t.software_started.map(|at| origin + at),
        configurations: t.configurations,
        max_queue_ns: t.max_queue.as_nanos() as u64,
        upscaled_runs: t.upscaled_runs,
        upscaled_pixels: t.upscaled_pixels,
        display_plan: match s.kind {
            adv_display::recorder::PlanKind::Direct => "direct",
            adv_display::recorder::PlanKind::Merged => "merged",
            adv_display::recorder::PlanKind::Upscaled => "upscaled",
        },
        display_passes: s.passes as u64,
        display_submissions: s.submissions as u64,
        display_latch_ns: s.latched.map(|d| d.saturating_sub(r.at).as_nanos() as u64),
        display_shown_ns: s.shown.map(|d| d.saturating_sub(r.at).as_nanos() as u64),
        max_job_ns: t.max_cpu.as_nanos() as u64,
        ..Default::default()
    };
    for (i, stage) in r.plan.stages.iter().enumerate() {
        let index = match stage {
            plan::Stage::Ingest { .. } | plan::Stage::Dedither { .. } => 0,
            plan::Stage::Video { .. } => 1,
            plan::Stage::Output { .. } => 2,
            plan::Stage::Upscale { .. } => 3,
        };
        stats.display_stage_tiles[index] += s.stages[i].tiles;
        stats.display_stage_pixels[index] += s.stages[i].pixels as u32;
        stats.display_stage_ns[index] += r.stage_times[i].as_nanos() as u64;
    }
    stats
}
impl frame::Presenter for Presenter {
    fn presentable(&self, width: u32, height: u32) -> bool {
        self.display.presentable((width, height))
    }
    fn present(&mut self, queue: &mut Queue, frame: frame::Frame) {
        if let Err(e) = self.update(queue) {
            self.shared.send(Err(e));
            return;
        }
        let (mut frame, slot) = map(frame);
        // The slot returns to the guest once its last reader completes.
        frame.on_read = slot
            .map(|slot| Box::new(move |token| slot.ingested(token)) as Box<dyn FnOnce(_) + Send>);
        let refresh = self.shared.refreshes.load(Ordering::SeqCst);
        self.display.refreshed(refresh);
        if let Err(e) = self.display.present(queue, frame) {
            self.shared
                .send(Err(format!("display present: {}", e.error)));
        }
        let needs = self.display.needs_refresh();
        self.shared.needs_refresh.store(needs, Ordering::SeqCst);
        if needs {
            let latest = self.shared.refreshes.load(Ordering::SeqCst);
            if latest != refresh {
                self.display.refreshed(latest);
                if let Err(e) = self.display.service(queue) {
                    self.shared.send(Err(format!("display service: {e}")));
                }
                self.shared
                    .needs_refresh
                    .store(self.display.needs_refresh(), Ordering::SeqCst);
            }
        }
        self.feedback();
    }
    fn note_pressure(&mut self) {
        self.display.note_pressure();
    }
    fn service(&mut self, queue: &mut Queue, wake: Option<&frame::Waker>) {
        if let Some(wake) = wake {
            let mut m = self.shared.settings.lock().unwrap();
            if m.wake.is_none() {
                m.wake = Some(wake.clone());
                let w = wake.clone();
                self.display.set_waker(Arc::new(move || w.poke()));
            }
        }
        let refresh = self.shared.refreshes.load(Ordering::SeqCst);
        let result = if wake.is_some() {
            self.update(queue)
        } else {
            Ok(())
        }
        .and_then(|()| {
            self.display.refreshed(refresh);
            self.display
                .service(queue)
                .map_err(|e| format!("display service: {e}"))
        });
        if let Err(e) = result {
            self.shared.send(Err(e));
        }
        let needs = self.display.needs_refresh();
        self.shared.needs_refresh.store(needs, Ordering::SeqCst);
        if needs {
            let latest = self.shared.refreshes.load(Ordering::SeqCst);
            if latest != refresh {
                self.display.refreshed(latest);
                if let Err(e) = self.display.service(queue) {
                    self.shared.send(Err(format!("display service: {e}")));
                }
                self.shared
                    .needs_refresh
                    .store(self.display.needs_refresh(), Ordering::SeqCst);
            }
        }
        for reply in wake.map_or_else(Vec::new, |w| w.captures()) {
            self.display.capture(
                queue,
                Box::new(move |result| {
                    let _ = reply.send(
                        result
                            .map(|c| frame::Captured {
                                serial: c.serial,
                                width: c.width,
                                height: c.height,
                                bgra: c.bgra,
                            })
                            .map_err(|e| format!("capture: {e:?}")),
                    );
                }),
            );
        }
        self.feedback();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn shared() -> Arc<Shared> {
        Arc::new(Shared {
            #[cfg(target_os = "macos")]
            damage_hud: Default::default(),
            settings: Mutex::new(Mailbox {
                settings: plan::Settings {
                    view: (640, 480),
                    rotation: plan::Rotation::None,
                    placement: crate::Scaling::Fit,
                    scale: 1.,
                    upscaler: Upscaler::Off,
                    dedither: false,
                    profile: DisplayProfile::Original,
                    background: [0.; 3],
                    damage_overlay: false,
                },
                dirty: true,
                trim: false,
                window: None,
                wake: None,
            }),
            refreshes: AtomicU64::new(0),
            needs_refresh: AtomicBool::new(false),
            feedback: Mutex::new(FeedbackQueue::default()),
            wake: WakeEvent::new().unwrap(),
        })
    }
    fn ui(shared: Arc<Shared>) -> Ui {
        Ui {
            shared,
            #[cfg(target_os = "android")]
            caps: platform_caps(None),
        }
    }
    // spec: REPORT-PLAT-1
    #[test]
    fn report_reads_the_live_display_settings() {
        let shared = shared();
        let mut ui = ui(shared);
        ui.set_upscaler(Upscaler::Cunny);
        ui.set_view_settings(ViewSettings {
            scaling: crate::Scaling::Stretch,
            dedither: true,
            profile: DisplayProfile::Trinitron,
        });
        assert_eq!(
            ui.report_settings(),
            (adv_report::Upscaler::Cunny, adv_report::Scaling::Stretch)
        );
    }

    // spec: HOST-VIEW-1, HOST-VIEW-14
    #[test]
    fn settings_mailbox_reads_the_latest_complete_settings_and_retains_the_filter() {
        let shared = shared();
        let mut ui = ui(shared.clone());
        ui.set_upscaler(Upscaler::Artcnn);
        ui.set_view_settings(ViewSettings {
            scaling: crate::Scaling::Integer,
            dedither: true,
            profile: DisplayProfile::Ccfl,
        });
        for n in 1..=100 {
            ui.update((n * 8, n * 6), 1.);
        }
        let s = shared.settings.lock().unwrap().settings.clone();
        assert_eq!(s.view, (800, 600));
        assert_eq!(s.placement, crate::Scaling::Integer);
        assert_eq!(s.upscaler, Upscaler::Artcnn);
        assert!(s.dedither);
        assert_eq!(s.profile, DisplayProfile::Ccfl);
        let (device, mut queue) = open(false, None).unwrap();
        let (mut startup, _) = channel(
            device,
            queue,
            Box::new(adv_display::compositor::HeadlessCompositor::new(
                platform_caps(None),
            )),
            (640, 480),
            WakeEvent::new().unwrap(),
        )
        .unwrap();
        startup.presenter.shared = shared;
        queue = startup.queue;
        startup.presenter.update(&mut queue).unwrap();
        // Disabling the effects restores direct presentation at native size.
        ui.set_view_settings(ViewSettings {
            scaling: crate::Scaling::Integer,
            ..Default::default()
        });
        startup.presenter.update(&mut queue).unwrap();
        assert!(startup.presenter.display.presentable((640, 480)));
    }
    // spec: HOST-SES-3
    #[test]
    fn feedback_is_bounded_and_preserves_publication_and_geometry() {
        let shared = shared();
        let mut ui = ui(shared.clone());
        let published_at = Instant::now();
        for serial in 1..=140 {
            shared.send(Ok(Feedback::Presented(Presented {
                serial,
                canvas: (320, 240),
                placement: Placement {
                    rectangle: [10., 20., 640., 480.],
                    nearest: true,
                },
                windows: Arc::from([]),
                cursor_regions: Arc::from([adv_runtime::VideoCursorRegion {
                    rectangle: adv_device::surface::Rect {
                        x: 2,
                        y: 3,
                        w: 4,
                        h: 5,
                    },
                    hide_cursor: true,
                }]),
                stats: Default::default(),
                elapsed: Duration::from_micros(42),
                at: published_at,
            })));
        }
        assert!(shared.wake.wait(Some(Duration::ZERO)).unwrap());
        let Feedback::Presented(first) = ui.poll().unwrap().unwrap() else {
            panic!("presented");
        };
        assert_eq!(first.serial, 13);
        assert_eq!(first.canvas, (320, 240));
        assert_eq!(first.placement.rectangle, [10., 20., 640., 480.]);
        assert!(first.cursor_regions[0].hide_cursor);
        let mut last = 0;
        while let Some(Feedback::Presented(f)) = ui.poll().unwrap() {
            last = f.serial;
        }
        assert_eq!(last, 140);
    }
    // spec: HOST-VIEW-3
    #[test]
    fn presenter_maps_every_software_encoding_and_both_swap_kinds() {
        let (device, mut queue) = open(false, None).unwrap();
        for f in [
            frame::PixelFormat::Bgra32,
            frame::PixelFormat::Bgr24,
            frame::PixelFormat::Rgb565,
            frame::PixelFormat::Rgb555,
            frame::PixelFormat::Indexed8,
            frame::PixelFormat::Indexed4,
            frame::PixelFormat::Indexed1,
        ] {
            let slot = frame::Slot::new(&device, 2, 2, 8, f).unwrap();
            let id = slot.buffer().desc().size;
            let (mapped, slot) = map(frame::Frame {
                serial: 5,
                base: frame::Base::Software {
                    slot,
                    format: f,
                    palette: Some(Arc::new([[1, 2, 3, 4]; 256])),
                    damage: frame::Region::whole((2, 2)),
                },
                video: Arc::from([]),
                windows: Arc::from([]),
                published_at: Instant::now(),
            });
            assert_eq!(mapped.info.canvas, (2, 2));
            assert_eq!(mapped.info.serial, 5);
            assert_eq!(mapped.info.damage, frame::Region::whole((2, 2)));
            assert!(slot.is_some());
            let display::Base::Software {
                buffer,
                pitch,
                format: actual,
                palette,
                ..
            } = mapped.base
            else {
                panic!("software")
            };
            assert_eq!(pitch, 8);
            assert_eq!(actual, format(f));
            assert_eq!(buffer.desc().size, id);
            assert_eq!(palette.unwrap()[0], [1, 2, 3, 4]);
        }
        let mut pool = device
            .create_present_pool(&adv_gpu::present::PoolDesc {
                color: None,
                width: 2,
                height: 2,
                format: adv_gpu::present::COLOR_FORMAT,
                count: 1,
                storage: false,
                label: "mapping",
            })
            .unwrap();
        let image = pool.acquire(&mut queue).unwrap().unwrap();
        let private = image.image().clone();
        for image in [SwapImage::Private(private), SwapImage::Presentable(image)] {
            let presentable = matches!(image, SwapImage::Presentable(_));
            let (mapped, slot) = map(frame::Frame {
                serial: 6,
                base: frame::Base::Gpu {
                    base_video: None,
                    image,
                    damage: frame::Region::empty((8, 8)),
                    ready: adv_gpu::Token(7),
                },
                video: Arc::from([]),
                windows: Arc::from([]),
                published_at: Instant::now(),
            });
            assert_eq!(mapped.info.base, plan::BaseKind::Gpu { presentable });
            assert_eq!(mapped.info.canvas, (2, 2));
            assert!(slot.is_none());
            if let display::Base::Presentable { ready, .. } = mapped.base {
                assert_eq!(ready, adv_gpu::Token(7));
            }
        }
    }
    // spec: HOST-VIEW-3, MEDIA-VIDEO-7
    #[cfg(feature = "media")]
    #[test]
    fn presenter_maps_changed_and_retained_video_planes_and_cursor_regions() {
        let gpu = headless(false, (64, 48), WakeEvent::new().unwrap(), None)
            .unwrap()
            .start()
            .unwrap();
        let mut decoder = adv_device::media::Decoder::open_memory(
            include_bytes!("../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg").to_vec(),
        )
        .unwrap();
        let picture = decoder.frame_at(100_000).unwrap().video.unwrap();
        let geometry = frame::VideoGeometry {
            source: (picture.width, picture.height),
            destination: adv_gpu::Rect {
                x: 1,
                y: 2,
                w: 20,
                h: 10,
            },
            source_uv: [0.1, 0.2, 0.8, 0.9],
            background: None,
            clip: adv_gpu::Rect {
                x: 2,
                y: 3,
                w: 4,
                h: 5,
            },
            hide_cursor: true,
        };
        let video: Arc<[frame::VideoPlane]> = Arc::from([frame::VideoPlane {
            id: 12,
            geometry,
            picture: picture.picture.unwrap(),
        }]);
        for changed in [true, false] {
            let slot =
                frame::Slot::new(gpu.device(), 64, 48, 256, frame::PixelFormat::Bgra32).unwrap();
            let (mapped, _) = map(frame::Frame {
                serial: 8,
                base: frame::Base::Software {
                    slot,
                    format: frame::PixelFormat::Bgra32,
                    palette: None,
                    damage: frame::Region::empty((8, 8)),
                },
                video: Arc::clone(&video),
                windows: Arc::from([]),
                published_at: Instant::now(),
            });
            assert_eq!(mapped.info.video[0].changed, changed);
            assert_eq!(mapped.video[0].update.is_some(), changed);
            assert_eq!(mapped.video[0].geometry.source_uv, geometry.source_uv);
            assert_eq!(
                mapped.video[0].geometry.destination,
                geometry.destination.into()
            );
            assert_eq!(mapped.info.video[0].rect, geometry.destination.into());
            assert_eq!(mapped.info.video[0].source_uv, Some(geometry.source_uv));
            assert_eq!(mapped.info.video[0].background, None);
            assert!(mapped.video[0].hide_cursor);
        }
    }
    // spec: AND-APP-10
    #[test]
    fn owner_services_settings_and_window_pokes_without_a_guest_frame() {
        use adv_display::compositor::*;
        struct Probe {
            inner: HeadlessCompositor,
            send: std::sync::mpsc::Sender<&'static str>,
        }
        impl Compositor for Probe {
            fn caps(&self) -> plan::CompositorCaps {
                self.inner.caps()
            }
            fn set_scale(&mut self, scale: f64) {
                if scale == 2. {
                    self.send.send("scale").unwrap();
                }
            }
            fn detach(&mut self) -> Option<adv_gpu::queue::Fence> {
                self.send.send("detached").unwrap();
                self.inner.detach()
            }
            fn present(
                &mut self,
                l: &plan::Layers,
                d: &plan::Tiles,
                i: &mut [AcquiredImage],
                s: u64,
                a: Instant,
            ) -> Result<(), Error> {
                self.inner.present(l, d, i, s, a)
            }
            fn drain(&mut self, p: &mut Vec<Presented>, r: &mut Vec<Released>) {
                self.inner.drain(p, r);
            }
        }
        let (send, received) = std::sync::mpsc::channel();
        let make = || {
            Box::new(Probe {
                inner: HeadlessCompositor::new(platform_caps(None)),
                send: send.clone(),
            }) as Box<dyn Compositor>
        };
        let (device, queue) = open(false, None).unwrap();
        let (startup, mut ui) =
            channel(device, queue, make(), (64, 48), WakeEvent::new().unwrap()).unwrap();
        let gpu = startup.start().unwrap();
        ui.update((128, 96), 2.);
        assert_eq!(
            received.recv_timeout(Duration::from_secs(10)).unwrap(),
            "scale"
        );
        {
            let mut m = ui.shared.settings.lock().unwrap();
            m.window = Some(None);
            m.poke();
        }
        assert_eq!(
            received.recv_timeout(Duration::from_secs(10)).unwrap(),
            "detached"
        );
        {
            let mut m = ui.shared.settings.lock().unwrap();
            m.window = Some(Some(make()));
            m.poke();
        }
        assert_eq!(
            received.recv_timeout(Duration::from_secs(10)).unwrap(),
            "scale"
        );
        drop(gpu);
    }

    // spec: HOST-SES-2 HOST-SES-10
    #[test]
    fn feedback_coalesces_attached_and_statistics_with_one_wakeup() {
        let shared = shared();
        let mut ui = ui(shared.clone());
        let stats1 = crate::performance::NativePresentation {
            consumed: 1,
            ..Default::default()
        };
        let stats2 = crate::performance::NativePresentation {
            consumed: 2,
            ..Default::default()
        };

        // First batch wakes the UI once.
        shared.send_batch([Ok(Feedback::Attached), Ok(Feedback::Statistics(stats1))]);
        assert!(shared.wake.wait(Some(Duration::ZERO)).unwrap());
        // Second batch while feedback is still queued must coalesce duplicate
        // Attached and supersede Statistics without issuing an extra wake.
        shared.send_batch([Ok(Feedback::Attached), Ok(Feedback::Statistics(stats2))]);
        assert!(!shared.wake.wait(Some(Duration::ZERO)).unwrap());

        assert!(matches!(ui.poll().unwrap(), Some(Feedback::Attached)));
        match ui.poll().unwrap() {
            Some(Feedback::Statistics(s)) => assert_eq!(s.consumed, 2),
            _ => panic!("expected coalesced statistics"),
        }
        assert!(ui.poll().unwrap().is_none());

        // Presented supersedes trailing Statistics when queued together.
        shared.send_batch([Ok(Feedback::Statistics(stats2))]);
        assert!(shared.wake.wait(Some(Duration::ZERO)).unwrap());
        let stats3 = crate::performance::NativePresentation {
            consumed: 3,
            ..Default::default()
        };
        shared.send_batch([Ok(Feedback::Presented(Presented {
            serial: 3,
            canvas: (320, 240),
            placement: Placement {
                rectangle: [0., 0., 320., 240.],
                nearest: false,
            },
            windows: Arc::from([]),
            cursor_regions: Arc::from([]),
            elapsed: Duration::from_micros(10),
            at: Instant::now(),
            stats: stats3,
        }))]);
        match ui.poll().unwrap() {
            Some(Feedback::Presented(p)) => {
                assert_eq!(p.serial, 3);
                assert_eq!(p.stats.consumed, 3);
            }
            _ => panic!("expected Presented superseding trailing Statistics"),
        }
        assert!(ui.poll().unwrap().is_none());

        // Deferred Attached queues without waking, then Presented wakes once for both.
        shared.send_batch_with_wake(
            [Ok(Feedback::Attached), Ok(Feedback::Statistics(stats1))],
            false,
        );
        assert!(!shared.wake.wait(Some(Duration::ZERO)).unwrap());
        shared.send_batch_with_wake(
            [Ok(Feedback::Presented(Presented {
                serial: 4,
                canvas: (320, 240),
                placement: Placement {
                    rectangle: [0., 0., 320., 240.],
                    nearest: false,
                },
                windows: Arc::from([]),
                cursor_regions: Arc::from([]),
                elapsed: Duration::from_micros(10),
                at: Instant::now(),
                stats: stats2,
            }))],
            true,
        );
        assert!(shared.wake.wait(Some(Duration::ZERO)).unwrap());
        assert!(matches!(ui.poll().unwrap(), Some(Feedback::Attached)));
        assert!(matches!(
            ui.poll().unwrap(),
            Some(Feedback::Presented(p)) if p.serial == 4
        ));
        assert!(ui.poll().unwrap().is_none());
    }

    // spec: HOST-SES-2 HOST-SES-10
    #[test]
    fn presenter_requests_frame_clock_when_deferred_frame_resumes_visibility() {
        let (device, queue) = open(false, None).unwrap();
        let wake = WakeEvent::new().unwrap();
        let (mut startup, mut ui) = channel_with_cache(
            device.clone(),
            queue,
            Box::new(adv_display::compositor::HeadlessCompositor::new(
                platform_caps(Some(&device)),
            )),
            (640, 480),
            wake.clone(),
            None,
        )
        .unwrap();
        let image = device
            .create_image(&adv_gpu::resource::ImageDesc {
                dimension: adv_gpu::resource::Dimension::D2,
                size: adv_gpu::Extent {
                    width: 64,
                    height: 64,
                    depth_or_layers: 1,
                },
                format: adv_gpu::Format::Bgra8Unorm,
                mips: 1,
                samples: 1,
                usage: adv_gpu::resource::Usage::COLOR | adv_gpu::resource::Usage::SAMPLED,
                view_formats: &[],
                label: "test swap",
            })
            .unwrap();
        let make_frame = |serial| frame::Frame {
            serial,
            base: frame::Base::Gpu {
                base_video: None,
                image: SwapImage::Private(image.clone()),
                damage: adv_device::frame::Region::whole((64, 64)),
                ready: adv_gpu::Token(0),
            },
            video: Arc::from([]),
            windows: Arc::from([]),
            published_at: Instant::now(),
        };
        let drain_attached = |ui: &mut Ui| {
            let mut count = 0usize;
            while let Some(item) = ui.poll().unwrap() {
                if matches!(item, Feedback::Attached) {
                    count += 1;
                }
            }
            count
        };

        ui.refreshed();
        frame::Presenter::present(&mut startup.presenter, &mut startup.queue, make_frame(1));
        assert_eq!(drain_attached(&mut ui), 1);

        // Occlude the view while another frame arrives on the same refresh.
        ui.update((0, 0), 1.0);
        frame::Presenter::present(&mut startup.presenter, &mut startup.queue, make_frame(2));
        assert_eq!(drain_attached(&mut ui), 0);

        // Restoring visibility without an intervening refresh must still emit
        // Feedback::Attached once so the paused display link restarts.
        ui.update((640, 480), 1.0);
        frame::Presenter::present(&mut startup.presenter, &mut startup.queue, make_frame(3));
        assert_eq!(drain_attached(&mut ui), 1);

        // Extra frames on the same refresh do not emit duplicate Attached wakes.
        frame::Presenter::present(&mut startup.presenter, &mut startup.queue, make_frame(4));
        assert_eq!(drain_attached(&mut ui), 0);

        // Once the woken display link ticks, the deferred frame attaches.
        ui.refreshed();
        frame::Presenter::service(&mut startup.presenter, &mut startup.queue, None);
        assert_eq!(drain_attached(&mut ui), 1);
        assert_eq!(startup.presenter.display.totals().presents, 2);
    }

    // spec: HOST-VIEW-9
    #[test]
    fn display_pipeline_cache_respects_device_support_across_sessions() {
        let dir =
            std::env::temp_dir().join(format!("adv-shell-display-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_file = display_pipeline_cache_path(&dir);
        assert!(!cache_file.try_exists().unwrap());
        for _ in 0..2 {
            let (device, queue) = open(false, Some(dir.clone())).unwrap();
            let persists = device
                .caps()
                .features
                .contains(adv_gpu::Features::PIPELINE_CACHE);
            let compositor =
                adv_display::compositor::HeadlessCompositor::new(platform_caps(Some(&device)));
            let (startup, _ui) = channel_with_cache(
                device,
                queue,
                Box::new(compositor),
                (640, 480),
                WakeEvent::new().unwrap(),
                Some(&dir),
            )
            .unwrap();
            drop(startup);
            assert_eq!(cache_file.try_exists().unwrap(), persists);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
