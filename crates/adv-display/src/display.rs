//! One queue owns planning, target passes, presentation and its flight recorder.
#[cfg(target_os = "macos")]
pub use crate::damage::DamageHud;
use crate::{
    Rect,
    compositor::*,
    plan::*,
    recorder::{self, PlanKind, PresentRecord, StageStats, Statistics, Totals},
    stages::{ingest, output, upscale, video},
    windows::{self, Window},
};
use adv_gpu::{
    Device, Format, Image, ImageView, PresentImage, PresentPool, Queue, RenderPipeline, Ring,
    Sampler, Span, Token, pipeline::PipelineCache,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

pub enum Base {
    Presentable {
        image: PresentImage,
        ready: Token,
    },
    /// A private swap image: the guest writes the other one of its pair
    /// next, so a frame waiting unencoded keeps its content.
    Private(Image),
    Software {
        buffer: adv_gpu::Buffer,
        pitch: u32,
        extent: (u32, u32),
        format: ingest::PixelFormat,
        palette: Option<std::sync::Arc<[[u8; 4]; 256]>>,
    },
    Retained {
        image: Image,
        canvas: (u32, u32),
        rotation: Rotation,
        target: Option<Target>,
    },
}
impl Base {
    fn source(&self) -> output::Source<'_> {
        match self {
            Self::Presentable { image, .. } => output::Source::Image(image.image().view()),
            Self::Private(i) => output::Source::Image(i.view()),
            Self::Retained {
                image,
                canvas,
                rotation,
                ..
            } => output::Source::Retained {
                view: image.view(),
                canvas: *canvas,
                rotation: *rotation,
            },
            Self::Software {
                buffer,
                pitch,
                extent,
                format,
                palette,
            } => output::Source::Software(ingest::Source {
                buffer,
                pitch: *pitch,
                extent: *extent,
                format: *format,
                palette: palette.as_deref(),
            }),
        }
    }
}
pub struct Video {
    pub id: u64,
    pub image: Image,
    pub planes: Option<[ImageView; 2]>,
    pub geometry: video::Geometry,
    pub hide_cursor: bool,
    pub update: Option<PresentImage>,
}
impl Video {
    fn retained(&self) -> Self {
        Self {
            id: self.id,
            image: self.image.clone(),
            planes: self.planes.clone(),
            geometry: self.geometry,
            hide_cursor: self.hide_cursor,
            update: None,
        }
    }
}
pub struct Frame {
    pub info: FrameInfo,
    pub base: Base,
    pub video: Vec<Video>,
    /// The pixels of `info.windows`, in its order.
    pub windows: Vec<Window>,
    pub published_at: Instant,
    /// Called with the token after which every stage that read the base has
    /// completed; dropped uncalled when nothing read it, as when a newer frame
    /// replaced this one before it was encoded.
    pub on_read: Option<Box<dyn FnOnce(Token) + Send>>,
}
impl Frame {
    /// Take over a replaced, never encoded frame: its damage, and the new
    /// pictures of videos this frame still shows without a new one.
    fn inherit(&mut self, older: Frame) {
        self.info.damage.union(&older.info.damage);
        for old in older.video {
            let Some(image) = old.update else { continue };
            if let Some(i) = self
                .video
                .iter()
                .position(|v| v.id == old.id && v.update.is_none())
            {
                self.video[i].update = Some(image);
                if let Some(g) = self.info.video.iter_mut().find(|g| g.id == old.id) {
                    g.changed = true;
                }
            }
        }
    }
}
#[derive(Debug)]
pub enum Error {
    Gpu(adv_gpu::Error),
    Compositor(crate::compositor::Error),
}
impl From<adv_gpu::Error> for Error {
    fn from(e: adv_gpu::Error) -> Self {
        Self::Gpu(e)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gpu(e) => e.fmt(f),
            Self::Compositor(e) => e.fmt(f),
        }
    }
}
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    pub token: Token,
}
pub struct Publication {
    pub presentation: u64,
    pub serial: u64,
    pub published_at: Instant,
    pub canvas: (u32, u32),
    pub placement: Rect,
    pub nearest: bool,
    pub cursor_regions: Vec<(Rect, bool)>,
    /// Each window layer's place in the view and its size in window pixels.
    pub windows: Vec<(u32, Rect, (u32, u32))>,
}
struct Pending {
    record: PresentRecord,
    images: Vec<AcquiredImage>,
    video: Vec<Video>,
    /// A resample of the last output, not a new damage baseline.
    retained: bool,
    original: Option<RetainedSource>,
    /// The last submission that reads the frame's base, or `Token(0)`.
    read: Token,
}
struct Converted {
    pool: adv_gpu::present::PoolWeak,
    pipeline: RenderPipeline,
}
struct Timing {
    token: Token,
    buffer: adv_gpu::Buffer,
    stages: Vec<usize>,
}
struct Pipelines {
    ingest: RenderPipeline,
    output: RenderPipeline,
    software: RenderPipeline,
    dedither: Option<RenderPipeline>,
    profile: Option<RenderPipeline>,
    video: RenderPipeline,
    software_video: RenderPipeline,
    sampler: Sampler,
}
impl Upscaled {
    /// With the check of its half forms when it runs them.
    fn new(
        device: &Device,
        choice: Upscaler,
        canvas: (u32, u32),
        half: bool,
        cache: Option<&PipelineCache>,
    ) -> adv_gpu::Result<(Self, Option<upscale::Check>)> {
        let model = upscale::model(device, choice, half);
        let check = if half {
            upscale::Check::new_with_cache(device, model, cache)?
        } else {
            None
        };
        let upscaling =
            upscale::Upscaling::with_precision_and_cache(device, model, canvas, half, cache)?;
        let upscaled = Self {
            choice,
            upscaling,
            dedithered_from: None,
            pipelines: Pipelines::new(device, upscale::INPUT, cache)?,
        };
        Ok((upscaled, check))
    }
}
impl Pipelines {
    fn new(
        device: &Device,
        format: Format,
        cache: Option<&PipelineCache>,
    ) -> adv_gpu::Result<Self> {
        let (video, sampler) = video::resources_with_cache(device, format, cache)?;
        let software_video = video::software_resources_with_cache(device, format, cache)?.0;
        let ingest = ingest::pipeline_with_cache(device, format, cache)?;
        let output = output::pipeline_with_cache(device, format, false, cache)?;
        let software = output::pipeline_with_cache(device, format, true, cache)?;
        #[cfg(target_os = "android")]
        if device
            .caps()
            .format(Format::Nv21)
            .contains(adv_gpu::FormatCaps::PRESENTABLE)
        {
            for color in [
                adv_gpu::present::YuvColor::Bt601Limited,
                adv_gpu::present::YuvColor::Bt709Limited,
            ] {
                if let Ok(check_pool) = device.create_present_pool(&adv_gpu::present::PoolDesc {
                    color: Some(color),
                    width: 2,
                    height: 2,
                    format: Format::Nv21,
                    count: 1,
                    storage: false,
                    label: "video pipeline check",
                }) {
                    let _ =
                        video::converted_resources_with_cache(device, format, &check_pool, cache);
                    let _ = video::converted_software_resources_with_cache(
                        device,
                        format,
                        &check_pool,
                        cache,
                    );
                }
            }
        }
        Ok(Self {
            software_video,
            ingest,
            output,
            software,
            dedither: None,
            profile: None,
            video,
            sampler,
        })
    }
}
/// A model build: its choice, canvas and precision, the result once sent, then
/// its half-precision check until the GPU ran it. A failed single-precision
/// build stays here, so the view stays unscaled instead of retrying.
struct Building {
    key: (Upscaler, (u32, u32)),
    half: bool,
    result: std::sync::mpsc::Receiver<adv_gpu::Result<(Upscaled, Option<upscale::Check>)>>,
    checking: Option<(Upscaled, upscale::Check, Token)>,
    failed: bool,
    /// True when the requested choice/canvas changed (or turned off) while this
    /// build thread was still in flight; its result is discarded on arrival.
    cancelled: bool,
}
#[cfg(test)]
type UpscaleBuildResult = adv_gpu::Result<(Upscaled, Option<upscale::Check>)>;
#[cfg(test)]
type UpscaleSpawner = Box<
    dyn FnMut(
        Device,
        (Upscaler, (u32, u32)),
        bool,
        Option<Wake>,
    ) -> std::io::Result<std::sync::mpsc::Receiver<UpscaleBuildResult>>,
>;
/// The selected model at one canvas size; the output pass reads the doubled
/// image it keeps complete.
struct Upscaled {
    choice: Upscaler,
    upscaling: upscale::Upscaling,
    /// Original canvas backing the latest de-dithered model input.
    dedithered_from: Option<u64>,
    /// Composition into the model's half-precision input.
    pipelines: Pipelines,
}
#[derive(Clone)]
struct RetainedSource {
    image: Image,
    canvas: (u32, u32),
    target: Option<Target>,
}
/// Timestamped passes per frame: every stage (including TBDR clusters), plus
/// the upscaler's compute.
const TIMED_PASSES: u32 = 16;
pub struct Display {
    device: Device,
    compositor: Option<Box<dyn Compositor>>,
    /// Every attached image with the serial that attached it, until the
    /// compositor releases it. Declared after the compositor, which detaches
    /// before these drop.
    screen: Vec<(u64, AcquiredImage)>,
    overlay: Option<crate::damage::Damage>,
    #[cfg(target_os = "macos")]
    damage_hud: DamageHud,
    caps: CompositorCaps,
    settings: Settings,
    pools: PoolState,
    allocations: HashMap<PoolId, PresentPool>,
    pool_ids: HashMap<usize, PoolId>,
    pipeline_cache: Option<Arc<PipelineCache>>,
    pipelines: Pipelines,
    /// Keyed by decoder pool, software base and target format.
    converted: HashMap<(usize, bool, Format), Converted>,
    upscaled: Option<Upscaled>,
    /// The model being built off the owner thread, for this choice and canvas.
    building: Option<Building>,
    /// Latest requested `(choice, canvas)` coalesced while another build thread
    /// is still in flight; at most one `adv-upscale-build` thread runs at once.
    pending_upscale: Option<(Upscaler, (u32, u32))>,
    #[cfg(test)]
    upscale_spawner: Option<UpscaleSpawner>,
    /// Models whose half forms this device computes wrongly; they build in
    /// Whether a check found this device computes half precision wrongly;
    /// every model then builds in single precision.
    single: bool,
    /// Each video's current decoder image while it is not attached.
    leases: HashMap<u64, PresentImage>,
    windows: windows::Windows,
    ring: Ring,
    spans: Vec<Span>,
    recorder: recorder::Recorder,
    totals: Totals,
    origin: Instant,
    wake: Option<Wake>,
    unlatched: VecDeque<u64>,
    /// The display refreshes counted so far, once a frame clock reports them,
    /// and the counts at the last encode and attach: one each per refresh.
    refresh: Option<u64>,
    encoded_refresh: u64,
    attached_refresh: u64,
    held: Option<Pending>,
    /// A guest frame waiting, unencoded, for its refresh; a newer frame
    /// replaces it.
    deferred: Option<Frame>,
    video: Vec<Video>,
    publication: Option<Publication>,
    queries: Option<adv_gpu::queue::QuerySet>,
    timing_enabled: bool,
    timings: VecDeque<Timing>,
    readbacks: Vec<adv_gpu::Buffer>,
    /// Unfiltered canvas for redraws and capture. Effects retain their input;
    /// other paths snapshot on the first static redraw.
    retained: Option<RetainedSource>,
    invalid: bool,
}
impl Display {
    pub fn new(
        device: Device,
        compositor: Box<dyn Compositor>,
        settings: Settings,
    ) -> adv_gpu::Result<Self> {
        Self::with_cache(device, compositor, settings, None)
    }

