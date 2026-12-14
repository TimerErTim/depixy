use crate::DataError;
use crate::augment::{AugmentConfig, augment_clip};
use crate::cache::read_cached_clip;
use crate::degrade::{DegradeConfig, DegradedClip, degrade_clip};
use crate::discovery::VideoIndex;
use crate::mosaic_detect::{MosaicFilterConfig, is_clip_clean};
use crate::video::{RgbFrame, decode_clip_native, probe_video, sample_clip_start_sec};
use crossbeam_channel::{Receiver, bounded};
use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone)]
pub struct ClipBatchData {
    pub batch_size: usize,
    pub seq_len: usize,
    pub height: usize,
    pub width: usize,
    /// `[B, T, 3, H, W]` row-major, normalized `[0.0, 1.0]`.
    pub inputs: Vec<f32>,
    /// `[B, T, 3, H, W]` row-major, normalized `[0.0, 1.0]`.
    pub targets: Vec<f32>,
    /// `[B, T, 1, H, W]` row-major, values in `[0.0, 1.0]`.
    pub masks: Vec<f32>,
}

impl ClipBatchData {
    pub fn from_degraded_clips(clips: &[DegradedClip]) -> Result<Self, DataError> {
        if clips.is_empty() {
            return Err(DataError::InvalidConfig(
                "cannot build ClipBatchData from empty clip slice".to_string(),
            ));
        }

        let batch_size = clips.len();
        let seq_len = clips[0].targets.len();
        if seq_len == 0 {
            return Err(DataError::InvalidConfig(
                "clip seq_len must be > 0".to_string(),
            ));
        }

        let height = clips[0].targets[0].height as usize;
        let width = clips[0].targets[0].width as usize;
        if height == 0 || width == 0 {
            return Err(DataError::InvalidConfig(
                "clip frame dimensions must be > 0".to_string(),
            ));
        }

        let hw = height * width;
        let mut inputs = vec![0.0f32; batch_size * seq_len * 3 * hw];
        let mut targets = vec![0.0f32; batch_size * seq_len * 3 * hw];
        let mut masks = vec![0.0f32; batch_size * seq_len * hw];

        for (b, clip) in clips.iter().enumerate() {
            if clip.inputs.len() != seq_len
                || clip.targets.len() != seq_len
                || clip.masks.len() != seq_len
            {
                return Err(DataError::InvalidConfig(
                    "inconsistent seq_len across batch clips".to_string(),
                ));
            }
            for t in 0..seq_len {
                let in_frame = &clip.inputs[t];
                let tgt_frame = &clip.targets[t];
                let mask_frame = &clip.masks[t];
                if in_frame.width as usize != width
                    || in_frame.height as usize != height
                    || tgt_frame.width as usize != width
                    || tgt_frame.height as usize != height
                    || mask_frame.len() != hw
                {
                    return Err(DataError::InvalidConfig(
                        "inconsistent frame dimensions across batch clips".to_string(),
                    ));
                }

                let rgb_base = (b * seq_len + t) * 3 * hw;
                let mask_base = (b * seq_len + t) * hw;

                for y in 0..height {
                    for x in 0..width {
                        let px_idx = y * width + x;
                        let rgb_idx = px_idx * 3;
                        for c in 0..3 {
                            let dst = rgb_base + c * hw + px_idx;
                            inputs[dst] = f32::from(in_frame.data[rgb_idx + c]) / 255.0;
                            targets[dst] = f32::from(tgt_frame.data[rgb_idx + c]) / 255.0;
                        }
                        masks[mask_base + px_idx] = mask_frame[px_idx].clamp(0.0, 1.0);
                    }
                }
            }
        }

        Ok(Self {
            batch_size,
            seq_len,
            height,
            width,
            inputs,
            targets,
            masks,
        })
    }
}

#[derive(Debug, Clone)]
pub struct DataLoaderConfig {
    pub batch_size: usize,
    pub seq_len: usize,
    pub height: usize,
    pub width: usize,
    pub num_workers: usize,
    pub prefetch_capacity: usize,
    pub max_attempts_per_item: usize,
    pub seed: u64,
    pub mosaic_filter: MosaicFilterConfig,
    pub augment: AugmentConfig,
    pub degrade: DegradeConfig,
}

