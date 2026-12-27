//! On-demand super-resolution for low-resolution library covers.
//!
//! Original covers in `<app_data_dir>/covers/` stay untouched; upscaled copies
//! are cached under `<app_data_dir>/covers/upscaled/<filter>/` and served via
//! the `cover` protocol. A single background worker shares the display models
//! and drops its GPU device after an idle timeout or while a game runs.

use crate::covers;
use crate::game_storage::Activity;
use adv_display::plan::Upscaler;
use adv_display::stages::fdat::{self, Fdat4x, FdatModelSpec, FdatUpscaler};
use adv_display::stages::upscale::StillUpscaler;
use adv_gpu::queue::DeviceOptions;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State};

pub(crate) const MODELS_DIR: &str = "models";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FdatFamily {
    Denoise,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CoverEngine {
    Display(Upscaler),
    Fdat(FdatFamily),
}

/// Resolution thresholds below which automatic cover upscaling runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) enum Threshold {
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "all")]
    All,
}

const MIN_EDGE: u32 = 16;
/// Safety ceiling on input longest edge (2x output stays <= 5120px).
const MAX_INPUT_EDGE: u32 = 2560;
const MAX_PENDING: usize = 16;
const IDLE_TIMEOUT: Duration = Duration::from_secs(8);
const JPEG_QUALITIES: &[u8] = &[92, 85, 78, 72];
const FDAT_4X_UNKNOWN: u8 = 0;
const FDAT_4X_ALLOWED: u8 = 1;
const FDAT_4X_CAPPED_2X: u8 = 2;
/// Demote automatic FDAT 4× to 2× when a 4× upscale exceeds this wall duration.
const FDAT_4X_MAX_DURATION: Duration = Duration::from_secs(10);
/// Demote automatic FDAT 4× to 2× when inference exceeds 20 µs per latent pixel
/// (~2.0 s per 100k latent pixels, i.e. >= 9 s for a 4× 801×560 cover).
const FDAT_MAX_MICROS_PER_LATENT_PX: u128 = 20;
const FDAT_MIN_LATENT_PX_FOR_RATE_CHECK: u64 = 25_000;

// Cache hardware and throughput separately. Low power, thermal pressure and
// memory headroom are transient and must never disable a later eligible job.
static FDAT_4X_HARDWARE: OnceLock<Fdat4x> = OnceLock::new();
static FDAT_4X_STATE: AtomicU8 = AtomicU8::new(FDAT_4X_UNKNOWN);

fn eligible_4x(hardware: Fdat4x, rate: u8) -> bool {
    match hardware {
        Fdat4x::Disabled => false,
        Fdat4x::Measure2x => rate == FDAT_4X_ALLOWED,
        Fdat4x::Ready => rate != FDAT_4X_CAPPED_2X,
    }
}

fn fdat_4x_cached_state() -> Option<bool> {
    let rate = FDAT_4X_STATE.load(Ordering::Relaxed);
    if cfg!(target_os = "android") || rate == FDAT_4X_CAPPED_2X {
        return Some(false);
    }
    FDAT_4X_HARDWARE.get().map(|&hw| eligible_4x(hw, rate))
}

#[cfg(target_os = "ios")]
fn ipad_has_headroom() -> bool {
    use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
    unsafe extern "C" {
        fn os_proc_available_memory() -> usize;
    }
    let info = NSProcessInfo::processInfo();
    // Leave room for the compact Metal buffers, decoded pixels, JPEG output
    // and the webview. Check the app's current allowance, not installed RAM.
    !info.isLowPowerModeEnabled()
        && matches!(info.thermalState(), NSProcessInfoThermalState::Nominal | NSProcessInfoThermalState::Fair)
        // SAFETY: this system query takes no arguments and is available since iOS 13.
        && unsafe { os_proc_available_memory() } >= 512 * 1024 * 1024
}

fn fdat_4x_allowed() -> bool {
    #[cfg(target_os = "ios")]
    if !ipad_has_headroom() {
        return false;
    }
    fdat_4x_cached_state().unwrap_or_else(|| {
        let hw = *FDAT_4X_HARDWARE.get_or_init(fdat::probe_4x);
        eligible_4x(hw, FDAT_4X_STATE.load(Ordering::Relaxed))
    })
}

fn demote_fdat_to_2x() {
    FDAT_4X_STATE.store(FDAT_4X_CAPPED_2X, Ordering::Relaxed);
}

fn latent_pixels(w: u32, h: u32, scale: u32) -> u64 {
    if scale == 2 {
        u64::from(w).div_ceil(2) * u64::from(h).div_ceil(2)
    } else {
        u64::from(w) * u64::from(h)
    }
}

pub(crate) fn fdat_run_too_slow_for_4x(w: u32, h: u32, scale: u32, elapsed: Duration) -> bool {
    if scale >= 4 && elapsed >= FDAT_4X_MAX_DURATION {
        return true;
    }
    let latent_px = latent_pixels(w, h, scale);
    if latent_px < FDAT_MIN_LATENT_PX_FOR_RATE_CHECK {
        return false;
    }
    elapsed.as_micros() > u128::from(latent_px) * FDAT_MAX_MICROS_PER_LATENT_PX
}

