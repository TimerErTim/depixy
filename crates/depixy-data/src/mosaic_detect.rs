use crate::video::RgbFrame;

#[derive(Debug, Clone)]
pub struct MosaicFilterConfig {
    pub block_sizes: Vec<u32>,
    pub tile_size: u32,
    pub plateau_window_size: u32,
    /// Minimum grid-boundary vs interior gradient ratio (geometric/min across X & Y axes).
    pub boundary_ratio_threshold: f32,
    /// Minimum boundary gradient contrast (in [0.0, 1.0] luma units) to avoid noise-floor triggers.
    pub min_boundary_contrast: f32,
    /// Minimum number of flat 4x4 micro-blocks participating in flat-to-flat high-contrast steps
    /// within a 48x48 window (along both axes).
    pub min_plateau_cluster: usize,
    /// Minimum fraction of flat-stepped 4x4 micro-blocks in a 48x48 window to flag plateau mosaic.
    pub plateau_fraction_threshold: f32,
    /// Internal MAD threshold (in [0.0, 1.0]) below which a 4x4 micro-block is considered flat.
    pub plateau_mad_max: f32,
    /// Adjacent 4x4 micro-block mean difference (in [0.0, 1.0]) to count as a mosaic step.
    pub plateau_step_min: f32,
    /// Minimum global frame luma standard deviation; below this, frame is nearly solid/black/fade.
    pub min_global_std: f32,
    /// Minimum inter-frame luma MAD across T frames; below this, clip is static (title card).
    pub min_inter_frame_mad: f32,
    /// Enable inter-frame motion check when clip has >= 2 frames.
    pub enable_motion_filter: bool,
}

