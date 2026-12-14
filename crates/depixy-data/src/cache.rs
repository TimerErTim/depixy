use crate::DataError;
use crate::discovery::VideoIndex;
use crate::mosaic_detect::{MosaicFilterConfig, is_clip_clean};
use crate::video::{RgbFrame, decode_clip_native, probe_video, sample_clip_start_sec};
use image::RgbImage;
use image::imageops::{FilterType, resize};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_MAGIC: &[u8; 4] = b"DPXC";
const CACHE_VERSION: u8 = 1;
const HEADER_LEN: usize = 15;

#[derive(Debug, Clone)]
pub struct ClipCacheIndex {
    pub root: PathBuf,
    pub train_clips: Vec<PathBuf>,
    pub val_clips: Vec<PathBuf>,
}

impl ClipCacheIndex {
    pub fn scan(root: &Path) -> Result<Self, DataError> {
        if !root.is_dir() {
            return Err(DataError::DatasetNotFound(format!(
                "clip cache directory '{}' does not exist or is not a directory",
                root.display()
            )));
        }

        let train_clips = collect_dpxc_files(&root.join("train"))?;
        let val_clips = collect_dpxc_files(&root.join("val"))?;

        if train_clips.is_empty() {
            return Err(DataError::InvalidConfig(format!(
                "clip cache '{}' has no .dpxc clips in train/",
                root.display()
            )));
        }

        Ok(Self {
            root: root.to_path_buf(),
            train_clips,
            val_clips,
        })
    }
}

fn collect_dpxc_files(dir: &Path) -> Result<Vec<PathBuf>, DataError> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("dpxc"))
        })
        .collect();
    files.sort();
    Ok(files)
}

/// Atomically serialize a clip of uniform-dimension RGB frames to `.dpxc`.
pub fn write_cached_clip(path: &Path, frames: &[RgbFrame]) -> Result<(), DataError> {
    if frames.is_empty() || frames.len() > usize::from(u16::MAX) {
        return Err(DataError::InvalidConfig(format!(
            "cached clip seq_len {} out of valid range 1..={}",
            frames.len(),
            u16::MAX
        )));
    }
    let w = frames[0].width;
    let h = frames[0].height;
    let frame_bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| DataError::InvalidConfig("cached frame dimensions overflow".to_string()))?;
    if w == 0
        || h == 0
        || frames
            .iter()
            .any(|f| f.width != w || f.height != h || f.data.len() != frame_bytes)
    {
        return Err(DataError::InvalidConfig(
            "all frames in cached clip must share identical non-zero dimensions".to_string(),
        ));
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.dpxc");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{}", std::process::id(), nanos));

    let write_res = (|| -> Result<(), DataError> {
        let mut f = File::create(&tmp_path)?;
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(CACHE_MAGIC);
        header[4] = CACHE_VERSION;
        header[5..7].copy_from_slice(&(frames.len() as u16).to_le_bytes());
        header[7..11].copy_from_slice(&w.to_le_bytes());
        header[11..15].copy_from_slice(&h.to_le_bytes());
        f.write_all(&header)?;
        for frame in frames {
            f.write_all(&frame.data)?;
        }
        f.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DataError::Io(err));
    }

    Ok(())
}

/// Deserialize a `.dpxc` cached clip into `Vec<RgbFrame>`.
pub fn read_cached_clip(path: &Path) -> Result<Vec<RgbFrame>, DataError> {
    let mut f = File::open(path)?;
    let mut header = [0u8; HEADER_LEN];
    f.read_exact(&mut header)?;

    if &header[0..4] != CACHE_MAGIC {
        return Err(DataError::InvalidConfig(format!(
            "invalid DPXC magic in '{}'",
            path.display()
        )));
    }
    if header[4] != CACHE_VERSION {
        return Err(DataError::InvalidConfig(format!(
            "unsupported DPXC version {} in '{}'",
            header[4],
            path.display()
        )));
    }

    let seq_len = u16::from_le_bytes([header[5], header[6]]) as usize;
    let width = u32::from_le_bytes([header[7], header[8], header[9], header[10]]);
    let height = u32::from_le_bytes([header[11], header[12], header[13], header[14]]);
    if seq_len == 0 || width == 0 || height == 0 {
        return Err(DataError::InvalidConfig(format!(
            "invalid DPXC header dimensions {}x{}x{} in '{}'",
            seq_len,
            width,
            height,
            path.display()
        )));
    }

    let frame_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| DataError::InvalidConfig("DPXC frame size overflow".to_string()))?;

    let mut frames = Vec::with_capacity(seq_len);
    for _ in 0..seq_len {
        let mut buf = vec![0u8; frame_bytes];
        f.read_exact(&mut buf)?;
        frames.push(RgbFrame {
            width,
            height,
            data: buf,
        });
    }

    Ok(frames)
}