impl Default for DataLoaderConfig {
    fn default() -> Self {
        let height = 256;
        let width = 256;
        Self {
            batch_size: 2,
            seq_len: 5,
            height,
            width,
            num_workers: 2,
            prefetch_capacity: 4,
            max_attempts_per_item: 16,
            seed: 42,
            mosaic_filter: MosaicFilterConfig::default(),
            augment: AugmentConfig {
                target_width: width as u32,
                target_height: height as u32,
                ..AugmentConfig::default()
            },
            degrade: DegradeConfig::default(),
        }
    }
}

/// Pure-Rust procedural anime-style cel-shaded moving clip generator strictly for deterministic
/// unit/CI tests without `/mnt` video files (never used as silent fallback in production).
#[derive(Debug, Clone)]
pub struct SyntheticClipSource {
    pub width: u32,
    pub height: u32,
}

impl Default for SyntheticClipSource {
    fn default() -> Self {
        Self {
            width: 320,
            height: 240,
        }
    }
}

impl SyntheticClipSource {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub fn generate_clean_clip(
        &self,
        seq_len: usize,
        rng: &mut (impl Rng + ?Sized),
    ) -> Result<Vec<RgbFrame>, DataError> {
        let w = self.width;
        let h = self.height;
        if w < 32 || h < 32 || seq_len == 0 {
            return Err(DataError::InvalidConfig(
                "SyntheticClipSource requires dimensions >= 32 and seq_len > 0".to_string(),
            ));
        }

        let fw = w as f32;
        let fh = h as f32;

        // Cel-shaded sky/room gradient + moving shaded anime-like silhouettes & outlines
        let bg_top = [
            rng.random_range(130.0..=210.0),
            rng.random_range(160.0..=230.0),
            rng.random_range(190.0..=250.0),
        ];
        let bg_bot = [
            rng.random_range(60.0..=130.0),
            rng.random_range(70.0..=140.0),
            rng.random_range(95.0..=170.0),
        ];

        let cx0 = rng.random_range((fw * 0.25)..=(fw * 0.75));
        let cy0 = rng.random_range((fh * 0.25)..=(fh * 0.75));
        let vx: f32 = rng.random_range(-5.0..=5.0);
        let vy: f32 = rng.random_range(-4.0..=4.0);
        // Ensure noticeable motion so inter_frame_mad passes motion filtering
        let vx = if vx.abs() < 1.5 { 2.5 } else { vx };
        let radius = (fw.min(fh) * rng.random_range(0.16..=0.26)).max(16.0);

        let hair_r = rng.random_range(180.0..=245.0);
        let hair_g = rng.random_range(80.0..=165.0);
        let hair_b = rng.random_range(110.0..=210.0);

        let skin = [245.0f32, 214.0, 196.0];
        let shadow = [212.0f32, 168.0, 152.0];
        let outline = [34.0f32, 24.0, 38.0];

        let mut frames = Vec::with_capacity(seq_len);
        for t in 0..seq_len {
            let tf = t as f32;
            let cx = cx0 + vx * tf;
            let cy = cy0 + vy * tf;
            let ribbon_x = fw * 0.5 + ((tf * 0.45).sin() * fw * 0.2);
            let ribbon_y = fh * 0.72 + ((tf * 0.35).cos() * fh * 0.08);

            let mut data = vec![0u8; (w as usize) * (h as usize) * 3];
            for y in 0..(h as usize) {
                let fy = y as f32;
                let gy = fy / fh.max(1.0);
                for x in 0..(w as usize) {
                    let fx = x as f32;
                    let gx = fx / fw.max(1.0);

                    // Smooth diagonal sky gradient + soft clouds
                    let wave = 0.04 * (gx * 9.0 + tf * 0.25).sin() * (gy * 7.0).cos();
                    let mix = (gy + wave).clamp(0.0, 1.0);
                    let mut rgb = [
                        bg_top[0] * (1.0 - mix) + bg_bot[0] * mix,
                        bg_top[1] * (1.0 - mix) + bg_bot[1] * mix,
                        bg_top[2] * (1.0 - mix) + bg_bot[2] * mix,
                    ];

                    // Soft curved horizon hills
                    let hill_y = fh * (0.76 + 0.06 * (gx * std::f32::consts::TAU + 0.5).sin());
                    if fy > hill_y {
                        rgb = [
                            70.0 + 30.0 * (1.0 - gy),
                            115.0 + 35.0 * gx,
                            85.0 + 20.0 * gy,
                        ];
                    }

                    // Moving ribbon/scarf arc
                    let rdx = (fx - ribbon_x) / (radius * 1.3);
                    let rdy = (fy - ribbon_y) / (radius * 0.42);
                    let rdist = (rdx * rdx + rdy * rdy).sqrt();
                    if rdist < 1.0 {
                        if rdist > 0.88 {
                            rgb = outline;
                        } else {
                            let shade = 0.85 + 0.15 * (fx - ribbon_x) / radius;
                            rgb = [
                                (hair_r * shade).clamp(0.0, 255.0),
                                (hair_g * shade).clamp(0.0, 255.0),
                                (hair_b * shade).clamp(0.0, 255.0),
                            ];
                        }
                    }

                    // Moving cel-shaded character head/silhouette with crisp anti-aliased outline
                    let dx = fx - cx;
                    let dy = fy - cy;
                    let dist = (dx * dx + dy * dy).sqrt();
                    if dist < radius + 2.2 {
                        let edge_alpha = ((radius + 2.2 - dist) / 1.5).clamp(0.0, 1.0);
                        let inner = if dist > radius - 1.5 {
                            outline
                        } else if dy < -radius * 0.15 + 0.18 * dx {
                            // Hair bang region with highlight curve
                            let hl = if (dy + radius * 0.45).abs() < 3.0 && dx.abs() < radius * 0.5
                            {
                                1.15
                            } else {
                                1.0
                            };
                            [
                                (hair_r * hl).min(255.0),
                                (hair_g * hl).min(255.0),
                                (hair_b * hl).min(255.0),
                            ]
                        } else if dx + dy * 0.4 > radius * 0.2 {
                            shadow
                        } else {
                            skin
                        };
                        for c in 0..3 {
                            rgb[c] = rgb[c] * (1.0 - edge_alpha) + inner[c] * edge_alpha;
                        }
                    }

                    let off = (y * (w as usize) + x) * 3;
                    data[off] = rgb[0].round().clamp(0.0, 255.0) as u8;
                    data[off + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
                    data[off + 2] = rgb[2].round().clamp(0.0, 255.0) as u8;
                }
            }
            frames.push(RgbFrame::new(w, h, data)?);
        }

        Ok(frames)
    }
}

pub struct ClipBatchLoader {
    rx: Receiver<Result<ClipBatchData, DataError>>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl ClipBatchLoader {
    /// Start multi-threaded prefetching loader over real `train_videos` (strictly fails if empty).
    pub fn new(videos: Vec<PathBuf>, cfg: DataLoaderConfig) -> Result<Self, DataError> {
        if videos.is_empty() {
            return Err(DataError::InvalidConfig(
                "ClipBatchLoader requires at least one training video".to_string(),
            ));
        }
        if cfg.batch_size == 0 || cfg.seq_len == 0 || cfg.height == 0 || cfg.width == 0 {
            return Err(DataError::InvalidConfig(
                "batch_size, seq_len, height, and width must all be > 0".to_string(),
            ));
        }

        let num_workers = cfg.num_workers.max(1);
        let cap = cfg.prefetch_capacity.max(1);
        let (tx, rx) = bounded::<Result<ClipBatchData, DataError>>(cap);
        let stop = Arc::new(AtomicBool::new(false));
        let videos = Arc::new(videos);

        let mut workers = Vec::with_capacity(num_workers);
        for worker_id in 0..num_workers {
            let tx_w = tx.clone();
            let stop_w = Arc::clone(&stop);
            let videos_w = Arc::clone(&videos);
            let mut cfg_w = cfg.clone();
            cfg_w.augment.target_width = cfg_w.width as u32;
            cfg_w.augment.target_height = cfg_w.height as u32;

            let handle = thread::Builder::new()
                .name(format!("depixy-loader-{worker_id}"))
                .spawn(move || {
                    let mut rng = StdRng::seed_from_u64(
                        cfg_w
                            .seed
                            .wrapping_add((worker_id as u64).wrapping_mul(0x9e3779b97f4a7c15)),
                    );
                    while !stop_w.load(Ordering::Relaxed) {
                        let batch_res = build_real_batch(&videos_w, &cfg_w, &mut rng, &stop_w);
                        if stop_w.load(Ordering::Relaxed) {
                            break;
                        }
                        if tx_w.send(batch_res).is_err() {
                            break;
                        }
                    }
                })
                .map_err(DataError::Io)?;
            workers.push(handle);
        }

        Ok(Self { rx, stop, workers })
    }

    /// Start multi-threaded prefetching loader over pre-extracted clean `.dpxc` clips on local disk.
    pub fn new_cached(clip_files: Vec<PathBuf>, cfg: DataLoaderConfig) -> Result<Self, DataError> {
        if clip_files.is_empty() {
            return Err(DataError::InvalidConfig(
                "ClipBatchLoader::new_cached requires at least one .dpxc clip".to_string(),
            ));
        }
        if cfg.batch_size == 0 || cfg.seq_len == 0 || cfg.height == 0 || cfg.width == 0 {
            return Err(DataError::InvalidConfig(
                "batch_size, seq_len, height, and width must all be > 0".to_string(),
            ));
        }

        let num_workers = cfg.num_workers.max(1);
        let cap = cfg.prefetch_capacity.max(1);
        let (tx, rx) = bounded::<Result<ClipBatchData, DataError>>(cap);
        let stop = Arc::new(AtomicBool::new(false));
        let clip_files = Arc::new(clip_files);

        let mut workers = Vec::with_capacity(num_workers);
        for worker_id in 0..num_workers {
            let tx_w = tx.clone();
            let stop_w = Arc::clone(&stop);
            let files_w = Arc::clone(&clip_files);
            let mut cfg_w = cfg.clone();
            cfg_w.augment.target_width = cfg_w.width as u32;
            cfg_w.augment.target_height = cfg_w.height as u32;

            let handle = thread::Builder::new()
                .name(format!("depixy-cache-loader-{worker_id}"))
                .spawn(move || {
                    let mut rng = StdRng::seed_from_u64(
                        cfg_w
                            .seed
                            .wrapping_add((worker_id as u64).wrapping_mul(0x9e3779b97f4a7c15)),
                    );
                    while !stop_w.load(Ordering::Relaxed) {
                        let res = build_cached_batch(&files_w, &cfg_w, &mut rng, &stop_w);
                        if stop_w.load(Ordering::Relaxed) {
                            break;
                        }
                        if tx_w.send(res).is_err() {
                            break;
                        }
                    }
                })
                .map_err(DataError::Io)?;
            workers.push(handle);
        }

        Ok(Self { rx, stop, workers })
    }

    /// Start multi-threaded prefetching loader strictly using `SyntheticClipSource` for unit/CI tests.
    pub fn new_synthetic(cfg: DataLoaderConfig) -> Result<Self, DataError> {
        if cfg.batch_size == 0 || cfg.seq_len == 0 || cfg.height == 0 || cfg.width == 0 {
            return Err(DataError::InvalidConfig(
                "batch_size, seq_len, height, and width must all be > 0".to_string(),
            ));
        }
        let num_workers = cfg.num_workers.max(1);
        let cap = cfg.prefetch_capacity.max(1);
        let (tx, rx) = bounded::<Result<ClipBatchData, DataError>>(cap);
        let stop = Arc::new(AtomicBool::new(false));

        let mut workers = Vec::with_capacity(num_workers);
        for worker_id in 0..num_workers {
            let tx_w = tx.clone();
            let stop_w = Arc::clone(&stop);
            let mut cfg_w = cfg.clone();
            cfg_w.augment.target_width = cfg_w.width as u32;
            cfg_w.augment.target_height = cfg_w.height as u32;

            let handle = thread::Builder::new()
                .name(format!("depixy-synth-loader-{worker_id}"))
                .spawn(move || {
                    let mut rng = StdRng::seed_from_u64(
                        cfg_w
                            .seed
                            .wrapping_add((worker_id as u64).wrapping_mul(0x9e3779b97f4a7c15)),
                    );
                    let src = SyntheticClipSource::new(
                        (cfg_w.width as u32).max(256),
                        (cfg_w.height as u32).max(256),
                    );
                    while !stop_w.load(Ordering::Relaxed) {
                        let res = build_synthetic_batch(&src, &cfg_w, &mut rng);
                        if stop_w.load(Ordering::Relaxed) {
                            break;
                        }
                        if tx_w.send(res).is_err() {
                            break;
                        }
                    }
                })
                .map_err(DataError::Io)?;
            workers.push(handle);
        }

        Ok(Self { rx, stop, workers })
    }

    pub fn next_batch(&self) -> Result<ClipBatchData, DataError> {
        self.rx.recv().map_err(|_| DataError::ChannelClosed)?
    }
}

impl Drop for ClipBatchLoader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Drain any buffered items to unblock workers blocked on `send`.
        while self.rx.try_recv().is_ok() {}
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn sample_clean_real_clip(
    videos: &[PathBuf],
    cfg: &DataLoaderConfig,
    rng: &mut (impl Rng + ?Sized),
    stop: &AtomicBool,
) -> Result<Vec<RgbFrame>, DataError> {
    let max_attempts = cfg.max_attempts_per_item.max(1);
    for _attempt in 0..max_attempts {
        if stop.load(Ordering::Relaxed) {
            return Err(DataError::ChannelClosed);
        }
        let idx = rng.random_range(0..videos.len());
        let path = &videos[idx];

        let meta = match probe_video(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let clip_dur = (cfg.seq_len as f64) / meta.fps.max(1.0);
        let start_sec = sample_clip_start_sec(meta.duration_sec, clip_dur, rng);

        let frames = match decode_clip_native(path, start_sec, cfg.seq_len) {
            Ok(f) => f,
            Err(_) => continue,
        };

        // CRITICAL: run mosaic detection on native-resolution decoded frames BEFORE resize/augment.
        let (clean, _analysis) = is_clip_clean(&frames, &cfg.mosaic_filter);
        if clean {
            return Ok(frames);
        }
    }

    Err(DataError::NoCleanClipFound {
        attempts: max_attempts,
    })
}

fn build_real_batch(
    videos: &[PathBuf],
    cfg: &DataLoaderConfig,
    rng: &mut (impl Rng + ?Sized),
    stop: &AtomicBool,
) -> Result<ClipBatchData, DataError> {
    let mut clips = Vec::with_capacity(cfg.batch_size);
    for _ in 0..cfg.batch_size {
        let native = sample_clean_real_clip(videos, cfg, rng, stop)?;
        let aug = augment_clip(&native, &cfg.augment, rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, rng)?;
        clips.push(degraded);
    }
    ClipBatchData::from_degraded_clips(&clips)
}

fn build_synthetic_batch(
    src: &SyntheticClipSource,
    cfg: &DataLoaderConfig,
    rng: &mut (impl Rng + ?Sized),
) -> Result<ClipBatchData, DataError> {
    let mut clips = Vec::with_capacity(cfg.batch_size);
    for _ in 0..cfg.batch_size {
        let native = src.generate_clean_clip(cfg.seq_len, rng)?;
        let aug = augment_clip(&native, &cfg.augment, rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, rng)?;
        clips.push(degraded);
    }
    ClipBatchData::from_degraded_clips(&clips)
}

fn sample_cached_clip(
    clip_files: &[PathBuf],
    cfg: &DataLoaderConfig,
    rng: &mut (impl Rng + ?Sized),
    stop: &AtomicBool,
) -> Result<Vec<RgbFrame>, DataError> {
    let max_attempts = cfg.max_attempts_per_item.max(1);
    for _ in 0..max_attempts {
        if stop.load(Ordering::Relaxed) {
            return Err(DataError::ChannelClosed);
        }
        let idx = rng.random_range(0..clip_files.len());
        let Ok(frames) = read_cached_clip(&clip_files[idx]) else {
            continue;
        };
        if frames.len() == cfg.seq_len {
            return Ok(frames);
        }
        if frames.len() > cfg.seq_len {
            let start = rng.random_range(0..=frames.len() - cfg.seq_len);
            return Ok(frames[start..start + cfg.seq_len].to_vec());
        }
    }
    Err(DataError::NoCleanClipFound {
        attempts: max_attempts,
    })
}

fn build_cached_batch(
    clip_files: &[PathBuf],
    cfg: &DataLoaderConfig,
    rng: &mut (impl Rng + ?Sized),
    stop: &AtomicBool,
) -> Result<ClipBatchData, DataError> {
    let mut clips = Vec::with_capacity(cfg.batch_size);
    for _ in 0..cfg.batch_size {
        let cached = sample_cached_clip(clip_files, cfg, rng, stop)?;
        let aug = augment_clip(&cached, &cfg.augment, rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, rng)?;
        clips.push(degraded);
    }
    ClipBatchData::from_degraded_clips(&clips)
}

/// Deterministic validation batch built from pre-extracted `.dpxc` clips.
pub fn build_fixed_cached_val_batch(
    clip_files: &[PathBuf],
    cfg: &DataLoaderConfig,
    seed: u64,
) -> Result<ClipBatchData, DataError> {
    if clip_files.is_empty() {
        return Err(DataError::InvalidConfig(
            "no .dpxc clips available for cached validation batch".to_string(),
        ));
    }

    let mut rng = StdRng::seed_from_u64(seed);
    let det_aug = AugmentConfig::val_deterministic(cfg.width as u32, cfg.height as u32);
    let mut clips = Vec::with_capacity(cfg.batch_size);

    for item_idx in 0..cfg.batch_size {
        let mut chosen = None;
        for attempt in 0..clip_files.len() {
            let path = &clip_files[(item_idx + attempt) % clip_files.len()];
            if let Ok(frames) = read_cached_clip(path)
                && frames.len() >= cfg.seq_len
            {
                chosen = Some(frames[..cfg.seq_len].to_vec());
                break;
            }
        }
        let native = chosen.ok_or(DataError::NoCleanClipFound {
            attempts: clip_files.len(),
        })?;
        let aug = augment_clip(&native, &det_aug, &mut rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, &mut rng)?;
        clips.push(degraded);
    }

    ClipBatchData::from_degraded_clips(&clips)
}

/// Build a fixed, deterministically seeded validation batch from `index.val_videos`
/// (with deterministic center-crop + resize and deterministic degradation).
pub fn build_fixed_val_batch(
    index: &VideoIndex,
    cfg: &DataLoaderConfig,
    seed: u64,
) -> Result<ClipBatchData, DataError> {
    let pool = if !index.val_videos.is_empty() {
        &index.val_videos
    } else {
        &index.train_videos
    };
    if pool.is_empty() {
        return Err(DataError::InvalidConfig(
            "VideoIndex has no videos for validation batch".to_string(),
        ));
    }

    let mut rng = StdRng::seed_from_u64(seed);
    let stop = AtomicBool::new(false);
    let det_aug = AugmentConfig::val_deterministic(cfg.width as u32, cfg.height as u32);

    let mut clips = Vec::with_capacity(cfg.batch_size);
    let max_attempts = cfg.max_attempts_per_item.max(1);

    for item_idx in 0..cfg.batch_size {
        let mut chosen: Option<Vec<RgbFrame>> = None;
        for attempt in 0..max_attempts {
            let vid_idx = (item_idx + attempt * 7) % pool.len();
            let path = &pool[vid_idx];
            let Ok(meta) = probe_video(path) else {
                continue;
            };
            let clip_dur = (cfg.seq_len as f64) / meta.fps.max(1.0);
            let start_sec = sample_clip_start_sec(meta.duration_sec, clip_dur, &mut rng);
            let Ok(frames) = decode_clip_native(path, start_sec, cfg.seq_len) else {
                continue;
            };
            let (clean, _) = is_clip_clean(&frames, &cfg.mosaic_filter);
            if clean {
                chosen = Some(frames);
                break;
            }
        }

        let native = chosen.ok_or(DataError::NoCleanClipFound {
            attempts: max_attempts,
        })?;
        let aug = augment_clip(&native, &det_aug, &mut rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, &mut rng)?;
        clips.push(degraded);
    }

    let _ = stop;
    ClipBatchData::from_degraded_clips(&clips)
}

/// Deterministic synthetic validation batch helper strictly for unit/CI tests.
pub fn build_fixed_synthetic_val_batch(
    cfg: &DataLoaderConfig,
    seed: u64,
) -> Result<ClipBatchData, DataError> {
    let mut rng = StdRng::seed_from_u64(seed);
    let src = SyntheticClipSource::new((cfg.width as u32).max(256), (cfg.height as u32).max(256));
    let det_aug = AugmentConfig::val_deterministic(cfg.width as u32, cfg.height as u32);

    let mut clips = Vec::with_capacity(cfg.batch_size);
    for _ in 0..cfg.batch_size {
        let native = src.generate_clean_clip(cfg.seq_len, &mut rng)?;
        let aug = augment_clip(&native, &det_aug, &mut rng)?;
        let degraded = degrade_clip(&aug, &cfg.degrade, &mut rng)?;
        clips.push(degraded);
    }
    ClipBatchData::from_degraded_clips(&clips)
}