    pub fn with_cache(
        device: Device,
        compositor: Box<dyn Compositor>,
        settings: Settings,
        pipeline_cache: Option<Arc<PipelineCache>>,
    ) -> adv_gpu::Result<Self> {
        let ring = device.ring(4 << 20)?;
        let pipelines = Pipelines::new(
            &device,
            adv_gpu::present::COLOR_FORMAT,
            pipeline_cache.as_deref(),
        )?;
        let mut this = Self {
            caps: compositor.caps(),
            compositor: Some(compositor),
            screen: vec![],
            overlay: None,
            #[cfg(target_os = "macos")]
            damage_hud: DamageHud::default(),
            device,
            settings,
            pools: Default::default(),
            allocations: HashMap::new(),
            pool_ids: HashMap::new(),
            pipeline_cache,
            pipelines,
            converted: HashMap::new(),
            upscaled: None,
            building: None,
            pending_upscale: None,
            #[cfg(test)]
            upscale_spawner: None,
            single: false,
            leases: HashMap::new(),
            windows: Default::default(),
            ring,
            spans: vec![],
            recorder: recorder::Recorder::present_history(),
            totals: Totals::default(),
            origin: Instant::now(),
            wake: None,
            unlatched: VecDeque::with_capacity(2),
            refresh: None,
            encoded_refresh: 0,
            attached_refresh: 0,
            held: None,
            deferred: None,
            video: vec![],
            publication: None,
            queries: None,
            timing_enabled: false,
            timings: VecDeque::new(),
            readbacks: vec![],
            retained: None,
            invalid: true,
        };
        this.configure();
        Ok(this)
    }
    /// Enable or disable per-pass GPU timestamp queries outside damage-overlay mode.
    pub fn set_timings(&mut self, enabled: bool) {
        self.timing_enabled = enabled;
    }
    fn timing_active(&self) -> bool {
        self.settings.damage_overlay || self.timing_enabled
    }
    fn ensure_queries(&mut self) -> adv_gpu::Result<Option<&adv_gpu::queue::QuerySet>> {
        if !self.timing_active() {
            return Ok(None);
        }
        if self.queries.is_none()
            && self
                .device
                .caps()
                .features
                .contains(adv_gpu::Features::TIMESTAMPS)
        {
            match self
                .device
                .create_query_set(adv_gpu::queue::QueryKind::Timestamp, TIMED_PASSES * 2)
            {
                Ok(queries) => self.queries = Some(queries),
                Err(error @ adv_gpu::Error::OutOfMemory(_)) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(self.queries.as_ref())
    }
    fn configure(&mut self) {
        self.totals.configurations += 1;
        if let Some(c) = &mut self.compositor {
            c.set_scale(self.settings.scale);
        }
    }
    pub fn set_waker(&mut self, wake: Wake) {
        if let Some(c) = &mut self.compositor {
            c.set_waker(wake.clone());
        }
        self.wake = Some(wake);
    }
    pub fn origin(&self) -> Instant {
        self.origin
    }
    pub fn recorder(&self) -> &recorder::Recorder {
        &self.recorder
    }
    pub fn totals(&self) -> &Totals {
        &self.totals
    }
    pub fn ledger(&self) -> &PoolState {
        &self.pools
    }
    /// Whether the selected model is installed, taking a finished build.
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn upscaler_ready(&mut self, queue: &mut Queue) -> bool {
        self.install(queue).unwrap() || self.upscaled.is_some()
    }
    /// Service until the upscaler is installed and has drawn the shown frame.
    /// `upscaler_ready` alone installs it without drawing.
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn service_upscaler(&mut self, queue: &mut Queue) {
        while self.upscaled.is_none() || self.deferred.is_some() {
            self.service(queue).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn inject_failed_build(&mut self, choice: Upscaler, canvas: (u32, u32), half: bool) {
        let (send, result) = std::sync::mpsc::sync_channel(1);
        send.send(Err(adv_gpu::Error::Compile(
            "blocked after driver crash: upscale:f16".into(),
        )))
        .unwrap();
        self.building = Some(Building {
            key: (choice, canvas),
            half,
            result,
            checking: None,
            failed: false,
            cancelled: false,
        });
    }
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn single_precision_forced(&self) -> bool {
        self.single
    }
    /// The base image the compositor shows last.
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn shown_base(&self) -> Image {
        shown(&self.screen, LayerId::Base).unwrap().image().clone()
    }
    /// The upscaler's whole output, resampled 1:1 into a readable image.
    #[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
    pub(crate) fn upscaled_copy(&mut self, queue: &mut Queue) -> Image {
        use adv_gpu::{encode, resource};
        let u = self.upscaled.as_ref().expect("upscaler");
        let size = u.upscaling.output().desc().size;
        let whole = Rect {
            x: 0,
            y: 0,
            w: size.width,
            h: size.height,
        };
        let target = self
            .device
            .create_image(&resource::ImageDesc {
                dimension: resource::Dimension::D2,
                size,
                format: adv_gpu::present::COLOR_FORMAT,
                mips: 1,
                samples: 1,
                usage: resource::Usage::COLOR | resource::Usage::COPY_SRC,
                view_formats: &[],
                label: "upscaled copy",
            })
            .unwrap();
        let mut encoder = queue.encoder("upscaled copy");
        let mut pass = encoder.render_pass(&adv_gpu::RenderPassDesc {
            colors: [encode::ColorAttachment {
                view: target.view(),
                load: encode::Load::Clear([0.; 4]),
                store: encode::Store::Store,
                resolve: None,
            }]
            .into_iter()
            .collect(),
            depth_stencil: None,
            area: adv_gpu::Rect {
                x: 0,
                y: 0,
                w: size.width,
                h: size.height,
            },
            timestamps: None,
            label: "upscaled copy",
        });
        let spans = output::encode(
            &mut pass,
            output::Source::Image(u.upscaling.output().view()),
            size,
            Transform {
                rotation: Rotation::None,
                dst: whole,
            },
            Scale::Integer { x: 1, y: 1 },
            &Tiles {
                size: (16, 16),
                rects: vec![whole],
            },
            (&self.pipelines.output, &mut self.ring),
        )
        .unwrap();
        drop(pass);
        for span in spans {
            encoder.retain(span);
        }
        let token = queue.submit(encoder).unwrap();
        assert!(queue.wait(token, Duration::from_secs(10)).unwrap());
        target
    }
    pub fn take_publication(&mut self) -> Option<Publication> {
        self.publication.take()
    }
    #[cfg(target_os = "macos")]
    pub fn damage_hud(&self) -> DamageHud {
        self.damage_hud.clone()
    }

    pub fn settings(&mut self, queue: &mut Queue, settings: Settings) -> Result<(), Error> {
        if self.settings == settings {
            return Ok(());
        }
        let redraw = self.settings.view != settings.view
            || self.settings.rotation != settings.rotation
            || self.settings.placement != settings.placement
            || self.settings.upscaler != settings.upscaler
            || self.settings.profile != settings.profile
            || self.settings.dedither != settings.dedither
            || self.settings.background != settings.background;
        if let Some(c) = &mut self.compositor
            && self.settings.scale != settings.scale
        {
            c.set_scale(settings.scale);
        }
        self.settings = settings;
        if redraw {
            self.pools.invalidate();
            self.invalid = true;
        }
        let frame = if redraw { self.redraw_frame() } else { None };
        if self.settings.upscaler == Upscaler::Off {
            self.cancel_upscaler();
        }
        if let Some(frame) = frame {
            self.present(queue, frame).map_err(|e| e.error)?;
        }
        Ok(())
    }
    /// The newest content again, in full: a waiting frame, else the shown one.
    fn redraw_frame(&mut self) -> Option<Frame> {
        if let Some(mut frame) = self.deferred.take() {
            frame.info.damage = Region::whole(frame.info.canvas);
            return Some(frame);
        }
        let (record, image, video, original) = if let Some(held) = &self.held {
            let base = held.images.iter().find(|i| i.layer == LayerId::Base);
            (
                &held.record,
                base.map(|i| &i.image),
                &held.video,
                &held.original,
            )
        } else {
            (self.recorder.latest()?, None, &self.video, &self.retained)
        };
        let canvas = record.frame.canvas;
        let (source_image, source_rotation) = if let Some(retained) = original {
            (retained.image.clone(), Rotation::None)
        } else if record
            .plan
            .stages
            .iter()
            .any(|s| matches!(s, Stage::Upscale { .. }))
            && let Some(u) = self
                .upscaled
                .as_ref()
                .filter(|u| u.upscaling.size() == canvas)
        {
            (u.upscaling.newest_input().clone(), Rotation::None)
        } else {
            let image = image
                .or_else(|| shown(&self.screen, LayerId::Base))
                .unwrap();
            (image.image().clone(), buffer_rotation(record))
        };
        let mut info = record.frame.clone();
        info.base = BaseKind::Gpu { presentable: false };
        info.damage = Region::whole(info.canvas);
        Some(Frame {
            info,
            base: Base::Retained {
                image: source_image,
                canvas,
                rotation: source_rotation,
                target: original.as_ref().and_then(|r| r.target),
            },
            video: video.iter().map(Video::retained).collect(),
            windows: self.windows.current.clone(),
            published_at: self.origin + record.published_at,
            on_read: None,
        })
    }
    pub fn presentable(&self, canvas: (u32, u32)) -> bool {
        let info = FrameInfo {
            serial: 0,
            canvas,
            base: BaseKind::Gpu { presentable: true },
            damage: Region::empty(canvas),
            base_video: None,
            video: Default::default(),
            cursor_regions: Default::default(),
            windows: Default::default(),
        };
        matches!(
            plan(&info, &self.settings, &self.caps, &self.pools).swap_role,
            SwapRole::Presentable { .. }
        )
    }
    pub fn suspend(&mut self) {
        let Some(mut compositor) = self.compositor.take() else {
            return;
        };
        let fence = compositor.detach();
        drop(compositor);
        // The latest present's images stay leased for the next compositor;
        // everything else is free once the detach fence signals.
        let latest = self
            .recorder
            .latest()
            .map(|r| (r.statistics.presents, &r.plan.layers));
        let current: Vec<_> = self
            .screen
            .iter()
            .filter(|(_, a)| match (a.layer, latest) {
                (LayerId::Base, Some(_)) => true,
                (LayerId::Host(HostLayer::Damage), Some((_, layers))) => {
                    layers.host.contains(&HostLayer::Damage)
                }
                (LayerId::Video(id), Some((_, layers))) => {
                    layers.video.iter().any(|(v, _)| *v == id)
                }
                (LayerId::Window(id), Some((_, layers))) => {
                    layers.windows.iter().any(|(w, _)| *w == id)
                }
                _ => false,
            })
            .map(|(serial, a)| (a.layer, *serial))
            .fold(
                Vec::<(LayerId, u64)>::new(),
                |mut newest, (layer, serial)| {
                    match newest.iter_mut().find(|(l, _)| *l == layer) {
                        Some(n) => n.1 = n.1.max(serial),
                        None => newest.push((layer, serial)),
                    }
                    newest
                },
            );
        for (serial, mut acquired) in std::mem::take(&mut self.screen) {
            let fence = fence
                .as_ref()
                .map(adv_gpu::queue::Fence::duplicate)
                .transpose()
                .expect("detach fence duplication");
            if current.contains(&(acquired.layer, serial)) {
                acquired
                    .image
                    .detached(fence)
                    .expect("detach fence duplication");
                self.screen.push((serial, acquired));
            } else {
                self.retire(acquired, fence)
                    .expect("detach fence duplication");
            }
        }
        self.unlatched.clear();
        self.recorder
            .record(recorder::Event::Lifecycle("surface detached".into()));
        self.trim();
    }
    /// Under memory pressure or in the background, each pool keeps one free
    /// buffer; the next present redraws in full.
    pub fn trim(&mut self) {
        self.pools.trim_to_one();
        for pool in self.allocations.values_mut() {
            pool.trim(1);
        }
        self.recorder
            .record(recorder::Event::Lifecycle("pools trimmed".into()));
    }
    pub fn rebuild(
        &mut self,
        compositor: Box<dyn Compositor>,
        queue: &mut Queue,
    ) -> Result<(), Error> {
        self.suspend();
        self.caps = compositor.caps();
        self.compositor = Some(compositor);
        self.configure();
        let compositor = self.compositor.as_mut().unwrap();
        if let Some(w) = &self.wake {
            compositor.set_waker(w.clone());
        }
        if let Some(record) = self.recorder.latest() {
            let serial = record.statistics.presents;
            let mut images: Vec<_> = self.screen.drain(..).map(|(_, a)| a).collect();
            let mut diagnostic_layers;
            let layers = if self.settings.damage_overlay || self.overlay.is_some() {
                diagnostic_layers = record.plan.layers.clone();
                crate::damage::prepare(
                    &mut self.overlay,
                    (&self.device, queue, self.pipeline_cache.as_deref()),
                    (record, self.settings.damage_overlay, None),
                    &mut diagnostic_layers,
                    &mut images,
                    &self.screen,
                    #[cfg(target_os = "macos")]
                    None,
                )?;
                &diagnostic_layers
            } else {
                &record.plan.layers
            };
            let result = compositor.present(
                layers,
                &Tiles::default(),
                &mut images,
                serial,
                Instant::now(),
            );
            // On failure they wait for the next compositor.
            self.screen.extend(images.into_iter().map(|a| (serial, a)));
            result.map_err(Error::Compositor)?;
            self.unlatched.push_back(serial);
        }
        self.recorder
            .record(recorder::Event::Lifecycle("surface attached".into()));
        self.service(queue)?;
        Ok(())
    }
    fn release(&mut self, image: PresentImage, fence: Option<adv_gpu::queue::Fence>) {
        if let Some(&id) = self.pool_ids.get(&image.pool().id()) {
            self.recorder.record(recorder::Event::Released {
                pool: id.0,
                buffer: image.index(),
            });
        }
        image.released(fence);
    }
    /// Return a released image to its pool, or keep it while it is still its
    /// video's current image.
    fn retire(
        &mut self,
        acquired: AcquiredImage,
        fence: Option<adv_gpu::queue::Fence>,
    ) -> adv_gpu::Result<()> {
        if acquired.layer == LayerId::Host(HostLayer::Damage) {
            crate::damage::released(acquired.image, fence);
            return Ok(());
        }
        if let LayerId::Video(id) = acquired.layer
            && !self.leases.contains_key(&id)
            && self
                .video
                .iter()
                .any(|v| v.id == id && v.image.id() == acquired.image.image().id())
        {
            let mut image = acquired.image;
            image.detached(fence)?;
            self.leases.insert(id, image);
        } else {
            self.release(acquired.image, fence);
        }
        Ok(())
    }
    fn discard(&mut self, pending: Pending, source: Option<u64>) -> Option<PresentImage> {
        let mut reading = None;
        for acquired in pending.images {
            if let LayerId::Video(id) = acquired.layer {
                self.leases.insert(id, acquired.image);
            } else if let LayerId::Window(id) = acquired.layer {
                self.windows.discarded(id);
                self.release(acquired.image, None);
            } else if source == Some(acquired.image.image().id()) {
                reading = Some(acquired.image);
            } else {
                self.release(acquired.image, None);
            }
        }
        reading
    }
    /// The frame clock counted `refresh` display refreshes. From then on a
    /// frame is encoded and attached at most once per refresh; frames between
    /// wait and merge.
    pub fn refreshed(&mut self, refresh: u64) {
        if refresh > 0 {
            self.refresh = Some(refresh);
        }
    }
    fn showing(&self) -> bool {
        self.compositor.is_some() && self.settings.view.0 != 0 && self.settings.view.1 != 0
    }
    /// Whether a deferred or held frame is waiting on a visible display for a
    /// refresh or compositor latch (HOST-SES-2, HOST-SES-10).
    pub fn needs_refresh(&self) -> bool {
        self.showing() && (self.deferred.is_some() || self.held.is_some())
    }
    fn max_unlatched(&self) -> usize {
        if self.caps.warm_buffers >= 3 { 2 } else { 1 }
    }
    fn attachable(&self) -> bool {
        self.showing()
            && self.unlatched.len() < self.max_unlatched()
            && self.refresh.is_none_or(|r| r > self.attached_refresh)
    }
    /// Whether a waiting frame should be encoded now: once per refresh, so it
    /// is ready when the previous present latches; without a frame clock,
    /// once it can attach. Never while an encoded frame still waits to attach:
    /// a frame encoded only to be replaced is GPU work nobody sees, and a late
    /// latch would otherwise pile encodes up behind the slow GPU.
    fn encodable(&self) -> bool {
        self.showing()
            && self.held.is_none()
            && match self.refresh {
                Some(r) => r > self.encoded_refresh,
                None => self.unlatched.len() < self.max_unlatched(),
            }
    }
    pub fn present(&mut self, queue: &mut Queue, mut frame: Frame) -> Result<Token, Failure> {
        self.drain(queue)
            .and_then(|()| self.install(queue))
            .map_err(|error| Failure {
                error,
                token: Token(0),
            })?;
        if let Some(older) = self.deferred.take() {
            frame.inherit(older);
        }
        // Until it is due, a guest frame waits unencoded and the next one
        // replaces it: each base stays valid while it waits (a software slot,
        // a swap buffer, a private swap image the guest no longer writes).
        if !self.encodable() && !matches!(frame.base, Base::Retained { .. }) {
            self.deferred = Some(frame);
            return Ok(Token(0));
        }
        let on_read = frame.on_read.take();
        let source = if let Base::Retained { image, .. } = &frame.base {
            Some(image.id())
        } else {
            None
        };
        let reading = self.held.take().and_then(|held| {
            frame.info.damage.union(&held.record.plan.damage);
            self.discard(held, source)
        });
        if self.invalid {
            frame.info.damage = Region::whole(frame.info.canvas);
        }
        self.encoded_refresh = self.refresh.unwrap_or(0);
        let result = self.encode(queue, frame, reading.as_ref());
        if let Some(image) = reading {
            self.release(image, None);
        }
        let pending = result.map_err(|error| Failure {
            error,
            token: Token(0),
        })?;
        let token = pending.read;
        if let Some(on_read) = on_read
            && token != Token(0)
        {
            on_read(token);
        }
        if self.attachable() {
            self.attach(queue, pending)
                .map_err(|error| Failure { error, token })?;
        } else {
            self.held = Some(pending);
        }
        Ok(token)
    }
    fn attach(&mut self, queue: &mut Queue, mut pending: Pending) -> Result<(), Error> {
        let serial = self.totals.presents + 1;
        if self.settings.damage_overlay || self.overlay.is_some() {
            let upscaling = pending
                .record
                .plan
                .stages
                .iter()
                .any(|s| matches!(s, Stage::Upscale { .. }))
                .then(|| &self.upscaled.as_ref().unwrap().upscaling);
            let mut layers = pending.record.plan.layers.clone();
            crate::damage::prepare(
                &mut self.overlay,
                (&self.device, queue, self.pipeline_cache.as_deref()),
                (&pending.record, self.settings.damage_overlay, upscaling),
                &mut layers,
                &mut pending.images,
                &self.screen,
                #[cfg(target_os = "macos")]
                Some(&self.damage_hud),
            )?;
            pending.record.settings.damage_overlay = self.settings.damage_overlay;
            pending.record.plan.layers = layers;
        }
        let presented = self.compositor.as_mut().unwrap().present(
            &pending.record.plan.layers,
            &Tiles::default(),
            &mut pending.images,
            serial,
            Instant::now(),
        );
        if let Err(error) = presented {
            self.discard(pending, None);
            return Err(Error::Compositor(error));
        }
        let record = &mut pending.record;
        record.statistics.presents = serial;
        let software =
            matches!(record.frame.base, BaseKind::Software { .. }) && pending.read != Token(0);
        let totals = &mut self.totals;
        totals.presents = serial;
        if software {
            totals.software_frames += 1;
            totals.software_bytes += record.statistics.stages[0].pixels * 4;
            totals.software_started.get_or_insert(record.at);
        }
        totals.direct_presents += u64::from(record.plan.stages.is_empty());
        for (stage, stats) in record.plan.stages.iter().zip(&record.statistics.stages) {
            if let Stage::Upscale { .. } = stage
                && stats.pixels > 0
            {
                totals.upscaled_runs += 1;
                totals.upscaled_pixels += stats.pixels;
            }
        }
        totals.max_cpu = totals.max_cpu.max(record.cpu_time);
        totals.max_queue = totals
            .max_queue
            .max(record.at.saturating_sub(record.published_at));
        self.screen
            .extend(pending.images.into_iter().map(|a| (serial, a)));
        self.pools.after_present(&pending.record.plan);
        self.video = pending.video;
        self.unlatched.push_back(serial);
        self.attached_refresh = self.refresh.unwrap_or(0);
        self.invalid = pending.retained;
        self.retained = pending.original;
        self.recorder
            .record(recorder::Event::Present(Box::new(pending.record)));
        Ok(())
    }
    fn drain_compositor(&mut self) -> Result<(), Error> {
        let mut shown = vec![];
        let mut released = vec![];
        if let Some(c) = &mut self.compositor {
            c.drain(&mut shown, &mut released);
        }
        for p in shown {
            let was_unlatched = if self.unlatched.front() == Some(&p.serial) {
                self.unlatched.pop_front();
                true
            } else if let Some(pos) = self.unlatched.iter().position(|&s| s == p.serial) {
                self.unlatched.drain(..=pos);
                true
            } else {
                false
            };
            if let Some(r) = self.recorder.get_mut(p.serial) {
                r.statistics.latched = p
                    .latched
                    .map(|i| i.saturating_duration_since(self.origin))
                    .or(r.statistics.latched);
                r.statistics.shown = p
                    .shown
                    .map(|i| i.saturating_duration_since(self.origin))
                    .or(r.statistics.shown);
                if was_unlatched && p.latched.is_some() {
                    self.publication = Some(Publication {
                        presentation: p.serial,
                        serial: r.frame.serial,
                        published_at: self.origin + r.published_at,
                        canvas: r.frame.canvas,
                        placement: r.plan.layers.base.dst,
                        nearest: r.plan.layers.base.nearest,
                        windows: r
                            .plan
                            .layers
                            .windows
                            .iter()
                            .map(|(id, layer)| (*id, layer.dst, (layer.crop.w, layer.crop.h)))
                            .collect(),
                        cursor_regions: self
                            .video
                            .iter()
                            .filter_map(|v| {
                                v.geometry
                                    .background
                                    .map(|(r, _)| r)
                                    .or((v.geometry.destination.w > 0
                                        && v.geometry.destination.h > 0)
                                        .then_some(v.geometry.destination))
                                    .map(|r| (r, v.hide_cursor))
                            })
                            .collect(),
                    });
                }
            }
        }
        for r in released {
            let i = self
                .screen
                .iter()
                .position(|(serial, a)| *serial == r.serial && a.layer == r.layer)
                .expect("released image is attached");
            let (_, acquired) = self.screen.swap_remove(i);
            self.retire(acquired, r.fence)?;
        }
        Ok(())
    }
    fn drain(&mut self, queue: &mut Queue) -> Result<(), Error> {
        self.drain_compositor()?;
        if !self.timings.is_empty() {
            let completed = queue.poll()?;
            while self.timings.front().is_some_and(|t| t.token <= completed) {
                let t = self.timings.pop_front().unwrap();
                let bytes = unsafe { t.buffer.mapped().unwrap().as_ref() };
                if let Some(record) = self.recorder.submission_mut(t.token.0).or_else(|| {
                    self.held
                        .as_mut()
                        .filter(|h| h.record.token == t.token.0)
                        .map(|h| &mut h.record)
                }) {
                    for (pair, &stage) in t.stages.iter().enumerate() {
                        let start =
                            u64::from_ne_bytes(bytes[pair * 16..pair * 16 + 8].try_into().unwrap());
                        let end = u64::from_ne_bytes(
                            bytes[pair * 16 + 8..pair * 16 + 16].try_into().unwrap(),
                        );
                        record.stage_times[stage] += Duration::from_nanos(
                            ((end - start) as f64 * self.queries.as_ref().unwrap().period()) as u64,
                        );
                    }
                }
                self.readbacks.push(t.buffer);
            }
        }
        self.converted.retain(|_, v| v.pool.alive());
        Ok(())
    }
    pub fn service(&mut self, queue: &mut Queue) -> Result<(), Error> {
        // Re-check compositor releases (e.g. `IOSurface::is_in_use`) before
        // deciding whether an upscaler redraw or deferred present needs a new slot.
        self.drain_compositor()?;
        if self.install(queue)?
            && let Some(frame) = self.redraw_frame()
        {
            self.present(queue, frame).map_err(|e| e.error)?;
        }
        self.drain(queue)?;
        if self.attachable()
            && let Some(p) = self.held.take()
        {
            self.attach(queue, p)?;
        }
        if self.deferred.is_some() && self.encodable() {
            let frame = self.deferred.take().unwrap();
            self.present(queue, frame).map_err(|e| e.error)?;
        }
        Ok(())
    }

    /// Notify the compositor that the GPU owner is waiting for a retired
    /// presentable surface so any coarse idle timer switches to fast rechecks.
    pub fn note_pressure(&mut self) {
        if let Some(c) = &mut self.compositor {
            c.request_fast_recheck();
        }
    }
    fn video_pipeline(&mut self, v: &Video, software: bool, format: Format) -> adv_gpu::Result<()> {
        if v.planes.is_some() {
            return Ok(());
        }
        let pool = video_image(&self.leases, &self.screen, v.id).pool();
        let key = (pool.id(), software, format);
        if !self.converted.contains_key(&key) {
            let cache = self.pipeline_cache.as_deref();
            let pipeline = if software {
                video::converted_software_resources_with_cache(&self.device, format, pool, cache)?
            } else {
                video::converted_resources_with_cache(&self.device, format, pool, cache)?
            };
            let pool = pool.weak();
            self.converted.insert(key, Converted { pool, pipeline });
        }
        Ok(())
    }
    /// Draw the base and `videos` into `target` within `tiles`, decoding a
    /// software base inline with the first video.
    fn compose(
        &mut self,
        pass: &mut adv_gpu::RenderPass,
        target: &Image,
        base: &Base,
        videos: &[Video],
        tiles: &Tiles,
    ) -> adv_gpu::Result<()> {
        let size = target.desc().size;
        let format = target.desc().format;
        let software = matches!(base, Base::Software { .. });
        if !software || videos.is_empty() {
            let pipelines = match &self.upscaled {
                Some(u) if format != adv_gpu::present::COLOR_FORMAT => &u.pipelines,
                _ => &self.pipelines,
            };
            let pipeline = if software {
                &pipelines.software
            } else {
                &pipelines.output
            };
            self.spans.extend(output::encode(
                pass,
                base.source(),
                size,
                Transform {
                    rotation: Rotation::None,
                    dst: Rect {
                        x: 0,
                        y: 0,
                        w: size.width,
                        h: size.height,
                    },
                },
                Scale::Integer { x: 1, y: 1 },
                tiles,
                (pipeline, &mut self.ring),
            )?);
        }
        for (i, v) in videos.iter().enumerate() {
            let base = if software && i == 0 {
                let output::Source::Software(base) = base.source() else {
                    unreachable!()
                };
                Some(base)
            } else {
                None
            };
            self.draw_video(pass, target, base.as_ref(), v, tiles)?;
        }
        Ok(())
    }
    /// Retires `self.building` if no build thread is still running; otherwise
    /// marks the in-flight build cancelled so its result is discarded on arrival
    /// without overlapping a second `adv-upscale-build` thread.
    fn retire_or_cancel_building(&mut self) -> bool {
        let still_running = match self.building.as_mut() {
            Some(b) if !b.failed && b.checking.is_none() => match b.result.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    b.cancelled = true;
                    true
                }
                Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
            },
            _ => false,
        };
        if !still_running {
            self.building = None;
        }
        still_running
    }
    fn cancel_upscaler(&mut self) {
        self.upscaled = None;
        self.pending_upscale = None;
        self.retire_or_cancel_building();
    }
    fn start_upscale_build(&mut self, key: (Upscaler, (u32, u32))) {
        let (choice, canvas) = key;
        let (device, wake, cache) = (
            self.device.clone(),
            self.wake.clone(),
            self.pipeline_cache.clone(),
        );
        let half = device
            .caps()
            .features
            .contains(adv_gpu::Features::SHADER_F16)
            && !self.single;
        #[cfg(test)]
        if let Some(spawner) = self.upscale_spawner.as_mut() {
            let (result, failed) = match spawner(device, key, half, wake) {
                Ok(result) => (result, false),
                Err(_) => (std::sync::mpsc::sync_channel(1).1, true),
            };
            self.building = Some(Building {
                key,
                half,
                result,
                checking: None,
                failed,
                cancelled: false,
            });
            return;
        }
        let (send, result) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("adv-upscale-build".into())
            .spawn(move || {
                let probe = format!("upscale:{choice:?}:{}", if half { "f16" } else { "f32" });
                let built = device.guard_compile(&probe, || {
                    Upscaled::new(&device, choice, canvas, half, cache.as_deref())
                });
                let _ = send.send(built);
                if let Some(wake) = wake {
                    wake();
                }
            });
        self.building = Some(Building {
            key,
            half,
            result,
            checking: None,
            failed: spawned.is_err(),
            cancelled: false,
        });
    }
    fn start_pending_upscale(&mut self) {
        let Some(mut next) = self.pending_upscale.take() else {
            return;
        };
        if next.0 == Upscaler::Off || self.settings.upscaler == Upscaler::Off {
            return;
        }
        if next.0 != self.settings.upscaler {
            next.0 = self.settings.upscaler;
        }
        if self
            .upscaled
            .as_ref()
            .is_some_and(|u| (u.choice, u.upscaling.size()) == next)
        {
            return;
        }
        self.start_upscale_build(next);
    }
    /// The upscaler this frame can run: `choice` once its model is built for
    /// `canvas`, otherwise none while a build runs off the owner thread
    /// (pipeline creation blocks for long on mobile drivers).
    fn upscaler(&mut self, choice: Upscaler, canvas: (u32, u32)) -> Upscaler {
        let key = (choice, canvas);
        if choice == Upscaler::Off {
            self.cancel_upscaler();
            return choice;
        }
        if self
            .upscaled
            .as_ref()
            .is_some_and(|u| (u.choice, u.upscaling.size()) == key)
        {
            self.pending_upscale = None;
            self.retire_or_cancel_building();
            return choice;
        }
        if let Some(b) = self.building.as_mut()
            && b.key == key
        {
            self.pending_upscale = None;
            if !b.failed {
                b.cancelled = false;
            }
            return Upscaler::Off;
        }
        if self.retire_or_cancel_building() {
            self.pending_upscale = Some(key);
        } else {
            self.pending_upscale = None;
            self.start_upscale_build(key);
        }
        Upscaler::Off
    }
    /// Take a finished build once its check, if any, agreed. Content shown so
    /// far is unscaled, so the next frame is whole. A disagreeing check drops
    /// the build; the next frame rebuilds it in single precision.
    fn install(&mut self, queue: &mut Queue) -> Result<bool, Error> {
        let Some(building) = self.building.as_mut() else {
            self.start_pending_upscale();
            return Ok(false);
        };
        if building.failed {
            if self.pending_upscale.is_some_and(|p| p != building.key) {
                self.building = None;
                self.start_pending_upscale();
            }
            return Ok(false);
        }
        let key = building.key;
        let choice = key.0;
        let half = building.half;
        let stale = building.cancelled
            || self.settings.upscaler == Upscaler::Off
            || self.settings.upscaler != choice
            || self.pending_upscale.is_some_and(|p| p != key);
        let upscaled = match building.checking.take() {
            Some((upscaled, check, token)) => {
                if stale {
                    self.building = None;
                    if self.settings.upscaler == Upscaler::Off {
                        self.pending_upscale = None;
                    } else {
                        self.start_pending_upscale();
                    }
                    return Ok(false);
                }
                if queue.poll()? < token {
                    building.checking = Some((upscaled, check, token));
                    return Ok(false);
                }
                // SAFETY: the check's work completed.
                if !unsafe { check.agrees() } {
                    eprintln!("[display] {choice:?} half precision disagrees; using single");
                    self.single = true;
                    self.building = None;
                    return Ok(false);
                }
                upscaled
            }
            None => match building.result.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(false),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.building = None;
                    if self.settings.upscaler == Upscaler::Off {
                        self.pending_upscale = None;
                    } else {
                        self.start_pending_upscale();
                    }
                    return Ok(false);
                }
                Ok(built) => {
                    if stale {
                        drop(built);
                        self.building = None;
                        if self.settings.upscaler == Upscaler::Off {
                            self.pending_upscale = None;
                        } else {
                            self.start_pending_upscale();
                        }
                        return Ok(false);
                    }
                    match built {
                        Ok((upscaled, None)) => upscaled,
                        Ok((upscaled, Some(check))) => {
                            let mut encoder = queue.encoder("upscale check");
                            check.encode(&mut encoder, &mut self.ring)?;
                            let token = queue.submit(encoder)?;
                            if let Some(w) = &self.wake {
                                let w = w.clone();
                                queue.on_complete(token, Box::new(move || w()));
                            }
                            self.building.as_mut().unwrap().checking =
                                Some((upscaled, check, token));
                            return Ok(false);
                        }
                        Err(error) => {
                            if half {
                                eprintln!(
                                    "[display] {choice:?} half precision failed ({error:?}); using single"
                                );
                                self.single = true;
                                self.building = None;
                            } else {
                                eprintln!("[display] {choice:?} upscaler unavailable: {error:?}");
                                self.building.as_mut().unwrap().failed = true;
                            }
                            return Ok(false);
                        }
                    }
                }
            },
        };
        self.building = None;
        self.pending_upscale = None;
        self.upscaled = Some(upscaled);
        self.pools.invalidate();
        self.invalid = true;
        Ok(true)
    }
    fn draw_video(
        &mut self,
        pass: &mut adv_gpu::RenderPass,
        target: &Image,
        base: Option<&ingest::Source<'_>>,
        v: &Video,
        tiles: &Tiles,
    ) -> adv_gpu::Result<()> {
        let format = target.desc().format;
        let pipelines = match &self.upscaled {
            Some(u) if format != adv_gpu::present::COLOR_FORMAT => &u.pipelines,
            _ => &self.pipelines,
        };
        let data = if let Some(planes) = &v.planes {
            if let Some(base) = base {
                video::encode_software(
                    pass,
                    target,
                    base,
                    planes,
                    v.geometry,
                    tiles,
                    (
                        &pipelines.software_video,
                        &pipelines.sampler,
                        &mut self.ring,
                    ),
                )?
            } else {
                video::encode(
                    pass,
                    target,
                    planes,
                    v.geometry,
                    tiles,
                    (&pipelines.video, &pipelines.sampler, &mut self.ring),
                )?
            }
        } else {
            let image = video_image(&self.leases, &self.screen, v.id);
            let pipeline = &self.converted[&(image.pool().id(), base.is_some(), format)].pipeline;
            if let Some(base) = base {
                video::encode_converted_software(
                    pass,
                    target,
                    base,
                    image,
                    v.geometry,
                    tiles,
                    (pipeline, &mut self.ring),
                )?
            } else {
                video::encode_converted(
                    pass,
                    target,
                    image,
                    v.geometry,
                    tiles,
                    (pipeline, &mut self.ring),
                )?
            }
        };
        self.spans.extend(data);
        Ok(())
    }
    /// Plan around every image a compositor or this frame may still read.
    /// A window without a size plans at the last presented view.
    fn plan(
        &mut self,
        frame: &Frame,
        reading: Option<&PresentImage>,
    ) -> Result<(Settings, Plan), Error> {
        // Poll freshly released compositor surfaces (e.g. Apple `IOSurface::is_in_use`)
        // right before marking occupied slots so bursts reuse warm buffers promptly.
        self.drain_compositor()?;
        let info = &frame.info;
        let leased = self.screen.iter().map(|(_, a)| &a.image).chain(reading);
        // A redraw may sample a held frame while a different original is
        // still needed for captures of the last attached frame.
        let sampled = match &frame.base {
            Base::Retained { target, .. } => *target,
            _ => None,
        };
        let shown = self
            .retained
            .as_ref()
            .and_then(|r| r.target)
            .filter(|_| !self.attachable());
        self.pools.occupy(
            leased
                .filter_map(|i| {
                    let size = i.image().desc().size;
                    Some(Target {
                        pool: *self.pool_ids.get(&i.pool().id())?,
                        buffer: i.index(),
                        size: (size.width, size.height),
                    })
                })
                .chain(
                    sampled
                        .into_iter()
                        .chain(shown)
                        .filter(|t| t.pool != UPSCALE),
                ),
        );
        let mut settings = self.settings.clone();
        settings.upscaler = self.upscaler(settings.upscaler, info.canvas);
        if settings.view.0 == 0 || settings.view.1 == 0 {
            settings.view = self
                .recorder
                .latest()
                .map_or(info.canvas, |r| r.settings.view);
        }
        let planned = plan(info, &settings, &self.caps, &self.pools);
        Ok((settings, planned))
    }
    /// Acquire the planned target buffers, reallocating pools whose size changed.
    fn targets(
        &mut self,
        queue: &mut Queue,
        planned: &Plan,
    ) -> Result<[Option<PresentImage>; 3], Error> {
        let mut targets: [Option<PresentImage>; 3] = std::array::from_fn(|_| None);
        let warm = usize::from(self.caps.warm_buffers);
        let base_pool = match planned.layers.base.source {
            Source::Pool(pool) => Some(pool),
            _ => None,
        };
        // The upscaler's pool is its own private images.
        for target in planned.targets.iter().filter(|t| t.pool != UPSCALE) {
            let warm_base = Some(target.pool) == base_pool && warm > 1;
            let count = if warm_base {
                warm.max(target.buffer + 1)
            } else {
                target.buffer + 1
            };
            let replace = self.allocations.get(&target.pool).is_none_or(|p| {
                let d = p.description();
                (d.width, d.height) != target.size
            });
            if replace {
                let mut pool = self
                    .device
                    .create_present_pool(&adv_gpu::present::PoolDesc {
                        color: None,
                        width: target.size.0,
                        height: target.size.1,
                        format: adv_gpu::present::COLOR_FORMAT,
                        count: count as u32,
                        storage: false,
                        label: "display target",
                    })?;
                if warm_base {
                    // Pre-allocate the triple-buffer backing surfaces upfront
                    // on pool creation (first frame / resize), never mid-burst.
                    for slot in 0..warm {
                        if let Some(image) = pool.acquire_index(queue, slot, true)? {
                            image.released(None);
                        }
                    }
                }
                self.pool_ids.insert(pool.id(), target.pool);
                if let Some(old) = self.allocations.insert(target.pool, pool) {
                    self.pool_ids.remove(&old.id());
                }
            }
            let image = self
                .allocations
                .get_mut(&target.pool)
                .unwrap()
                .acquire_index(
                    queue,
                    target.buffer,
                    planned.stages.iter().any(|s| {
                        let (into, tiles) = stage_target(s);
                        into == target.pool && !tiles.rects.is_empty()
                    }),
                )?
                .expect("planner selected a free pool slot");
            targets[target.pool.0 as usize] = Some(image);
        }
        Ok(targets)
    }
    /// Take each video's new decoder image; the replaced ones and those of
    /// videos that left are returned for retirement after this frame.
    fn update_leases(&mut self, video: &mut [Video]) -> Vec<PresentImage> {
        let mut retired = vec![];
        let gone = self
            .leases
            .extract_if(|id, _| !video.iter().any(|v| v.id == *id));
        retired.extend(gone.map(|(_, image)| image));
        for v in video {
            if let Some(image) = v.update.take()
                && let Some(old) = self.leases.insert(v.id, image)
            {
                retired.push(old);
            }
        }
        retired
    }
    fn encode(
        &mut self,
        queue: &mut Queue,
        mut frame: Frame,
        reading: Option<&PresentImage>,
    ) -> Result<Pending, Error> {
        // A frame that failed mid-way left its unsubmitted spans; drop them.
        self.spans.clear();
        let started = Instant::now();
        let retained = matches!(frame.base, Base::Retained { .. });
        if let Base::Retained { image, .. } = &frame.base
            && let Some(model) = &self.upscaled
        {
            let original = if self.settings.dedither {
                model.dedithered_from
            } else {
                Some(model.upscaling.newest_input().id())
            };
            if original == Some(image.id()) {
                frame.info.base = BaseKind::UpscaleInput;
            }
        }
        self.windows.changes(&mut frame.info, &frame.windows);
        let previous_software_upscale = self.recorder.latest().is_some_and(|r| {
            r.plan
                .stages
                .iter()
                .any(|s| matches!(s, Stage::Upscale { video: false, .. }))
        }) && self.pools.target_age(UPSCALE, frame.info.canvas)
            == Some(1);
        let (settings, planned) = self.plan(&frame, reading)?;
        let mut targets = self.targets(queue, &planned)?;
        let retired = self.update_leases(&mut frame.video);
        for stage in &planned.stages {
            let format = match stage {
                Stage::Video { .. } => adv_gpu::present::COLOR_FORMAT,
                Stage::Upscale { video: true, .. } => upscale::INPUT,
                _ => continue,
            };
            let software = matches!(frame.base, Base::Software { .. });
            for (i, v) in frame.video.iter().enumerate() {
                self.video_pipeline(v, i == 0 && software, format)?;
            }
        }
        let mut statistics = Statistics {
            kind: if planned.stages.is_empty() {
                PlanKind::Direct
            } else if planned
                .stages
                .iter()
                .any(|s| matches!(s, Stage::Upscale { .. }))
            {
                PlanKind::Upscaled
            } else {
                PlanKind::Merged
            },
            ..Default::default()
        };
        // Acquire the encoder lazily so fallible preparation (such as creating
        // a retained snapshot image or query set) leaves any staged guest
        // encoder untouched on error.
        let mut encoder: Option<adv_gpu::Encoder> = None;
        let mut timed = vec![];
        let mut reads_base = false;
        let mut new_retained = match (&frame.base, &self.retained) {
            (Base::Retained { image, .. }, Some(snapshot))
                if snapshot.target.is_none_or(|t| t.pool == UPSCALE)
                    && image.id() == snapshot.image.id() =>
            {
                Some(snapshot.clone())
            }
            _ => None,
        };
        if planned.original.is_none()
            && new_retained.is_none()
            && let Base::Retained { canvas, .. } = &frame.base
        {
            let snapshot = self.device.create_image(&adv_gpu::resource::ImageDesc {
                dimension: adv_gpu::resource::Dimension::D2,
                size: adv_gpu::Extent {
                    width: canvas.0,
                    height: canvas.1,
                    depth_or_layers: 1,
                },
                format: adv_gpu::present::COLOR_FORMAT,
                mips: 1,
                samples: 1,
                usage: adv_gpu::resource::Usage::COLOR | adv_gpu::resource::Usage::SAMPLED,
                view_formats: &[],
                label: "retained base",
            })?;
            let tiles = Tiles {
                size: *canvas,
                rects: vec![Rect {
                    x: 0,
                    y: 0,
                    w: canvas.0,
                    h: canvas.1,
                }],
            };
            let enc = encoder.get_or_insert_with(|| queue.encoder("display frame"));
            let mut pass = enc.render_pass(&adv_gpu::RenderPassDesc {
                colors: [adv_gpu::encode::ColorAttachment {
                    view: snapshot.view(),
                    load: adv_gpu::encode::Load::DontCare,
                    store: adv_gpu::encode::Store::Store,
                    resolve: None,
                }]
                .into_iter()
                .collect(),
                depth_stencil: None,
                area: adv_gpu::Rect {
                    x: 0,
                    y: 0,
                    w: canvas.0,
                    h: canvas.1,
                },
                timestamps: None,
                label: "retained base snapshot",
            });
            let data = output::encode(
                &mut pass,
                frame.base.source(),
                snapshot.desc().size,
                Transform {
                    rotation: Rotation::None,
                    dst: Rect {
                        x: 0,
                        y: 0,
                        w: canvas.0,
                        h: canvas.1,
                    },
                },
                Scale::Integer { x: 1, y: 1 },
                &tiles,
                (&self.pipelines.output, &mut self.ring),
            )?;
            drop(pass);
            self.spans.extend(data);
            reads_base = true;
            new_retained = Some(RetainedSource {
                image: snapshot,
                canvas: *canvas,
                target: None,
            });
        }
        for (index, stage) in planned.stages.iter().enumerate() {
            let (into, tiles) = stage_target(stage);
            statistics.stages[index] = StageStats {
                tiles: tiles.rects.len() as u32,
                pixels: tiles
                    .rects
                    .iter()
                    .map(|r| u64::from(r.w) * u64::from(r.h))
                    .sum(),
            };
            if tiles.rects.is_empty() {
                continue;
            }
            reads_base |= matches!(
                stage,
                Stage::Ingest { .. }
                    | Stage::Video { .. }
                    | Stage::Upscale { .. }
                    | Stage::Output {
                        from: Source::Base,
                        ..
                    }
            );
            let software = matches!(frame.info.base, BaseKind::Software { .. })
                && matches!(
                    stage,
                    Stage::Upscale {
                        video: false,
                        dedither: None,
                        ..
                    }
                )
                && previous_software_upscale;
            let damage = software.then(|| {
                frame
                    .info
                    .damage
                    .rects()
                    .into_iter()
                    .map(Into::into)
                    .collect::<Vec<_>>()
            });
            let input = if software {
                upscale::Input::Exact
            } else {
                upscale::Input::Composed
            };
            // The upscaler's input lags a frame behind, so composition also
            // covers the last frame's change there.
            let mut drawn = tiles;
            let covered;
            let destination = match stage {
                Stage::Upscale { .. } => {
                    // A held frame can be redrawn before it attaches. The
                    // other input may still back captures of the shown frame.
                    let upscaling = &mut self.upscaled.as_mut().unwrap().upscaling;
                    if self
                        .retained
                        .as_ref()
                        .is_some_and(|r| r.image.id() == upscaling.input().id())
                    {
                        upscaling.replace_input(&self.device)?;
                    }
                    let size = upscaling.size();
                    covered = Tiles {
                        size: tiles.size,
                        rects: upscaling
                            .composition(Some(damage.as_deref().unwrap_or(&tiles.rects)))
                            .unwrap_or_else(|| {
                                vec![Rect {
                                    x: 0,
                                    y: 0,
                                    w: size.0,
                                    h: size.1,
                                }]
                            }),
                    };
                    drawn = &covered;
                    upscaling.input().clone()
                }
                _ => targets[into.0 as usize].as_ref().unwrap().image().clone(),
            };
            let size = destination.desc().size;
            let queries_active = self.ensure_queries()?.is_some();
            let format = destination.desc().format;
            #[cfg(not(target_vendor = "apple"))]
            let clusters = ingest::coverage_clusters(drawn, 4);
            #[cfg(target_vendor = "apple")]
            let clusters: Option<Vec<ingest::Cluster>> = None;
            let single_coverage;
            let pass_slices: Vec<(adv_gpu::Rect, adv_gpu::encode::Load<[f64; 4]>, &Tiles)> =
                if let Some(ref clusters) = clusters {
                    clusters
                        .iter()
                        .map(|c| (c.area, c.load, &c.tiles))
                        .collect()
                } else {
                    single_coverage = ingest::coverage(drawn);
                    vec![(single_coverage.0, single_coverage.1, drawn)]
                };
            for (area, load, pass_tiles) in pass_slices {
                let has_ts = queries_active && statistics.passes < TIMED_PASSES;
                let mut pass = encoder
                    .get_or_insert_with(|| queue.encoder("display frame"))
                    .render_pass_no_occlusion(&adv_gpu::RenderPassDesc {
                        colors: [adv_gpu::encode::ColorAttachment {
                            view: destination.view(),
                            load,
                            store: adv_gpu::encode::Store::Store,
                            resolve: None,
                        }]
                        .into_iter()
                        .collect(),
                        depth_stencil: None,
                        area,
                        timestamps: has_ts
                            .then(|| self.queries.as_ref().map(|q| (q, statistics.passes * 2)))
                            .flatten(),
                        label: "display target",
                    });
                match stage {
                    Stage::Ingest { .. } if !matches!(frame.base, Base::Software { .. }) => {
                        self.compose(&mut pass, &destination, &frame.base, &[], pass_tiles)?;
                    }
                    Stage::Ingest { .. } => {
                        let output::Source::Software(source) = frame.base.source() else {
                            unreachable!()
                        };
                        if let Some(data) = ingest::encode(
                            &mut pass,
                            &self.pipelines.ingest,
                            &mut self.ring,
                            &source,
                            pass_tiles,
                        )? {
                            self.spans.push(data);
                        }
                    }
                    Stage::Dedither { from, .. }
                    | Stage::Upscale {
                        dedither: Some(from),
                        ..
                    } => {
                        let raw = targets[from.0 as usize].as_ref().unwrap().image();
                        let pipelines = if into == UPSCALE {
                            &mut self.upscaled.as_mut().unwrap().pipelines
                        } else {
                            &mut self.pipelines
                        };
                        let pipeline = output::Fragment::Dedither.cached(
                            &mut pipelines.dedither,
                            &self.device,
                            format,
                            self.pipeline_cache.as_deref(),
                        )?;
                        self.spans.extend(output::encode(
                            &mut pass,
                            output::Source::Image(raw.view()),
                            size,
                            Transform {
                                rotation: Rotation::None,
                                dst: Rect {
                                    x: 0,
                                    y: 0,
                                    w: size.width,
                                    h: size.height,
                                },
                            },
                            Scale::Integer { x: 1, y: 1 },
                            pass_tiles,
                            (pipeline, &mut self.ring),
                        )?);
                    }
                    Stage::Output {
                        from,
                        profile,
                        transform,
                        scale,
                        ..
                    } => {
                        let source = match from {
                            Source::Base => frame.base.source(),
                            Source::Pool(UPSCALE) => output::Source::Image(
                                self.upscaled.as_ref().unwrap().upscaling.output().view(),
                            ),
                            Source::Pool(p) => output::Source::Image(
                                targets[p.0 as usize].as_ref().unwrap().image().view(),
                            ),
                            _ => unreachable!(),
                        };
                        let (source, pipeline) = match source {
                            output::Source::Image(view) if *profile != DisplayProfile::Original => {
                                (
                                    output::Source::Profile {
                                        view,
                                        sampler: &self.pipelines.sampler,
                                        canvas: frame.info.canvas,
                                        profile: *profile,
                                    },
                                    output::Fragment::Profile.cached(
                                        &mut self.pipelines.profile,
                                        &self.device,
                                        format,
                                        self.pipeline_cache.as_deref(),
                                    )?,
                                )
                            }
                            output::Source::Software(_) => (source, &self.pipelines.software),
                            _ => (source, &self.pipelines.output),
                        };
                        self.spans.extend(output::encode(
                            &mut pass,
                            source,
                            size,
                            *transform,
                            *scale,
                            pass_tiles,
                            (pipeline, &mut self.ring),
                        )?);
                    }
                    Stage::Video { .. } => self.compose(
                        &mut pass,
                        &destination,
                        &frame.base,
                        &frame.video,
                        pass_tiles,
                    )?,
                    Stage::Upscale { video, .. } => {
                        let video = if *video { &frame.video[..] } else { &[] };
                        self.compose(&mut pass, &destination, &frame.base, video, pass_tiles)?
                    }
                }
                drop(pass);
                statistics.passes += 1;
                if has_ts {
                    timed.push(index);
                }
            }
            if let Stage::Upscale { .. } = stage {
                // The model's compute pass is timed as a second span of its
                // stage. Pixels bound the last model pass's recomputed work; none
                // means no compute pass ran, nor wrote its timestamps.
                let has_ts = queries_active && statistics.passes < TIMED_PASSES;
                let u = self.upscaled.as_ref().unwrap();
                let upscaled = u.upscaling.encode(
                    (
                        encoder.get_or_insert_with(|| queue.encoder("display frame")),
                        &mut self.ring,
                    ),
                    Some(damage.as_deref().unwrap_or(&tiles.rects)),
                    input,
                    has_ts
                        .then(|| self.queries.as_ref().map(|q| (q, statistics.passes * 2)))
                        .flatten(),
                )?;
                statistics.stages[index].pixels = upscaled;
                if upscaled > 0 {
                    statistics.passes += 1;
                    if has_ts {
                        timed.push(index);
                    }
                }
            }
        }
        let mut window_images = Vec::new();
        let mut window_fallbacks = Vec::new();
        self.windows.upload(
            (&self.device, queue),
            &self.pipelines.output,
            &mut self.ring,
            &mut encoder,
            &mut self.spans,
            &mut window_fallbacks,
            &frame.info,
            frame.windows,
            &mut window_images,
        )?;
        for data in self.spans.drain(..) {
            encoder.as_mut().unwrap().retain(data);
        }
        let timing_buffer = if !timed.is_empty() {
            if let Some(q) = &self.queries {
                let buffer = self.readbacks.pop().map(Ok).unwrap_or_else(|| {
                    self.device.create_buffer(&adv_gpu::resource::BufferDesc {
                        size: u64::from(TIMED_PASSES) * 16,
                        usage: adv_gpu::resource::BufferUsage::COPY_DST,
                        memory: adv_gpu::resource::Memory::Readback,
                        label: "stage times",
                    })
                })?;
                encoder
                    .as_mut()
                    .unwrap()
                    .resolve_queries(q, 0..timed.len() as u32 * 2, &buffer, 0);
                Some(buffer)
            } else {
                None
            }
        } else {
            None
        };
        let mut images = vec![];
        let source = planned.layers.base.source;
        let base_from_pool = matches!(source, Source::Pool(_));
        if let Source::Pool(p) = source {
            let image = targets[p.0 as usize].take().unwrap();
            images.push(AcquiredImage {
                layer: LayerId::Base,
                image,
                acquire: Token(0),
            });
        } else {
            let Base::Presentable { image, ready } = frame.base else {
                unreachable!("direct frame")
            };
            images.push(AcquiredImage {
                layer: LayerId::Base,
                image,
                acquire: ready,
            });
        }
        let token = if let Some(encoder) = encoder {
            statistics.submissions = 1;
            let mut writes: Vec<&mut PresentImage> = Vec::new();
            if base_from_pool {
                writes.push(&mut images[0].image);
            }
            for w in &mut window_images {
                writes.push(&mut w.image);
            }
            let token = queue.submit_present(encoder, &mut writes)?;
            if base_from_pool {
                images[0].acquire = token;
            }
            for w in &mut window_images {
                w.acquire = token;
            }
            // Intermediates the base read stay here, current for reuse.
            for target in targets.iter_mut().flatten() {
                target.written();
            }
            token
        } else {
            images[0].acquire
        };
        if let Some(buffer) = timing_buffer {
            self.timings.push_back(Timing {
                token,
                buffer,
                stages: timed,
            });
            if let Some(w) = &self.wake {
                let w = w.clone();
                queue.on_complete(token, Box::new(move || w()));
            }
        }
        if !retired.is_empty() || !window_fallbacks.is_empty() {
            queue.on_complete(
                token,
                Box::new(move || {
                    drop(retired);
                    drop(window_fallbacks);
                }),
            );
        }
        for (id, _) in &planned.layers.video {
            if let Some(image) = self.leases.remove(id) {
                images.push(AcquiredImage {
                    layer: LayerId::Video(*id),
                    image,
                    acquire: Token(0),
                });
            }
        }
        images.extend(window_images);
        if let Some(target) = planned.original {
            let image = if target.pool == UPSCALE {
                self.upscaled.as_ref().unwrap().upscaling.newest_input()
            } else {
                targets[target.pool.0 as usize].as_ref().unwrap().image()
            };
            new_retained = Some(RetainedSource {
                image: image.clone(),
                canvas: frame.info.canvas,
                target: Some(target),
            });
        }
        if let Some(model) = &mut self.upscaled {
            model.dedithered_from = if statistics.kind == PlanKind::Upscaled && settings.dedither {
                new_retained.as_ref().map(|r| r.image.id())
            } else {
                None
            };
        }
        Ok(Pending {
            record: PresentRecord {
                token: token.0,
                published_at: frame.published_at.saturating_duration_since(self.origin),
                frame: frame.info,
                settings,
                caps: self.caps.clone(),
                pools: self.pools.clone(),
                stage_times: vec![Duration::ZERO; planned.stages.len()],
                plan: planned,
                statistics,
                at: started.saturating_duration_since(self.origin),
                cpu_time: started.elapsed(),
            },
            images,
            video: frame.video,
            retained,
            original: new_retained,
            read: if reads_base { token } else { Token(0) },
        })
    }
}