/// Downscale frames preserving aspect ratio so the shortest side does not exceed `target_short_side`.
pub fn downscale_frames_short_side(
    frames: &[RgbFrame],
    target_short_side: u32,
) -> Result<Vec<RgbFrame>, DataError> {
    if frames.is_empty() || target_short_side == 0 {
        return Ok(frames.to_vec());
    }

    let src_w = frames[0].width;
    let src_h = frames[0].height;
    let min_side = src_w.min(src_h);
    if min_side <= target_short_side {
        return Ok(frames.to_vec());
    }

    let scale = f64::from(target_short_side) / f64::from(min_side);
    let dst_w = ((f64::from(src_w) * scale).round() as u32).max(2);
    let dst_h = ((f64::from(src_h) * scale).round() as u32).max(2);

    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        let img = RgbImage::from_raw(frame.width, frame.height, frame.data.clone())
            .ok_or_else(|| DataError::Image("invalid RgbFrame buffer during resize".to_string()))?;
        let resized = resize(&img, dst_w, dst_h, FilterType::Triangle);
        out.push(RgbFrame::new(dst_w, dst_h, resized.into_raw())?);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct CacheBuildStats {
    pub out_dir: PathBuf,
    pub train_written: usize,
    pub val_written: usize,
    pub attempts: usize,
    pub rejected_mosaic_or_static: usize,
    pub decode_errors: usize,
}

/// Sample clean native-resolution clips from `index`, verify `is_clip_clean` before resizing,
/// downscale shortest side to `max_side`, and write `.dpxc` shards to `<out_dir>/{train,val}/`.
#[allow(clippy::too_many_arguments)]
pub fn build_clip_cache(
    index: &VideoIndex,
    out_dir: &Path,
    num_train: usize,
    num_val: usize,
    seq_len: usize,
    max_side: u32,
    num_workers: usize,
    seed: u64,
    mosaic_cfg: &MosaicFilterConfig,
) -> Result<CacheBuildStats, DataError> {
    if seq_len == 0 || max_side == 0 {
        return Err(DataError::InvalidConfig(
            "seq_len and max_side must be > 0 for clip cache".to_string(),
        ));
    }

    let train_dir = out_dir.join("train");
    let val_dir = out_dir.join("val");
    fs::create_dir_all(&train_dir)?;
    fs::create_dir_all(&val_dir)?;

    let mut total_attempts = 0usize;
    let mut total_rejected = 0usize;
    let mut total_decode_errors = 0usize;

    let train_written = fill_cache_split(
        &index.train_videos,
        &train_dir,
        num_train,
        seq_len,
        max_side,
        num_workers,
        seed,
        mosaic_cfg,
        &mut total_attempts,
        &mut total_rejected,
        &mut total_decode_errors,
    )?;

    let val_pool = if !index.val_videos.is_empty() {
        &index.val_videos
    } else {
        &index.train_videos
    };
    let val_written = fill_cache_split(
        val_pool,
        &val_dir,
        num_val,
        seq_len,
        max_side,
        num_workers,
        seed ^ 0x5641_4c01,
        mosaic_cfg,
        &mut total_attempts,
        &mut total_rejected,
        &mut total_decode_errors,
    )?;

    Ok(CacheBuildStats {
        out_dir: out_dir.to_path_buf(),
        train_written,
        val_written,
        attempts: total_attempts,
        rejected_mosaic_or_static: total_rejected,
        decode_errors: total_decode_errors,
    })
}

#[allow(clippy::too_many_arguments)]
fn fill_cache_split(
    videos: &[PathBuf],
    split_dir: &Path,
    target_count: usize,
    seq_len: usize,
    max_side: u32,
    num_workers: usize,
    seed: u64,
    mosaic_cfg: &MosaicFilterConfig,
    out_attempts: &mut usize,
    out_rejected: &mut usize,
    out_decode_errors: &mut usize,
) -> Result<usize, DataError> {
    if target_count == 0 {
        return Ok(0);
    }
    if videos.is_empty() {
        return Err(DataError::InvalidConfig(
            "cannot build clip cache from empty video list".to_string(),
        ));
    }

    let existing = collect_dpxc_files(split_dir)?.len();
    if existing >= target_count {
        return Ok(existing);
    }

    let workers = num_workers.max(1).min(target_count);
    let next_slot = Arc::new(AtomicUsize::new(existing));
    let attempts = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    let decode_errors = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let max_total_attempts = (target_count.saturating_sub(existing))
        .saturating_mul(24)
        .max(32);

    let videos = Arc::new(videos.to_vec());
    let split_dir = Arc::new(split_dir.to_path_buf());
    let mosaic_cfg = Arc::new(mosaic_cfg.clone());

    let mut handles = Vec::with_capacity(workers);
    for wid in 0..workers {
        let next_slot = Arc::clone(&next_slot);
        let attempts = Arc::clone(&attempts);
        let rejected = Arc::clone(&rejected);
        let decode_errors = Arc::clone(&decode_errors);
        let stop = Arc::clone(&stop);
        let videos = Arc::clone(&videos);
        let split_dir = Arc::clone(&split_dir);
        let mosaic_cfg = Arc::clone(&mosaic_cfg);

        let h = thread::Builder::new()
            .name(format!("depixy-cache-{wid}"))
            .spawn(move || -> Result<(), DataError> {
                let mut rng = StdRng::seed_from_u64(
                    seed.wrapping_add((wid as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)),
                );

                while !stop.load(Ordering::Relaxed) {
                    if next_slot.load(Ordering::Relaxed) >= target_count {
                        break;
                    }
                    let cur_attempt = attempts.fetch_add(1, Ordering::Relaxed);
                    if cur_attempt >= max_total_attempts {
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }

                    let vid_idx = rng.random_range(0..videos.len());
                    let path = &videos[vid_idx];
                    let Ok(meta) = probe_video(path) else {
                        decode_errors.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    let clip_dur = (seq_len as f64) / meta.fps.max(1.0);
                    let start_sec = sample_clip_start_sec(meta.duration_sec, clip_dur, &mut rng);
                    let Ok(native) = decode_clip_native(path, start_sec, seq_len) else {
                        decode_errors.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };

                    // CRITICAL: detect mosaic on native decoded frames before downscaling
                    let (clean, _) = is_clip_clean(&native, &mosaic_cfg);
                    if !clean {
                        rejected.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    let scaled = downscale_frames_short_side(&native, max_side)?;
                    let slot = next_slot.fetch_add(1, Ordering::AcqRel);
                    if slot >= target_count {
                        break;
                    }
                    let out_path = split_dir.join(format!("clip_{slot:06}.dpxc"));
                    write_cached_clip(&out_path, &scaled)?;
                }
                Ok(())
            })
            .map_err(DataError::Io)?;
        handles.push(h);
    }

    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(DataError::InvalidConfig(
                    "cache builder worker thread panicked".to_string(),
                ));
            }
        }
    }

    let written = collect_dpxc_files(&split_dir)?.len();
    *out_attempts += attempts.load(Ordering::Relaxed);
    *out_rejected += rejected.load(Ordering::Relaxed);
    *out_decode_errors += decode_errors.load(Ordering::Relaxed);

    if written == 0 {
        return Err(DataError::NoCleanClipFound {
            attempts: *out_attempts,
        });
    }

    Ok(written)
}