pub(crate) fn parse_threshold(name: Option<&str>) -> Result<Threshold, String> {
    match name.unwrap_or("1080p") {
        "720p" => Ok(Threshold::P720),
        "1080p" => Ok(Threshold::P1080),
        "1440p" => Ok(Threshold::P1440),
        "all" | "force" => Ok(Threshold::All),
        other => Err(format!("unknown cover upscaling threshold: {other}")),
    }
}

pub(crate) fn needs_upscale(width: u32, height: u32, threshold: Threshold) -> bool {
    let short = width.min(height);
    let long = width.max(height);
    if short < MIN_EDGE || long > MAX_INPUT_EDGE {
        return false;
    }
    match threshold {
        Threshold::P720 => short < 720 && long < 1280,
        Threshold::P1080 => short < 1080 && long < 1920,
        Threshold::P1440 => short < 1440 && long < 2560,
        Threshold::All => true,
    }
}

pub(crate) fn fdat_prefers_4x(width: u32, height: u32, threshold: Threshold) -> bool {
    let long = width.max(height);
    if long > 1024 {
        return false;
    }
    let (w2, h2) = (width * 2, height * 2);
    let (target_long, target_short) = match threshold {
        Threshold::P720 => (1280, 720),
        Threshold::P1080 => (1920, 1080),
        Threshold::P1440 | Threshold::All => (2560, 1440),
    };
    w2.max(h2) < target_long || w2.min(h2) < target_short
}

fn fdat_spec(family: FdatFamily, use_4x: bool) -> FdatModelSpec {
    match (family, use_4x) {
        (FdatFamily::Denoise, false) => fdat::ILLUSTRATION_JANAI_V3_DENOISE,
        (FdatFamily::Denoise, true) => fdat::ILLUSTRATION_JANAI_V3_DENOISE_4X,
        (FdatFamily::Detail, false) => fdat::ILLUSTRATION_JANAI_V3_DETAIL,
        (FdatFamily::Detail, true) => fdat::ILLUSTRATION_JANAI_V3_DETAIL_4X,
    }
}

fn parse_filter(name: &str) -> Result<(&'static str, CoverEngine), String> {
    match name {
        "anime4k" => Ok(("anime4k", CoverEngine::Display(Upscaler::Anime4k))),
        "cunny" => Ok(("cunny", CoverEngine::Display(Upscaler::Cunny))),
        "artcnn" => Ok(("artcnn", CoverEngine::Display(Upscaler::Artcnn))),
        "k7" => Ok(("k7", CoverEngine::Display(Upscaler::K7))),
        "fdat-denoise" => Ok(("fdat-denoise", CoverEngine::Fdat(FdatFamily::Denoise))),
        "fdat-detail" => Ok(("fdat-detail", CoverEngine::Fdat(FdatFamily::Detail))),
        _ => Err(format!("unknown cover upscaling filter: {name}")),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn verify_fdat_bytes(bytes: &[u8], spec: FdatModelSpec) -> bool {
    bytes.len() as u64 == spec.uncompressed_bytes && sha256_hex(bytes) == spec.sha256
}

fn ensure_fdat_model(app_data_dir: &Path, spec: FdatModelSpec) -> Result<Vec<u8>, String> {
    let dir = app_data_dir.join(MODELS_DIR);
    let target = dir.join(spec.filename);
    if let Ok(existing) = fs::read(&target)
        && verify_fdat_bytes(&existing, spec)
    {
        return Ok(existing);
    }

    let builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("hitode-launcher");
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(crate::metadata::system_certificates()?);
    let client = builder
        .build()
        .map_err(|e| format!("failed to build model download client: {e}"))?;
    let range = format!("bytes={}-{}", spec.deflate_start, spec.deflate_end);
    let resp = client
        .get(spec.zip_url)
        .header(reqwest::header::RANGE, range)
        .send()
        .map_err(|e| format!("failed to download cover upscaling model: {e}"))?;
    let status = resp.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
        return Err(format!(
            "cover upscaling model download failed with HTTP {}",
            status.as_u16()
        ));
    }
    let body = resp
        .bytes()
        .map_err(|e| format!("failed to read model download body: {e}"))?;
    let expected_comp = (spec.deflate_end - spec.deflate_start + 1) as usize;
    let compressed = if status == reqwest::StatusCode::PARTIAL_CONTENT {
        if body.len() != expected_comp {
            return Err("downloaded model range size mismatch".into());
        }
        &body[..]
    } else {
        let start = spec.deflate_start as usize;
        let end = spec.deflate_end as usize + 1;
        body.get(start..end)
            .ok_or("downloaded model archive shorter than expected")?
    };
    let raw = miniz_oxide::inflate::decompress_to_vec(compressed)
        .map_err(|e| format!("failed to decompress cover upscaling model: {e:?}"))?;
    if !verify_fdat_bytes(&raw, spec) {
        return Err("cover upscaling model checksum verification failed".into());
    }

    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "ios")]
    crate::game_storage::exclude_from_backup(&dir);
    write_cache_file(&target, &raw)
        .map_err(|e| format!("failed to cache cover upscaling model: {e}"))?;
    Ok(raw)
}