pub struct Captured {
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}
impl Display {
    pub fn capture(
        &mut self,
        queue: &mut Queue,
        reply: Box<dyn FnOnce(Result<Captured, Error>) + Send>,
    ) {
        let result = self.capture_commands(queue);
        match result {
            Err(error) => reply(Err(error)),
            Ok((token, buffer, serial, canvas, shown)) => queue.on_complete(
                token,
                Box::new(move || {
                    let mut bgra = unsafe { buffer.mapped().unwrap().as_ref() }.to_vec();
                    for pixel in bgra.as_chunks_mut::<4>().0 {
                        if adv_gpu::present::COLOR_FORMAT == Format::Rgba8Unorm {
                            pixel.swap(0, 2);
                        }
                        pixel[3] = 255;
                    }
                    windows::overlay(&mut bgra, canvas, &shown);
                    reply(Ok(Captured {
                        serial,
                        width: canvas.0,
                        height: canvas.1,
                        bgra,
                    }));
                }),
            ),
        }
    }
    /// The capture's commands and readback, and the windows over it.
    #[allow(clippy::type_complexity)]
    fn capture_commands(
        &mut self,
        queue: &mut Queue,
    ) -> Result<
        (
            Token,
            adv_gpu::Buffer,
            u64,
            (u32, u32),
            Vec<windows::CaptureWindow>,
        ),
        Error,
    > {
        self.spans.clear();
        let record = self
            .recorder
            .latest()
            .ok_or_else(|| adv_gpu::Error::Invalid("no presented frame".into()))?;
        let serial = record.frame.serial;
        let canvas = record.frame.canvas;
        let raw_windows: Vec<_> = self
            .windows
            .placed(&record.frame)
            .map(|(at, window)| (at, window.clone()))
            .collect();
        let separate = record
            .plan
            .layers
            .video
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let (base, rotation) =
            if let Some(retained) = self.retained.as_ref().filter(|r| r.canvas == canvas) {
                (retained.image.clone(), Rotation::None)
            } else {
                (
                    shown(&self.screen, LayerId::Base).unwrap().image().clone(),
                    buffer_rotation(record),
                )
            };
        let videos = self
            .video
            .iter()
            .filter(|v| separate.contains(&v.id))
            .map(Video::retained)
            .collect::<Vec<_>>();
        for v in &videos {
            self.video_pipeline(v, false, adv_gpu::present::COLOR_FORMAT)?;
        }
        let size = adv_gpu::Extent {
            width: canvas.0,
            height: canvas.1,
            depth_or_layers: 1,
        };
        let target = self.device.create_image(&adv_gpu::resource::ImageDesc {
            dimension: adv_gpu::resource::Dimension::D2,
            size,
            format: adv_gpu::present::COLOR_FORMAT,
            mips: 1,
            samples: 1,
            usage: adv_gpu::resource::Usage::COLOR | adv_gpu::resource::Usage::COPY_SRC,
            view_formats: &[],
            label: "capture canvas",
        })?;
        let buffer = self.device.create_buffer(&adv_gpu::resource::BufferDesc {
            size: u64::from(canvas.0) * u64::from(canvas.1) * 4,
            usage: adv_gpu::resource::BufferUsage::COPY_DST,
            memory: adv_gpu::resource::Memory::Readback,
            label: "capture readback",
        })?;
        let tiles = Tiles {
            size: canvas,
            rects: vec![Rect {
                x: 0,
                y: 0,
                w: canvas.0,
                h: canvas.1,
            }],
        };
        let mut encoder = queue.encoder("capture");
        {
            let mut pass = encoder.render_pass(&adv_gpu::RenderPassDesc {
                colors: [adv_gpu::encode::ColorAttachment {
                    view: target.view(),
                    load: adv_gpu::encode::Load::DontCare,
                    store: adv_gpu::encode::Store::Store,
                    resolve: None,
                }]
                .into_iter()
                .collect(),
                depth_stencil: None,
                area: tiles.rects[0].into(),
                timestamps: None,
                label: "capture canvas",
            });
            self.spans.extend(output::encode(
                &mut pass,
                output::Source::Retained {
                    view: base.view(),
                    canvas,
                    rotation,
                },
                size,
                Transform {
                    rotation: Rotation::None,
                    dst: tiles.rects[0],
                },
                Scale::Integer { x: 1, y: 1 },
                &tiles,
                (&self.pipelines.output, &mut self.ring),
            )?);
            for v in &videos {
                self.draw_video(&mut pass, &target, None, v, &tiles)?;
            }
        }
        let mut shown_windows = Vec::with_capacity(raw_windows.len());
        let mut window_targets = Vec::new();
        for (at, window) in raw_windows {
            match window.pixels {
                windows::WindowPixels::Software(pixels) => {
                    shown_windows.push(windows::CaptureWindow {
                        at,
                        size: window.size,
                        layered: window.layered,
                        pixels: windows::CapturePixels::Software(pixels),
                    });
                }
                windows::WindowPixels::Gpu(source) => {
                    let (w, h) = window.size;
                    let win_extent = adv_gpu::Extent {
                        width: w,
                        height: h,
                        depth_or_layers: 1,
                    };
                    let win_target = self.device.create_image(&adv_gpu::resource::ImageDesc {
                        dimension: adv_gpu::resource::Dimension::D2,
                        size: win_extent,
                        format: adv_gpu::present::COLOR_FORMAT,
                        mips: 1,
                        samples: 1,
                        usage: adv_gpu::resource::Usage::COLOR | adv_gpu::resource::Usage::COPY_SRC,
                        view_formats: &[],
                        label: "capture window",
                    })?;
                    let win_buffer = self.device.create_buffer(&adv_gpu::resource::BufferDesc {
                        size: u64::from(w) * u64::from(h) * 4,
                        usage: adv_gpu::resource::BufferUsage::COPY_DST,
                        memory: adv_gpu::resource::Memory::Readback,
                        label: "capture window readback",
                    })?;
                    let whole = Rect { x: 0, y: 0, w, h };
                    let win_tiles = Tiles {
                        size: (w, h),
                        rects: vec![whole],
                    };
                    {
                        let mut pass = encoder.render_pass(&adv_gpu::RenderPassDesc {
                            colors: [adv_gpu::encode::ColorAttachment {
                                view: win_target.view(),
                                load: adv_gpu::encode::Load::DontCare,
                                store: adv_gpu::encode::Store::Store,
                                resolve: None,
                            }]
                            .into_iter()
                            .collect(),
                            depth_stencil: None,
                            area: whole.into(),
                            timestamps: None,
                            label: "capture window",
                        });
                        self.spans.extend(output::encode(
                            &mut pass,
                            output::Source::Image(source.view()),
                            win_extent,
                            Transform {
                                rotation: Rotation::None,
                                dst: whole,
                            },
                            Scale::Integer { x: 1, y: 1 },
                            &win_tiles,
                            (&self.pipelines.output, &mut self.ring),
                        )?);
                    }
                    encoder.copy_image_to_buffer(
                        adv_gpu::encode::ImageCopy {
                            image: &win_target,
                            mip: 0,
                            layer: 0,
                            origin: (0, 0, 0),
                        },
                        adv_gpu::encode::BufferCopy {
                            buffer: &win_buffer,
                            offset: 0,
                            row_pitch: w * 4,
                            rows: h,
                        },
                        win_extent,
                    );
                    window_targets.push(win_target);
                    shown_windows.push(windows::CaptureWindow {
                        at,
                        size: window.size,
                        layered: window.layered,
                        pixels: windows::CapturePixels::Readback(win_buffer),
                    });
                }
            }
        }
        for span in self.spans.drain(..) {
            encoder.retain(span);
        }
        encoder.copy_image_to_buffer(
            adv_gpu::encode::ImageCopy {
                image: &target,
                mip: 0,
                layer: 0,
                origin: (0, 0, 0),
            },
            adv_gpu::encode::BufferCopy {
                buffer: &buffer,
                offset: 0,
                row_pitch: canvas.0 * 4,
                rows: canvas.1,
            },
            size,
        );
        let _ = window_targets;
        Ok((
            queue.submit(encoder)?,
            buffer,
            serial,
            canvas,
            shown_windows,
        ))
    }
}

