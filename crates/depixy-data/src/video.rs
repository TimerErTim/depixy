use crate::DataError;
use rand::{Rng, RngExt};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbFrame {
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Result<Self, DataError> {
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(3);
        if width == 0 || height == 0 || data.len() != expected {
            return Err(DataError::InvalidConfig(format!(
                "RgbFrame dimension mismatch: {}x{}x3 ({} bytes) != {} bytes",
                width,
                height,
                expected,
                data.len()
            )));
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    pub fn blank(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0u8; (width as usize) * (height as usize) * 3],
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoMeta {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_sec: f64,
    pub nb_frames: Option<u64>,
}

#[derive(Debug, Default)]
pub struct VideoProbeCache {
    inner: Mutex<HashMap<PathBuf, VideoMeta>>,
}

impl VideoProbeCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, path: &Path) -> Option<VideoMeta> {
        self.inner
            .lock()
            .ok()
            .and_then(|map| map.get(path).cloned())
    }

    pub fn insert(&self, path: PathBuf, meta: VideoMeta) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(path, meta);
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|map| map.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

static GLOBAL_PROBE_CACHE: OnceLock<VideoProbeCache> = OnceLock::new();

pub fn global_probe_cache() -> &'static VideoProbeCache {
    GLOBAL_PROBE_CACHE.get_or_init(VideoProbeCache::new)
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
    nb_frames: Option<String>,
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

/// Lazily probe `path` via `ffprobe` and cache metadata in an in-memory `HashMap<PathBuf, VideoMeta>`.
pub fn probe_video(path: &Path) -> Result<VideoMeta, DataError> {
    probe_video_with_cache(path, global_probe_cache())
}

pub fn probe_video_with_cache(
    path: &Path,
    cache: &VideoProbeCache,
) -> Result<VideoMeta, DataError> {
    if let Some(cached) = cache.get(path) {
        return Ok(cached);
    }

    let output = Command::new("ffprobe")
        .arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("stream=width,height,r_frame_rate,nb_frames,duration")
        .arg("-show_entries")
        .arg("format=duration")
        .arg("-of")
        .arg("json")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| DataError::ProbeFailed {
            path: path.to_path_buf(),
            reason: format!("failed to spawn ffprobe: {e}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(DataError::ProbeFailed {
            path: path.to_path_buf(),
            reason: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }

    let parsed: FfprobeOutput =
        serde_json::from_slice(&output.stdout).map_err(|e| DataError::ProbeFailed {
            path: path.to_path_buf(),
            reason: format!("invalid ffprobe JSON: {e}"),
        })?;

    let stream = parsed
        .streams
        .into_iter()
        .next()
        .ok_or_else(|| DataError::ProbeFailed {
            path: path.to_path_buf(),
            reason: "no video stream found".to_string(),
        })?;

    let width = stream.width.unwrap_or(0);
    let height = stream.height.unwrap_or(0);
    if width == 0 || height == 0 {
        return Err(DataError::ProbeFailed {
            path: path.to_path_buf(),
            reason: format!("invalid stream dimensions {width}x{height}"),
        });
    }

    let fps = parse_frame_rate(stream.r_frame_rate.as_deref()).unwrap_or(24.0);
    let nb_frames = stream
        .nb_frames
        .as_deref()
        .and_then(|s| s.trim().parse::<u64>().ok());

    let format_dur = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0);
    let stream_dur = stream
        .duration
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0);
    let fallback_dur = nb_frames.map(|n| (n as f64) / fps.max(1.0));

    let duration_sec = format_dur.or(stream_dur).or(fallback_dur).unwrap_or(0.0);

    let meta = VideoMeta {
        width,
        height,
        fps,
        duration_sec,
        nb_frames,
    };

    cache.insert(path.to_path_buf(), meta.clone());
    Ok(meta)
}

fn parse_frame_rate(raw: Option<&str>) -> Option<f64> {
    let raw = raw?.trim();
    if let Some((num_s, den_s)) = raw.split_once('/') {
        let num = num_s.parse::<f64>().ok()?;
        let den = den_s.parse::<f64>().ok()?;
        if den > 0.0 && num > 0.0 {
            return Some(num / den);
        }
        None
    } else {
        let v = raw.parse::<f64>().ok()?;
        (v > 0.0 && v.is_finite()).then_some(v)
    }
}

/// Sample clip start timestamp in `[12%, 88%]` of video duration when `duration_sec > 60.0`
/// (heuristically skipping opening/ending credits).
pub fn sample_clip_start_sec(
    duration_sec: f64,
    clip_duration_sec: f64,
    rng: &mut (impl Rng + ?Sized),
) -> f64 {
    if !duration_sec.is_finite() || duration_sec <= clip_duration_sec {
        return 0.0;
    }
    if duration_sec > 60.0 {
        let low = duration_sec * 0.12;
        let high = (duration_sec * 0.88 - clip_duration_sec).max(low);
        if high > low {
            return rng.random_range(low..=high);
        }
        return low;
    }
    let max_start = (duration_sec - clip_duration_sec).max(0.0);
    if max_start > 0.0 {
        rng.random_range(0.0..=max_start)
    } else {
        0.0
    }
}

struct ChildReaper(Option<Child>);

impl ChildReaper {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildReaper {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Decode `num_frames` consecutive native-resolution `rgb24` frames starting at `start_sec`.
/// Uses `Stdio::null()` on stdin/stderr to prevent pipe deadlocks and reaps `ffmpeg` on drop/error.
pub fn decode_clip_native(
    path: &Path,
    start_sec: f64,
    num_frames: usize,
) -> Result<Vec<RgbFrame>, DataError> {
    if num_frames == 0 {
        return Ok(Vec::new());
    }

    let meta = probe_video(path)?;
    let frame_bytes = (meta.width as usize)
        .checked_mul(meta.height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| DataError::DecodeFailed {
            path: path.to_path_buf(),
            reason: "frame dimensions overflow".to_string(),
        })?;

    let child = Command::new("ffmpeg")
        .arg("-v")
        .arg("error")
        .arg("-ss")
        .arg(format!("{start_sec:.3}"))
        .arg("-i")
        .arg(path)
        .arg("-frames:v")
        .arg(num_frames.to_string())
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("rgb24")
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| DataError::DecodeFailed {
            path: path.to_path_buf(),
            reason: format!("failed to spawn ffmpeg: {e}"),
        })?;

    let mut reaper = ChildReaper::new(child);
    let mut stdout = reaper
        .0
        .as_mut()
        .and_then(|c| c.stdout.take())
        .ok_or_else(|| DataError::DecodeFailed {
            path: path.to_path_buf(),
            reason: "ffmpeg stdout was not captured".to_string(),
        })?;

    let mut frames = Vec::with_capacity(num_frames);
    for idx in 0..num_frames {
        let mut buf = vec![0u8; frame_bytes];
        if let Err(err) = stdout.read_exact(&mut buf) {
            drop(stdout);
            return Err(DataError::DecodeFailed {
                path: path.to_path_buf(),
                reason: format!(
                    "short/truncated stream at frame {idx}/{num_frames} (start={start_sec:.2}s): {err}"
                ),
            });
        }
        frames.push(RgbFrame {
            width: meta.width,
            height: meta.height,
            data: buf,
        });
    }

    drop(stdout);
    let mut child = reaper.take().expect("child must still exist");
    let status = child.wait().map_err(|e| DataError::DecodeFailed {
        path: path.to_path_buf(),
        reason: format!("failed waiting on ffmpeg: {e}"),
    })?;

    if !status.success() {
        return Err(DataError::DecodeFailed {
            path: path.to_path_buf(),
            reason: format!("ffmpeg exited with non-zero status {status}"),
        });
    }

    Ok(frames)
}