fn white(value: u8, alpha: u8) -> u8 {
    (255 - ((255 - u32::from(value)) * u32::from(alpha) + 127) / 255) as u8
}

fn pixels_to_rgb8(
    pixels: &[u8],
    width: usize,
    height: usize,
    channels: usize,
) -> Result<Vec<u8>, String> {
    if pixels.len() != width * height * channels {
        return Err("Invalid cover image data".into());
    }
    if channels == 3 {
        return Ok(pixels.to_vec());
    }
    let mut rgb = Vec::with_capacity(width * height * 3);
    for px in pixels.chunks_exact(channels) {
        match *px {
            [g] => rgb.extend_from_slice(&[g, g, g]),
            [g, a] => {
                let c = white(g, a);
                rgb.extend_from_slice(&[c, c, c]);
            }
            [r, g, b, a] => rgb.extend_from_slice(&[white(r, a), white(g, a), white(b, a)]),
            _ => return Err("Unsupported cover pixel format".into()),
        }
    }
    Ok(rgb)
}

fn decode_rgb8(
    mime: &str,
    bytes: &[u8],
    threshold: Threshold,
) -> Result<(u32, u32, Vec<u8>), String> {
    match mime {
        "image/jpeg" => {
            use jpeg_decoder::{CodingProcess, Decoder, PixelFormat};
            let mut decoder = Decoder::new(bytes);
            decoder.read_info().map_err(|e| e.to_string())?;
            let info = decoder.info().ok_or("Invalid JPEG cover")?;
            let (w, h) = (u32::from(info.width), u32::from(info.height));
            if !needs_upscale(w, h, threshold) {
                return Err("Cover does not require upscaling".into());
            }
            if !matches!(info.pixel_format, PixelFormat::RGB24 | PixelFormat::L8)
                || info.coding_process == CodingProcess::Lossless
            {
                return Err("Unsupported JPEG cover format".into());
            }
            decoder.set_max_decoding_buffer_size(32 * 1024 * 1024);
            let pixels = decoder.decode().map_err(|e| e.to_string())?;
            let rgb = pixels_to_rgb8(
                &pixels,
                w as usize,
                h as usize,
                info.pixel_format.pixel_bytes(),
            )?;
            Ok((w, h, rgb))
        }
        "image/png" => {
            let mut decoder = png::Decoder::new_with_limits(
                Cursor::new(bytes),
                png::Limits {
                    bytes: 12 * 1024 * 1024,
                },
            );
            decoder.set_ignore_iccp_chunk(true);
            decoder.set_ignore_text_chunk(true);
            decoder.set_transformations(png::Transformations::normalize_to_color8());
            let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
            let info = reader.info();
            if info.animation_control.is_some() {
                return Err("Animated PNG covers are not upscaled".into());
            }
            let (w, h) = (info.width, info.height);
            if !needs_upscale(w, h, threshold) {
                return Err("Cover does not require upscaling".into());
            }
            let channels = reader.output_color_type().0.samples();
            let len = reader
                .output_buffer_size()
                .filter(|&n| n <= 32 * 1024 * 1024)
                .ok_or("Cover exceeds decoder budget")?;
            let mut pixels = vec![0u8; len];
            let frame = reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
            let rgb = pixels_to_rgb8(
                &pixels[..frame.buffer_size()],
                w as usize,
                h as usize,
                channels,
            )?;
            Ok((w, h, rgb))
        }
        "image/webp" => {
            let mut decoder =
                image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
            if decoder.is_animated() {
                return Err("Animated WebP covers are not upscaled".into());
            }
            let (w, h) = decoder.dimensions();
            if !needs_upscale(w, h, threshold) {
                return Err("Cover does not require upscaling".into());
            }
            let channels = if decoder.has_alpha() { 4 } else { 3 };
            let mut pixels = vec![0u8; (w as usize) * (h as usize) * channels];
            decoder.read_image(&mut pixels).map_err(|e| e.to_string())?;
            let rgb = pixels_to_rgb8(&pixels, w as usize, h as usize, channels)?;
            Ok((w, h, rgb))
        }
        _ => Err("Unsupported cover format".into()),
    }
}

fn encode_jpeg(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let w = u16::try_from(width).map_err(|_| "Upscaled cover width overflow")?;
    let h = u16::try_from(height).map_err(|_| "Upscaled cover height overflow")?;
    for &quality in JPEG_QUALITIES {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, quality)
            .encode(rgb, w, h, jpeg_encoder::ColorType::Rgb)
            .map_err(|e| e.to_string())?;
        if out.len() <= covers::MAX_COVER_BYTES {
            covers::validate("image/jpeg", &out)?;
            return Ok(out);
        }
    }
    Err("Upscaled cover exceeds size limit".into())
}

fn store_upscaled(
    app_data_dir: &Path,
    filter: &str,
    cache_name: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let Some(target) = covers::upscaled_path(app_data_dir, filter, cache_name) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid upscaled cover path",
        ));
    };
    let dir = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing cache directory"))?;
    fs::create_dir_all(dir)?;
    #[cfg(target_os = "ios")]
    if let Some(root) = dir.parent() {
        crate::game_storage::exclude_from_backup(root);
    }
    write_cache_file(&target, bytes)
}