impl Default for MosaicFilterConfig {
    fn default() -> Self {
        Self {
            block_sizes: vec![6, 8, 10, 12, 14, 16, 20, 24, 32],
            tile_size: 64,
            plateau_window_size: 48,
            boundary_ratio_threshold: 3.0,
            min_boundary_contrast: 4.0 / 255.0,
            min_plateau_cluster: 6,
            plateau_fraction_threshold: 0.14,
            plateau_mad_max: 2.0 / 255.0,
            plateau_step_min: 6.0 / 255.0,
            min_global_std: 0.03,
            min_inter_frame_mad: 0.002,
            enable_motion_filter: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MosaicAnalysis {
    pub is_already_pixelated: bool,
    pub blockiness_score: f32,
    pub plateau_fraction: f32,
    pub suspected_block_size: Option<u32>,
    pub global_std: f32,
    pub inter_frame_mad: Option<f32>,
    pub reason: Option<String>,
}

/// Compute normalized luminance [0.0, 1.0] for an `RgbFrame`.
fn compute_luminance(frame: &RgbFrame) -> Vec<f32> {
    let n = (frame.width as usize) * (frame.height as usize);
    let mut y = Vec::with_capacity(n);
    for chunk in frame.data.as_chunks::<3>().0 {
        let luma = (0.299 * f32::from(chunk[0])
            + 0.587 * f32::from(chunk[1])
            + 0.114 * f32::from(chunk[2]))
            / 255.0;
        y.push(luma);
    }
    y
}

fn luma_std(y: &[f32]) -> f32 {
    if y.is_empty() {
        return 0.0;
    }
    let n = y.len() as f64;
    let mean = y.iter().map(|&v| f64::from(v)).sum::<f64>() / n;
    let var = y
        .iter()
        .map(|&v| {
            let d = f64::from(v) - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    var.sqrt() as f32
}

pub fn analyze_frame_pixelation(frame: &RgbFrame) -> MosaicAnalysis {
    analyze_frame_pixelation_with_config(frame, &MosaicFilterConfig::default())
}

pub fn analyze_frame_pixelation_with_config(
    frame: &RgbFrame,
    cfg: &MosaicFilterConfig,
) -> MosaicAnalysis {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w < 16 || h < 16 || frame.data.len() != w * h * 3 {
        return MosaicAnalysis {
            is_already_pixelated: true,
            blockiness_score: 0.0,
            plateau_fraction: 0.0,
            suspected_block_size: None,
            global_std: 0.0,
            inter_frame_mad: None,
            reason: Some("frame too small or invalid dimensions".to_string()),
        };
    }

    let y = compute_luminance(frame);
    let g_std = luma_std(&y);
    if g_std < cfg.min_global_std {
        return MosaicAnalysis {
            is_already_pixelated: true,
            blockiness_score: 0.0,
            plateau_fraction: 0.0,
            suspected_block_size: None,
            global_std: g_std,
            inter_frame_mad: None,
            reason: Some(format!(
                "nearly solid/dark frame (global_std={g_std:.4} < {:.4})",
                cfg.min_global_std
            )),
        };
    }

    // Precompute horizontal and vertical absolute gradients.
    let mut gx = vec![0.0f32; w * h];
    let mut gy = vec![0.0f32; w * h];
    for row in 0..h {
        let base = row * w;
        for col in 1..w {
            gx[base + col] = (y[base + col] - y[base + col - 1]).abs();
        }
    }
    for row in 1..h {
        let base = row * w;
        let prev = (row - 1) * w;
        for col in 0..w {
            gy[base + col] = (y[base + col] - y[prev + col]).abs();
        }
    }

    // 1. Tiled grid-boundary vs interior gradient ratio across candidate block sizes.
    // Use an adaptive window size `(b * 4).max(tile_size)` per block size `b` so even `b=24, 32`
    // span >= 3-4 periods and cannot false-trigger on two isolated anime outlines.
    let base_tile = (cfg.tile_size as usize).min(w).min(h).max(16);
    let mut best_ratio = 0.0f32;
    let mut best_block_size = None;

    for &b_u32 in &cfg.block_sizes {
        let b = b_u32 as usize;
        if b < 4 || b * 2 > w.min(h) {
            continue;
        }
        let tile = (b * 4).max(base_tile).min(w).min(h);
        let min_active_lines = if tile / b >= 3 { 3 } else { 2 };
        let stride = (tile / 2).max(16);

        let mut x_starts: Vec<usize> = (0..=w.saturating_sub(tile)).step_by(stride).collect();
        if x_starts.last().copied().unwrap_or(0) + tile < w {
            x_starts.push(w - tile);
        }
        let mut y_starts: Vec<usize> = (0..=h.saturating_sub(tile)).step_by(stride).collect();
        if y_starts.last().copied().unwrap_or(0) + tile < h {
            y_starts.push(h - tile);
        }

        let mut col_mean = vec![0.0f32; tile];
        let mut row_mean = vec![0.0f32; tile];

        for &y0 in &y_starts {
            for &x0 in &x_starts {
                col_mean.fill(0.0);
                row_mean.fill(0.0);

                for (dy, rm_slot) in row_mean.iter_mut().enumerate().take(tile) {
                    let row_off = (y0 + dy) * w + x0;
                    let mut rsum = 0.0f32;
                    for (dx, cm_slot) in col_mean.iter_mut().enumerate().take(tile) {
                        *cm_slot += gx[row_off + dx];
                        rsum += gy[row_off + dx];
                    }
                    *rm_slot = rsum / (tile as f32);
                }
                for v in &mut col_mean {
                    *v /= tile as f32;
                }

                let mut best_x_ratio = 0.0f32;
                let mut best_x_eb = 0.0f32;
                for ox in 0..b {
                    let mut b_sum = 0.0f32;
                    let mut b_cnt = 0usize;
                    let mut i_sum = 0.0f32;
                    let mut i_cnt = 0usize;
                    let mut active_b = 0usize;

                    for (dx, &c_val) in col_mean.iter().enumerate().take(tile) {
                        let gx_col = x0 + dx;
                        if gx_col == 0 {
                            continue;
                        }
                        if (gx_col % b) == ox {
                            b_sum += c_val;
                            b_cnt += 1;
                            if c_val >= cfg.min_boundary_contrast {
                                active_b += 1;
                            }
                        } else {
                            i_sum += c_val;
                            i_cnt += 1;
                        }
                    }

                    if b_cnt >= min_active_lines && i_cnt >= 2 && active_b >= min_active_lines {
                        let eb = b_sum / (b_cnt as f32);
                        let ei = i_sum / (i_cnt as f32);
                        let ratio = eb / (ei + 1e-4);
                        if eb >= cfg.min_boundary_contrast && ratio > best_x_ratio {
                            best_x_ratio = ratio;
                            best_x_eb = eb;
                        }
                    }
                }

                if best_x_ratio < 1.5 || best_x_eb < cfg.min_boundary_contrast {
                    continue;
                }

                let mut best_y_ratio = 0.0f32;
                let mut best_y_eb = 0.0f32;
                for oy in 0..b {
                    let mut b_sum = 0.0f32;
                    let mut b_cnt = 0usize;
                    let mut i_sum = 0.0f32;
                    let mut i_cnt = 0usize;
                    let mut active_b = 0usize;

                    for (dy, &r_val) in row_mean.iter().enumerate().take(tile) {
                        let gy_row = y0 + dy;
                        if gy_row == 0 {
                            continue;
                        }
                        if (gy_row % b) == oy {
                            b_sum += r_val;
                            b_cnt += 1;
                            if r_val >= cfg.min_boundary_contrast {
                                active_b += 1;
                            }
                        } else {
                            i_sum += r_val;
                            i_cnt += 1;
                        }
                    }

                    if b_cnt >= min_active_lines && i_cnt >= 2 && active_b >= min_active_lines {
                        let eb = b_sum / (b_cnt as f32);
                        let ei = i_sum / (i_cnt as f32);
                        let ratio = eb / (ei + 1e-4);
                        if eb >= cfg.min_boundary_contrast && ratio > best_y_ratio {
                            best_y_ratio = ratio;
                            best_y_eb = eb;
                        }
                    }
                }

                if best_y_eb >= cfg.min_boundary_contrast {
                    let combined_ratio = best_x_ratio.min(best_y_ratio);
                    if combined_ratio > best_ratio {
                        best_ratio = combined_ratio;
                        best_block_size = Some(b_u32);
                    }
                }
            }
        }
    }

    // 2. Local flat-block plateau density across 48x48 windows (4x4 micro-blocks).
    let mw = w / 4;
    let mh = h / 4;
    let mut cell_mean = vec![0.0f32; mw * mh];
    let mut cell_flat = vec![false; mw * mh];

    for my in 0..mh {
        for mx in 0..mw {
            let mut sum = 0.0f32;
            let base_y = my * 4;
            let base_x = mx * 4;
            for dy in 0..4 {
                let row_off = (base_y + dy) * w + base_x;
                for dx in 0..4 {
                    sum += y[row_off + dx];
                }
            }
            let m = sum / 16.0;
            let mut mad = 0.0f32;
            for dy in 0..4 {
                let row_off = (base_y + dy) * w + base_x;
                for dx in 0..4 {
                    mad += (y[row_off + dx] - m).abs();
                }
            }
            mad /= 16.0;
            let idx = my * mw + mx;
            cell_mean[idx] = m;
            cell_flat[idx] = mad < cfg.plateau_mad_max;
        }
    }

    let win_cells = (cfg.plateau_window_size as usize / 4)
        .max(4)
        .min(mw)
        .min(mh);
    let win_stride = (win_cells / 2).max(2);
    let mut max_plateau_fraction = 0.0f32;
    let mut max_cluster_count = 0usize;

    let mut mx_starts: Vec<usize> = (0..=mw.saturating_sub(win_cells))
        .step_by(win_stride)
        .collect();
    if mx_starts.last().copied().unwrap_or(0) + win_cells < mw {
        mx_starts.push(mw - win_cells);
    }
    let mut my_starts: Vec<usize> = (0..=mh.saturating_sub(win_cells))
        .step_by(win_stride)
        .collect();
    if my_starts.last().copied().unwrap_or(0) + win_cells < mh {
        my_starts.push(mh - win_cells);
    }

    for &my0 in &my_starts {
        for &mx0 in &mx_starts {
            let mut x_steps = 0usize;
            let mut y_steps = 0usize;
            let mut active_cells = 0usize;
            let total_cells = win_cells * win_cells;

            for dy in 0..win_cells {
                for dx in 0..win_cells {
                    let idx = (my0 + dy) * mw + (mx0 + dx);
                    if !cell_flat[idx] {
                        continue;
                    }
                    let m = cell_mean[idx];
                    let mut stepped = false;

                    if dx + 1 < win_cells {
                        let r_idx = idx + 1;
                        if cell_flat[r_idx] && (m - cell_mean[r_idx]).abs() > cfg.plateau_step_min {
                            x_steps += 1;
                            stepped = true;
                        }
                    }
                    if dx > 0 {
                        let l_idx = idx - 1;
                        if cell_flat[l_idx] && (m - cell_mean[l_idx]).abs() > cfg.plateau_step_min {
                            stepped = true;
                        }
                    }
                    if dy + 1 < win_cells {
                        let d_idx = idx + mw;
                        if cell_flat[d_idx] && (m - cell_mean[d_idx]).abs() > cfg.plateau_step_min {
                            y_steps += 1;
                            stepped = true;
                        }
                    }
                    if dy > 0 {
                        let u_idx = idx - mw;
                        if cell_flat[u_idx] && (m - cell_mean[u_idx]).abs() > cfg.plateau_step_min {
                            stepped = true;
                        }
                    }

                    if stepped {
                        active_cells += 1;
                    }
                }
            }

            // Require multi-directional flat-block checkerboard steps (avoids single cel-shaded edge).
            if x_steps >= 2 && y_steps >= 2 {
                let frac = (active_cells as f32) / (total_cells as f32);
                if frac > max_plateau_fraction {
                    max_plateau_fraction = frac;
                }
                if active_cells > max_cluster_count {
                    max_cluster_count = active_cells;
                }
            }
        }
    }

    let grid_triggered = best_ratio >= cfg.boundary_ratio_threshold;
    let plateau_triggered = max_cluster_count >= cfg.min_plateau_cluster
        && max_plateau_fraction >= cfg.plateau_fraction_threshold;
    let is_pixelated = grid_triggered || plateau_triggered;

    let reason = if grid_triggered && plateau_triggered {
        Some(format!(
            "grid+plateau mosaic detected (ratio={best_ratio:.2}, b={:?}, plateau={max_plateau_fraction:.3}, cluster={max_cluster_count})",
            best_block_size
        ))
    } else if grid_triggered {
        Some(format!(
            "periodic mosaic grid detected (ratio={best_ratio:.2} >= {:.2}, b={:?})",
            cfg.boundary_ratio_threshold, best_block_size
        ))
    } else if plateau_triggered {
        Some(format!(
            "flat-block plateau checkerboard detected (frac={max_plateau_fraction:.3}, cluster={max_cluster_count})"
        ))
    } else {
        None
    };

    MosaicAnalysis {
        is_already_pixelated: is_pixelated,
        blockiness_score: best_ratio,
        plateau_fraction: max_plateau_fraction,
        suspected_block_size: if grid_triggered {
            best_block_size
        } else {
            None
        },
        global_std: g_std,
        inter_frame_mad: None,
        reason,
    }
}

pub fn compute_inter_frame_mad(frames: &[RgbFrame]) -> Option<f32> {
    if frames.len() < 2 {
        return None;
    }
    let len = frames[0].data.len();
    if len == 0 || frames.iter().any(|f| f.data.len() != len) {
        return None;
    }
    let mut total_mad = 0.0f64;
    let pairs = frames.len() - 1;
    for t in 0..pairs {
        let a = &frames[t].data;
        let b = &frames[t + 1].data;
        let sum: u64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| u64::from(x.abs_diff(y)))
            .sum();
        total_mad += (sum as f64) / ((len as f64) * 255.0);
    }
    Some((total_mad / (pairs as f64)) as f32)
}

/// Evaluate whether a native-resolution decoded clip is clean (no pre-existing mosaic,
/// not blank/solid, and not static title-card when motion filtering is enabled).
pub fn is_clip_clean(frames: &[RgbFrame], cfg: &MosaicFilterConfig) -> (bool, MosaicAnalysis) {
    if frames.is_empty() {
        return (
            false,
            MosaicAnalysis {
                is_already_pixelated: true,
                blockiness_score: 0.0,
                plateau_fraction: 0.0,
                suspected_block_size: None,
                global_std: 0.0,
                inter_frame_mad: None,
                reason: Some("empty clip".to_string()),
            },
        );
    }

    let inter_mad = compute_inter_frame_mad(frames);
    if cfg.enable_motion_filter
        && let Some(mad) = inter_mad
        && mad < cfg.min_inter_frame_mad
    {
        return (
            false,
            MosaicAnalysis {
                is_already_pixelated: true,
                blockiness_score: 0.0,
                plateau_fraction: 0.0,
                suspected_block_size: None,
                global_std: 0.0,
                inter_frame_mad: Some(mad),
                reason: Some(format!(
                    "static clip (inter_frame_mad={mad:.5} < {:.5})",
                    cfg.min_inter_frame_mad
                )),
            },
        );
    }

    let mut worst_rejected: Option<MosaicAnalysis> = None;
    let mut max_score_clean: Option<MosaicAnalysis> = None;

    for frame in frames {
        let mut analysis = analyze_frame_pixelation_with_config(frame, cfg);
        analysis.inter_frame_mad = inter_mad;
        if analysis.is_already_pixelated {
            let replace = worst_rejected.as_ref().is_none_or(|prev| {
                analysis.blockiness_score.max(analysis.plateau_fraction)
                    > prev.blockiness_score.max(prev.plateau_fraction)
            });
            if replace {
                worst_rejected = Some(analysis);
            }
        } else {
            let replace = max_score_clean
                .as_ref()
                .is_none_or(|prev| analysis.blockiness_score > prev.blockiness_score);
            if replace {
                max_score_clean = Some(analysis);
            }
        }
    }

    if let Some(rejected) = worst_rejected {
        return (false, rejected);
    }

    (
        true,
        max_score_clean.unwrap_or(MosaicAnalysis {
            is_already_pixelated: false,
            blockiness_score: 0.0,
            plateau_fraction: 0.0,
            suspected_block_size: None,
            global_std: 0.0,
            inter_frame_mad: inter_mad,
            reason: None,
        }),
    )
}