/// The image `layer` shows: its newest attached one.
fn shown(screen: &[(u64, AcquiredImage)], layer: LayerId) -> Option<&PresentImage> {
    screen
        .iter()
        .filter(|(_, a)| a.layer == layer)
        .max_by_key(|(serial, _)| *serial)
        .map(|(_, a)| &a.image)
}

fn video_image<'a>(
    leases: &'a HashMap<u64, PresentImage>,
    screen: &'a [(u64, AcquiredImage)],
    id: u64,
) -> &'a PresentImage {
    leases
        .get(&id)
        .or_else(|| shown(screen, LayerId::Video(id)))
        .expect("retained decoder lease")
}

fn buffer_rotation(record: &PresentRecord) -> Rotation {
    if record.plan.layers.base.rotation == Rotation::None {
        record.settings.rotation
    } else {
        Rotation::None
    }
}

fn stage_target(stage: &Stage) -> (PoolId, &Tiles) {
    match stage {
        Stage::Ingest { into, tiles }
        | Stage::Dedither { into, tiles, .. }
        | Stage::Video { into, tiles, .. }
        | Stage::Upscale { into, tiles, .. }
        | Stage::Output { into, tiles, .. } => (*into, tiles),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    type SpawnedBuilds = Arc<Mutex<Vec<(Upscaler, (u32, u32))>>>;

    struct TestController {
        active: Arc<AtomicUsize>,
        max_concurrent: Arc<AtomicUsize>,
        spawned: SpawnedBuilds,
        gates: Arc<Mutex<VecDeque<mpsc::SyncSender<()>>>>,
        finished: Arc<Mutex<VecDeque<mpsc::Receiver<()>>>>,
    }

    impl TestController {
        fn release_next(&self) {
            let gate = self
                .gates
                .lock()
                .unwrap()
                .pop_front()
                .expect("in-flight build gate");
            let done = self
                .finished
                .lock()
                .unwrap()
                .pop_front()
                .expect("in-flight build completion");
            gate.send(()).unwrap();
            done.recv_timeout(Duration::from_secs(30))
                .expect("build thread finished");
        }
    }

    fn setup_display(upscaler: Upscaler) -> (Device, Queue, Display, TestController) {
        let (device, queue) = Device::open(&adv_gpu::queue::DeviceOptions {
            software: !cfg!(any(target_vendor = "apple", target_os = "android")),
            validation: !cfg!(target_os = "android"),
            disable: adv_gpu::Modern::from_test_env(),
            ..Default::default()
        })
        .unwrap();
        let caps = CompositorCaps {
            fractional_crops: !cfg!(target_os = "android"),
            scales: true,
            nearest: true,
            rotates: false,
            yuv_layers: true,
            solid_color_layers: true,
            damage_hints: true,
            presentable_compressed: false,
            tile: (16, 16),
            warm_buffers: 0,
        };
        let settings = Settings {
            placement: Placement::Fit,
            scale: 1.,
            view: (128, 96),
            rotation: Rotation::None,
            upscaler,
            background: [0.; 3],
            dedither: false,
            profile: Default::default(),
            damage_overlay: false,
        };
        let mut display = Display::new(
            device.clone(),
            Box::new(HeadlessCompositor::new(caps)),
            settings,
        )
        .unwrap();

        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let spawned = Arc::new(Mutex::new(Vec::new()));
        let gates = Arc::new(Mutex::new(VecDeque::new()));
        let finished = Arc::new(Mutex::new(VecDeque::new()));

        let controller = TestController {
            active: active.clone(),
            max_concurrent: max_concurrent.clone(),
            spawned: spawned.clone(),
            gates: gates.clone(),
            finished: finished.clone(),
        };

        display.upscale_spawner = Some(Box::new(move |dev, key, _half, wake| {
            let (gate_tx, gate_rx) = mpsc::sync_channel::<()>(1);
            let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
            let (send, result) = mpsc::sync_channel(1);
            gates.lock().unwrap().push_back(gate_tx);
            finished.lock().unwrap().push_back(done_rx);
            spawned.lock().unwrap().push(key);
            let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_concurrent.fetch_max(now_active, Ordering::SeqCst);
            let active = active.clone();
            std::thread::Builder::new()
                .name("adv-upscale-build-test".into())
                .spawn(move || {
                    let _ = gate_rx.recv();
                    let built = Upscaled::new(&dev, key.0, key.1, false, None);
                    active.fetch_sub(1, Ordering::SeqCst);
                    let _ = send.send(built);
                    if let Some(wake) = wake {
                        wake();
                    }
                    let _ = done_tx.send(());
                })?;
            Ok(result)
        }));

        (device, queue, display, controller)
    }

    // spec: HOST-VIEW-7
    #[test]
    fn upscale_alternating_sizes_coalesce_to_latest_and_never_overlap_builds() {
        let (_device, mut queue, mut display, ctl) = setup_display(Upscaler::Anime4k);

        assert_eq!(display.upscaler(Upscaler::Anime4k, (64, 48)), Upscaler::Off);
        assert_eq!(ctl.active.load(Ordering::SeqCst), 1);
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(
            *ctl.spawned.lock().unwrap(),
            vec![(Upscaler::Anime4k, (64, 48))]
        );

        // Rapidly alternate canvas sizes while the first build is still running.
        for size in [(80, 60), (96, 72), (80, 60), (128, 96), (112, 84)] {
            assert_eq!(display.upscaler(Upscaler::Anime4k, size), Upscaler::Off);
            assert_eq!(ctl.active.load(Ordering::SeqCst), 1);
            assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
            assert_eq!(ctl.spawned.lock().unwrap().len(), 1);
        }
        assert_eq!(
            display.pending_upscale,
            Some((Upscaler::Anime4k, (112, 84)))
        );
        assert!(display.building.as_ref().unwrap().cancelled);

        // Complete the stale first build: it must be discarded and trigger at most
        // one new build for the latest coalesced key.
        ctl.release_next();
        assert!(!display.install(&mut queue).unwrap());
        assert!(display.upscaled.is_none());
        assert!(display.pending_upscale.is_none());
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(
            *ctl.spawned.lock().unwrap(),
            vec![
                (Upscaler::Anime4k, (64, 48)),
                (Upscaler::Anime4k, (112, 84))
            ]
        );

        // Complete the coalesced build: it installs cleanly.
        ctl.release_next();
        assert!(display.install(&mut queue).unwrap());
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(
            display.upscaler(Upscaler::Anime4k, (112, 84)),
            Upscaler::Anime4k
        );
    }

    // spec: HOST-VIEW-7
    #[test]
    fn upscale_off_clears_pending_and_discards_inflight_without_overlapping() {
        let (_device, mut queue, mut display, ctl) = setup_display(Upscaler::Anime4k);

        assert_eq!(display.upscaler(Upscaler::Anime4k, (64, 48)), Upscaler::Off);
        assert_eq!(display.upscaler(Upscaler::Anime4k, (80, 60)), Upscaler::Off);
        assert_eq!(display.pending_upscale, Some((Upscaler::Anime4k, (80, 60))));

        // Turning the upscaler off clears the pending slot without dropping the
        // in-flight guard, preventing overlapping builds if toggled back on.
        let mut off_settings = display.settings.clone();
        off_settings.upscaler = Upscaler::Off;
        display.settings(&mut queue, off_settings).unwrap();
        assert!(display.pending_upscale.is_none());
        assert!(display.upscaled.is_none());
        assert!(display.building.as_ref().unwrap().cancelled);

        // Re-enabling a different choice while build #1 still runs must queue, not spawn.
        display.settings.upscaler = Upscaler::Cunny;
        assert_eq!(display.upscaler(Upscaler::Cunny, (96, 72)), Upscaler::Off);
        assert_eq!(ctl.spawned.lock().unwrap().len(), 1);
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(display.pending_upscale, Some((Upscaler::Cunny, (96, 72))));

        // Turning off again clears pending_upscale; when build #1 finishes,
        // nothing is installed and no follow-up build spawns.
        display.settings.upscaler = Upscaler::Off;
        assert_eq!(display.upscaler(Upscaler::Off, (96, 72)), Upscaler::Off);
        assert!(display.pending_upscale.is_none());

        ctl.release_next();
        assert!(!display.install(&mut queue).unwrap());
        assert!(display.upscaled.is_none());
        assert!(display.building.is_none());
        assert!(display.pending_upscale.is_none());
        assert_eq!(ctl.spawned.lock().unwrap().len(), 1);
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
    }

    // spec: HOST-VIEW-7
    #[test]
    fn upscale_returning_to_inflight_key_uncancels_without_respawning() {
        let (_device, mut queue, mut display, ctl) = setup_display(Upscaler::Anime4k);

        assert_eq!(display.upscaler(Upscaler::Anime4k, (64, 48)), Upscaler::Off);
        assert_eq!(display.upscaler(Upscaler::Anime4k, (80, 60)), Upscaler::Off);
        assert!(display.building.as_ref().unwrap().cancelled);
        assert_eq!(display.pending_upscale, Some((Upscaler::Anime4k, (80, 60))));

        // Returning to the in-flight key before it completes reuses it directly.
        assert_eq!(display.upscaler(Upscaler::Anime4k, (64, 48)), Upscaler::Off);
        assert!(!display.building.as_ref().unwrap().cancelled);
        assert!(display.pending_upscale.is_none());
        assert_eq!(ctl.spawned.lock().unwrap().len(), 1);

        ctl.release_next();
        assert!(display.install(&mut queue).unwrap());
        assert_eq!(
            display.upscaler(Upscaler::Anime4k, (64, 48)),
            Upscaler::Anime4k
        );
        assert_eq!(ctl.spawned.lock().unwrap().len(), 1);
        assert_eq!(ctl.max_concurrent.load(Ordering::SeqCst), 1);
    }
}