fn write_cache_file(target: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let tmp = target.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let write = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, target));
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

fn cached_url(
    app_data_dir: &Path,
    original_name: &str,
    filter: &str,
    min_width: u32,
    min_height: u32,
) -> Option<String> {
    let cache_name = covers::upscaled_cache_name(original_name)?;
    let path = covers::upscaled_path(app_data_dir, filter, &cache_name)?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > covers::MAX_COVER_BYTES as u64 {
        return None;
    }
    let size = imagesize::size(&path).ok()?;
    if (size.width as u32) < min_width || (size.height as u32) < min_height {
        return None;
    }
    versioned_url(filter, &cache_name, size.width, &meta)
}

// The webview caches cover URLs as immutable. A same-size rebuild needs a new URL.
fn versioned_url(filter: &str, name: &str, width: usize, meta: &fs::Metadata) -> Option<String> {
    let version = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |age| age.as_nanos());
    covers::upscaled_url_for(filter, name).map(|url| format!("{url}?w={width}&v={version}"))
}

fn desired_scale(engine: CoverEngine, w: u32, h: u32, threshold: Threshold, allow_4x: bool) -> u32 {
    match engine {
        CoverEngine::Display(_) => 2,
        CoverEngine::Fdat(_) => {
            if allow_4x && fdat_prefers_4x(w, h, threshold) {
                4
            } else {
                2
            }
        }
    }
}

enum FdatRunError {
    Gpu(String),
    Model(String),
}

impl FdatRunError {
    fn into_message(self) -> String {
        match self {
            Self::Gpu(msg) | Self::Model(msg) => msg,
        }
    }
}

// This cache contains driver binaries only. Both JaNai families use the
// same kernels. The GPU backend checks the device and driver identifiers.
#[cfg(any(target_os = "android", test))]
const MAX_PIPELINE_BYTES: usize = 16 * 1024 * 1024;

#[cfg(any(target_os = "android", test))]
fn read_pipeline_data(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    fs::File::open(path)
        .ok()?
        .take((MAX_PIPELINE_BYTES + 33) as u64)
        .read_to_end(&mut data)
        .ok()?;
    let n = data.len().checked_sub(32)?;
    if !(1..=MAX_PIPELINE_BYTES).contains(&n) || Sha256::digest(&data[..n])[..] != data[n..] {
        return None;
    }
    data.truncate(n);
    Some(data)
}

#[cfg(any(target_os = "android", test))]
fn save_pipeline_data(path: &Path, mut data: Vec<u8>, previous: &[u8]) {
    if data.is_empty() || data.len() > MAX_PIPELINE_BYTES || data == previous {
        return;
    }
    let digest = Sha256::digest(&data);
    data.extend_from_slice(&digest);
    // An unwritable or concurrently cleared cache must not fail the image.
    let _ = write_cache_file(path, &data);
}

fn open_fdat(_dir: &Path, bytes: &[u8]) -> Result<FdatUpscaler, String> {
    #[cfg(target_os = "android")]
    {
        let path = _dir.join(MODELS_DIR).join("fdat-pipelines.bin");
        let previous = read_pipeline_data(&path).unwrap_or_default();
        let cache = adv_gpu::pipeline::PipelineCache::load(&previous);
        let runner = FdatUpscaler::from_safetensors_with_cache(bytes, Some(&cache))?;
        if let Ok(data) = cache.serialize() {
            save_pipeline_data(&path, data, &previous);
        }
        Ok(runner)
    }
    #[cfg(not(target_os = "android"))]
    FdatUpscaler::from_safetensors(bytes)
}

// Large Android Vulkan tiles need about 353 MiB of scratch alone. Read
// current system headroom; missing counters keep the compact default.
#[cfg(any(target_os = "android", test))]
fn has_large_tile_budget(meminfo: &str) -> bool {
    let available_kib = meminfo.lines().find_map(|line| {
        let mut cols = line.strip_prefix("MemAvailable:")?.split_whitespace();
        let n = cols.next()?.parse::<u64>().ok()?;
        (cols.next() == Some("kB")).then_some(n)
    });
    available_kib.is_some_and(|kib| kib >= 2 * 1024 * 1024)
}

fn run_fdat_scale(
    fdat_runner: &mut Option<(&'static str, FdatUpscaler)>,
    app_data_dir: &Path,
    family: FdatFamily,
    use_4x: bool,
    rgb: &[u8],
    w: u32,
    h: u32,
) -> Result<(u32, Vec<u8>), FdatRunError> {
    let spec = fdat_spec(family, use_4x);
    let needs_init = fdat_runner
        .as_ref()
        .is_none_or(|(loaded, _)| *loaded != spec.filename);
    if needs_init {
        *fdat_runner = None;
        let model_bytes = ensure_fdat_model(app_data_dir, spec).map_err(FdatRunError::Model)?;
        let runner = open_fdat(app_data_dir, &model_bytes).map_err(FdatRunError::Gpu)?;
        if !runner.is_accelerated() {
            demote_fdat_to_2x();
            if use_4x {
                return Err(FdatRunError::Gpu(
                    "FDAT cooperative-matrix acceleration unavailable for 4x".into(),
                ));
            }
        }
        *fdat_runner = Some((spec.filename, runner));
    }
    let runner = &mut fdat_runner.as_mut().unwrap().1;
    #[cfg(target_os = "android")]
    runner.set_large_tiles(
        std::fs::read_to_string("/proc/meminfo").is_ok_and(|s| has_large_tile_budget(&s)),
    );
    let runner_scale = runner.scale();
    let started = Instant::now();
    match runner.upscale_rgb8(rgb, w, h) {
        Ok(pixels) => {
            if fdat_run_too_slow_for_4x(w, h, runner_scale, started.elapsed()) {
                demote_fdat_to_2x();
                if runner_scale >= 4 {
                    *fdat_runner = None;
                }
            } else if runner_scale == 2
                && latent_pixels(w, h, runner_scale) >= FDAT_MIN_LATENT_PX_FOR_RATE_CHECK
            {
                let _ = FDAT_4X_STATE.compare_exchange(
                    FDAT_4X_UNKNOWN,
                    FDAT_4X_ALLOWED,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            Ok((runner_scale, pixels))
        }
        Err(error) => {
            *fdat_runner = None;
            Err(FdatRunError::Gpu(format!(
                "FDAT cover upscaling failed: {error}"
            )))
        }
    }
}

#[derive(Clone, Copy)]
struct Request {
    threshold: Threshold,
    refresh: bool,
}

fn process_one(
    upscaler: &mut Option<StillUpscaler>,
    fdat_runner: &mut Option<(&'static str, FdatUpscaler)>,
    app_data_dir: &Path,
    original_name: &str,
    filter_name: &'static str,
    engine: CoverEngine,
    request: Request,
) -> Result<Option<String>, String> {
    let threshold = request.threshold;
    let Some(cache_name) = covers::upscaled_cache_name(original_name) else {
        return Ok(None);
    };
    let Some((mime, bytes)) = covers::read_for_protocol(app_data_dir, original_name) else {
        return Ok(None);
    };
    let Ok(size) = imagesize::blob_size(&bytes) else {
        return Ok(None);
    };
    let (Ok(w), Ok(h)) = (u32::try_from(size.width), u32::try_from(size.height)) else {
        return Ok(None);
    };
    if !needs_upscale(w, h, threshold) {
        return Ok(None);
    }
    let allow_4x = if matches!(engine, CoverEngine::Fdat(_)) && fdat_prefers_4x(w, h, threshold) {
        fdat_4x_allowed()
    } else {
        false
    };
    let scale = desired_scale(engine, w, h, threshold, allow_4x);
    if !request.refresh
        && let Some(url) = cached_url(
            app_data_dir,
            original_name,
            filter_name,
            w * scale,
            h * scale,
        )
    {
        return Ok(Some(url));
    }
    let (w, h, rgb) = decode_rgb8(mime, &bytes, threshold)?;
    let (out_scale, scaled) = match engine {
        CoverEngine::Display(filter) => {
            if upscaler.is_none() {
                *upscaler = Some(
                    StillUpscaler::open(&DeviceOptions::default())
                        .map_err(|e| format!("failed to open GPU for cover upscaling: {e}"))?,
                );
            }
            match upscaler.as_mut().unwrap().upscale_rgb8(filter, w, h, &rgb) {
                Ok(pixels) => (2u32, pixels),
                Err(error) => {
                    *upscaler = None;
                    return Err(format!("cover upscaling failed: {error}"));
                }
            }
        }
        CoverEngine::Fdat(family) => {
            if scale == 4 {
                match run_fdat_scale(fdat_runner, app_data_dir, family, true, &rgb, w, h) {
                    Ok(res) => res,
                    Err(err) => {
                        // Permanently fall back to 2x on GPU/memory/shader failure;
                        // transient download failures still try a cached 2x model
                        // without demoting GPU capability.
                        if matches!(err, FdatRunError::Gpu(_)) {
                            demote_fdat_to_2x();
                        }
                        run_fdat_scale(fdat_runner, app_data_dir, family, false, &rgb, w, h)
                            .map_err(FdatRunError::into_message)?
                    }
                }
            } else {
                run_fdat_scale(fdat_runner, app_data_dir, family, false, &rgb, w, h)
                    .map_err(FdatRunError::into_message)?
            }
        }
    };
    let encoded = encode_jpeg(w * out_scale, h * out_scale, &scaled)?;
    if !fs::symlink_metadata(covers::directory(app_data_dir).join(original_name))
        .is_ok_and(|meta| meta.is_file())
    {
        return Ok(None);
    }
    store_upscaled(app_data_dir, filter_name, &cache_name, &encoded).map_err(|e| e.to_string())?;
    Ok(cached_url(
        app_data_dir,
        original_name,
        filter_name,
        w * out_scale,
        h * out_scale,
    ))
}

type Key = (String, &'static str, bool);
type Reply = Result<Option<String>, String>;

struct Waiters {
    app_data_dir: PathBuf,
    engine: CoverEngine,
    request: Request,
    activity: Activity,
    senders: Vec<mpsc::Sender<Reply>>,
}

struct WorkerState {
    pending: Vec<Key>,
    waiters: HashMap<Key, Waiters>,
    running: bool,
}

struct Worker {
    state: Mutex<WorkerState>,
    wake: Condvar,
}

static WORKER: OnceLock<Worker> = OnceLock::new();

fn worker() -> &'static Worker {
    WORKER.get_or_init(|| Worker {
        state: Mutex::new(WorkerState {
            pending: Vec::new(),
            waiters: HashMap::new(),
            running: false,
        }),
        wake: Condvar::new(),
    })
}

impl Worker {
    fn enqueue(
        &'static self,
        app_data_dir: PathBuf,
        original_name: String,
        filter_name: &'static str,
        engine: CoverEngine,
        request: Request,
        activity: Activity,
    ) -> mpsc::Receiver<Reply> {
        let (tx, rx) = mpsc::channel();
        let key = (original_name, filter_name, request.refresh);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.waiters.get_mut(&key) {
            entry.request.threshold = widen(entry.request.threshold, request.threshold);
            entry.senders.push(tx);
            if let Some(pos) = state.pending.iter().position(|k| k == &key) {
                let item = state.pending.remove(pos);
                state.pending.push(item);
            }
            return rx;
        }
        while state.pending.len() >= MAX_PENDING {
            let dropped = state.pending.remove(0);
            if let Some(entry) = state.waiters.remove(&dropped) {
                for sender in entry.senders {
                    let _ = sender.send(Ok(None));
                }
            }
        }
        state.pending.push(key.clone());
        state.waiters.insert(
            key,
            Waiters {
                app_data_dir,
                engine,
                request,
                activity,
                senders: vec![tx],
            },
        );
        if !state.running {
            state.running = true;
            std::thread::Builder::new()
                .name("cover-upscale".into())
                .spawn(move || self.run())
                .expect("spawn cover-upscale worker");
        } else {
            self.wake.notify_one();
        }
        rx
    }

    fn run(&'static self) {
        let mut upscaler: Option<StillUpscaler> = None;
        let mut fdat_runner: Option<(&'static str, FdatUpscaler)> = None;
        loop {
            let next = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.pending.is_empty() {
                    let (guard, _) = self
                        .wake
                        .wait_timeout(state, IDLE_TIMEOUT)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                    if state.pending.is_empty() {
                        state.running = false;
                        return;
                    }
                }
                let key = state.pending.pop().unwrap();
                let entry = state.waiters.get(&key).unwrap();
                (
                    key,
                    entry.app_data_dir.clone(),
                    entry.engine,
                    entry.request,
                    entry.activity.clone(),
                )
            };
            let (key, app_data_dir, engine, request, activity) = next;
            let reply = if activity.is_busy() {
                upscaler = None;
                fdat_runner = None;
                Ok(None)
            } else {
                process_one(
                    &mut upscaler,
                    &mut fdat_runner,
                    &app_data_dir,
                    &key.0,
                    key.1,
                    engine,
                    request,
                )
            };
            let senders = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .waiters
                    .remove(&key)
                    .map(|e| e.senders)
                    .unwrap_or_default()
            };
            for sender in senders {
                let _ = sender.send(reply.clone());
            }
        }
    }
}

fn widen(a: Threshold, b: Threshold) -> Threshold {
    let rank = |t| match t {
        Threshold::P720 => 0,
        Threshold::P1080 => 1,
        Threshold::P1440 => 2,
        Threshold::All => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}

#[tauri::command]
pub(crate) async fn cover_upscale(
    app: AppHandle,
    activity: State<'_, Activity>,
    cover: String,
    filter: String,
    threshold: Option<String>,
    refresh: Option<bool>,
) -> Result<Option<String>, String> {
    let refresh = refresh.unwrap_or(false);
    let (filter_name, parsed_filter) = parse_filter(&filter)?;
    let parsed_threshold = parse_threshold(threshold.as_deref())?;
    let original_name = covers::normalize_stored(&cover);
    if !covers::valid_name(&original_name) {
        return Ok(None);
    }
    let app_data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let activity = activity.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let orig_path = covers::directory(&app_data_dir).join(&original_name);
        let Ok(meta) = fs::symlink_metadata(&orig_path) else {
            return Ok(None);
        };
        if !meta.is_file() || meta.len() > covers::MAX_COVER_BYTES as u64 {
            return Ok(None);
        }
        let Ok(size) = imagesize::size(&orig_path) else {
            return Ok(None);
        };
        let (Ok(w), Ok(h)) = (u32::try_from(size.width), u32::try_from(size.height)) else {
            return Ok(None);
        };
        if !needs_upscale(w, h, parsed_threshold) {
            return Ok(None);
        }
        // Fast cache check without waking the GPU: if a cached file already meets
        // the highest scale eligible on this device, serve it directly.
        let fast_allow_4x = fdat_4x_cached_state() != Some(false);
        let scale = desired_scale(parsed_filter, w, h, parsed_threshold, fast_allow_4x);
        if !refresh
            && let Some(url) = cached_url(
                &app_data_dir,
                &original_name,
                filter_name,
                w * scale,
                h * scale,
            )
        {
            return Ok(Some(url));
        }
        if activity.is_busy() {
            // While a game runs, prefer an existing 2x cache hit over doing nothing.
            if !refresh
                && scale > 2
                && let Some(url) =
                    cached_url(&app_data_dir, &original_name, filter_name, w * 2, h * 2)
            {
                return Ok(Some(url));
            }
            return Ok(None);
        }
        let rx = worker().enqueue(
            app_data_dir,
            original_name,
            filter_name,
            parsed_filter,
            Request {
                threshold: parsed_threshold,
                refresh,
            },
            activity,
        );
        rx.recv().unwrap_or(Ok(None))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hitode-cover-upscale-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolution_thresholds_check_both_edges() {
        assert!(!needs_upscale(15, 20, Threshold::All));
        assert!(!needs_upscale(3000, 1000, Threshold::All));

        assert!(needs_upscale(800, 600, Threshold::P720));
        assert!(!needs_upscale(1280, 720, Threshold::P720));

        assert!(needs_upscale(400, 560, Threshold::P1080));
        assert!(needs_upscale(1280, 720, Threshold::P1080));
        assert!(needs_upscale(1600, 900, Threshold::P1080));
        assert!(needs_upscale(1000, 1440, Threshold::P1080));
        assert!(needs_upscale(1079, 1919, Threshold::P1080));
        assert!(!needs_upscale(1920, 1080, Threshold::P1080));
        assert!(!needs_upscale(1080, 1500, Threshold::P1080));
        assert!(!needs_upscale(1920, 900, Threshold::P1080));

        assert!(needs_upscale(1920, 1080, Threshold::P1440));
        assert!(!needs_upscale(2560, 1440, Threshold::P1440));

        assert!(needs_upscale(2560, 1440, Threshold::All));
    }

    fn test_jpeg(w: u32, h: u32) -> Vec<u8> {
        let rgb: Vec<u8> = (0..(w * h) as usize)
            .flat_map(|i| {
                [
                    (i % 256) as u8,
                    ((i * 3) % 256) as u8,
                    ((i * 7) % 256) as u8,
                ]
            })
            .collect();
        encode_jpeg(w, h, &rgb).unwrap()
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires a Vulkan device on Windows")]
    fn upscales_caches_and_serves_low_res_cover() {
        let dir = temp_dir("gpu");
        let (w, h) = (32, 24);
        let name = covers::store(&dir, "v17", "image/jpeg", &test_jpeg(w, h)).unwrap();
        let mut upscaler = Some(
            StillUpscaler::open(&DeviceOptions {
                software: !cfg!(any(windows, target_vendor = "apple", target_os = "android")),
                validation: !cfg!(any(windows, target_os = "android")),
                disable: adv_gpu::Modern::from_test_env(),
                ..Default::default()
            })
            .unwrap(),
        );
        let mut fdat_runner = None;
        let url = process_one(
            &mut upscaler,
            &mut fdat_runner,
            &dir,
            &name,
            "anime4k",
            CoverEngine::Display(Upscaler::Anime4k),
            Request {
                threshold: Threshold::P1080,
                refresh: false,
            },
        )
        .unwrap()
        .expect("low-res cover should produce upscaled url");
        assert!(url.contains("/upscaled/anime4k/"));

        let req_path = url
            .split("localhost")
            .nth(1)
            .unwrap()
            .split('?')
            .next()
            .unwrap();
        let (mime, bytes) = covers::read_for_protocol(&dir, req_path).unwrap();
        assert_eq!(mime, "image/jpeg");
        let out_size = imagesize::blob_size(&bytes).unwrap();
        assert_eq!(
            (out_size.width, out_size.height),
            (w as usize * 2, h as usize * 2)
        );

        assert_eq!(
            cached_url(&dir, &name, "anime4k", w * 2, h * 2),
            Some(url.clone())
        );
        let rebuilt = process_one(
            &mut upscaler,
            &mut fdat_runner,
            &dir,
            &name,
            "anime4k",
            CoverEngine::Display(Upscaler::Anime4k),
            Request {
                threshold: Threshold::P1080,
                refresh: true,
            },
        )
        .unwrap()
        .unwrap();
        assert_ne!(url, rebuilt);
        assert_eq!(
            cached_url(&dir, &name, "anime4k", w * 2, h * 2),
            Some(rebuilt)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn serves_cached_cover_without_opening_the_gpu() {
        let dir = temp_dir("cache");
        let name = covers::store(&dir, "v17", "image/jpeg", &test_jpeg(32, 24)).unwrap();
        let cache_name = covers::upscaled_cache_name(&name).unwrap();
        let jpeg = test_jpeg(64, 48);
        store_upscaled(&dir, "anime4k", &cache_name, &jpeg).unwrap();

        let mut upscaler = None;
        let cached = process_one(
            &mut upscaler,
            &mut None,
            &dir,
            &name,
            "anime4k",
            CoverEngine::Display(Upscaler::Anime4k),
            Request {
                threshold: Threshold::P1080,
                refresh: false,
            },
        )
        .unwrap()
        .unwrap();
        assert!(upscaler.is_none());
        let req_path = format!("/upscaled/anime4k/{cache_name}");
        assert!(cached.contains(&format!("{req_path}?w=64&v=")));
        let (mime, bytes) = covers::read_for_protocol(&dir, &req_path).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(bytes, jpeg);

        // Removing the original cover also deletes its upscaled cache.
        covers::remove_if_unused(&dir, &name, &std::collections::HashSet::new());
        assert!(covers::read_for_protocol(&dir, &req_path).is_none());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_fdat_cover_filters() {
        assert_eq!(
            parse_filter("fdat-denoise").unwrap(),
            ("fdat-denoise", CoverEngine::Fdat(FdatFamily::Denoise))
        );
        assert_eq!(
            parse_filter("fdat-detail").unwrap(),
            ("fdat-detail", CoverEngine::Fdat(FdatFamily::Detail))
        );
        assert!(fdat_prefers_4x(801, 560, Threshold::P1080));
        assert!(fdat_prefers_4x(822, 509, Threshold::P1080));
        assert!(fdat_prefers_4x(600, 423, Threshold::P1080));
        assert!(!fdat_prefers_4x(1000, 708, Threshold::P1080));
        assert!(!fdat_prefers_4x(1280, 720, Threshold::P1080));
        assert!(!verify_fdat_bytes(
            b"bad",
            fdat::ILLUSTRATION_JANAI_V3_DENOISE_4X
        ));
    }

    #[test]
    fn four_x_policy_requires_a_fast_sample_on_early_ipads() {
        assert!(!eligible_4x(Fdat4x::Disabled, FDAT_4X_ALLOWED));
        assert!(!eligible_4x(Fdat4x::Measure2x, FDAT_4X_UNKNOWN));
        assert!(eligible_4x(Fdat4x::Measure2x, FDAT_4X_ALLOWED));
        assert!(eligible_4x(Fdat4x::Ready, FDAT_4X_UNKNOWN));
        for hw in [Fdat4x::Ready, Fdat4x::Measure2x] {
            assert!(!eligible_4x(hw, FDAT_4X_CAPPED_2X));
        }
    }

    #[test]
    fn pipeline_data_rejects_corruption_and_truncation() {
        let dir = temp_dir("pipelines");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.bin");
        assert_eq!(read_pipeline_data(&path), None);
        save_pipeline_data(&path, vec![1, 2, 3], &[]);
        assert_eq!(read_pipeline_data(&path), Some(vec![1, 2, 3]));
        let mut stored = fs::read(&path).unwrap();
        stored[0] ^= 1;
        fs::write(&path, &stored).unwrap();
        assert_eq!(read_pipeline_data(&path), None);
        fs::write(&path, &stored[..3]).unwrap();
        assert_eq!(read_pipeline_data(&path), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn large_tiles_require_current_available_memory() {
        assert!(has_large_tile_budget("MemAvailable: 2097152 kB"));
        assert!(!has_large_tile_budget("MemAvailable: 2097151 kB"));
        assert!(!has_large_tile_budget("MemTotal: 8388608 kB"));
        assert!(!has_large_tile_budget("MemAvailable: 8388608 B"));
        assert!(!has_large_tile_budget("MemAvailable: n/a"));
    }

    #[test]
    fn fdat_low_end_falls_back_to_2x() {
        let engine = CoverEngine::Fdat(FdatFamily::Denoise);
        assert_eq!(desired_scale(engine, 801, 560, Threshold::P1080, true), 4);
        assert_eq!(desired_scale(engine, 801, 560, Threshold::P1080, false), 2);
        assert_eq!(desired_scale(engine, 411, 560, Threshold::P1080, false), 2);
        assert_eq!(desired_scale(engine, 1368, 770, Threshold::P1080, true), 2);

        // M4 (~0.46s 2x / ~1.95s 4x) and M1 (~1.0s 2x / ~4.2s 4x) stay on 4x.
        assert!(!fdat_run_too_slow_for_4x(
            801,
            560,
            2,
            Duration::from_millis(460)
        ));
        assert!(!fdat_run_too_slow_for_4x(
            801,
            560,
            4,
            Duration::from_millis(1950)
        ));
        assert!(!fdat_run_too_slow_for_4x(
            801,
            560,
            4,
            Duration::from_millis(4200)
        ));
        assert!(!fdat_run_too_slow_for_4x(
            1438,
            810,
            2,
            Duration::from_millis(2600)
        ));

        // Slow GPUs (>20 us/latent px or >=10s on 4x) demote to 2x.
        assert!(fdat_run_too_slow_for_4x(
            801,
            560,
            2,
            Duration::from_millis(3500)
        ));
        assert!(fdat_run_too_slow_for_4x(
            801,
            560,
            4,
            Duration::from_secs(10)
        ));
        // Tiny images never false-trigger on fixed launch overhead.
        assert!(!fdat_run_too_slow_for_4x(
            64,
            64,
            2,
            Duration::from_millis(300)
        ));
    }
}
