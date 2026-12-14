# Project Memory & Learnings (`depixy`)

## 1. Repository & Workspace Architecture
- Replaced scaffolded `plagiarinator` template crates/scripts with a 4-crate Burn `0.21.0` Rust workspace (`resolver = "2"`, `edition = "2024"`):
  - `crates/tensorboard-logger`: Pure-Rust TFRecord/TFEvent writer (`crc32c 0.6.8`, `png 0.18`).
  - `crates/depixy-data`: Video discovery, `ffprobe`/`ffmpeg` raw RGB clip streaming, mosaic detection/filtering, temporally-stable random-region pixelation, JPEG simulation, and clip-consistent anime augmentations.
  - `crates/depixy-model`: Spatio-temporal U-Net (`DepixyNet<B>`) with `cuda = ["burn/cuda"]`.
  - `crates/depixy-train`: Custom infinite/bounded CUDA training loop, atomic checkpointing, validation, and TensorBoard logging (`cuda = ["burn/cuda", "depixy-model/cuda"]`).
- `mise.toml` manages `CUDA_PATH`, `LD_LIBRARY_PATH`, `TENSORBOARD_LOG_DIR`, and all build/test/train/TensorBoard tasks.

## 2. Environment & User-Local CUDA NVRTC Provisioning
- **Host**: openSUSE Tumbleweed on WSL2, NVIDIA GeForce RTX 2080 (8192 MiB VRAM), `/usr/lib/wsl/lib/libcuda.so.1`, Rust nightly (`rustc 1.101.0-nightly`).
- **No system CUDA Toolkit / no passwordless sudo**: `/usr/local/cuda` and `nvcc` are absent.
- **NVRTC runtime requirement**: `cubecl-cuda 0.10.0` + `cudarc 0.19.8` compile PTX kernels at runtime via NVRTC and fail unless:
  1. `CUDA_PATH` points to a directory with `include/` (`cuda_fp16.h`, `cuda_bf16.h`, `nvrtc.h`, etc.) and `include/cccl/`.
  2. `LD_LIBRARY_PATH` contains `libnvrtc.so` (symlinked to `libnvrtc.so.12`) and `libnvrtc-builtins.so.12.9`, plus `/usr/lib/wsl/lib`.
- **Idempotent `uv` solution**: `mise run setup:cuda` installs `nvidia-cuda-nvrtc-cu12`, `nvidia-cuda-runtime-cu12`, and `nvidia-cuda-cccl-cu12` into `.cuda-env/pkgs` via `uv pip install --target`, then links `.cuda-env/cuda_home/include` (including `cccl/` -> `cuda_cccl/include`) and `.cuda-env/nvrtc_lib/libnvrtc.so`.

## 3. Burn 0.21.0 Constraints & APIs
- **`InterpolateMode::Nearest` autodiff constraint**: In `burn-cubecl-0.21.0/src/kernel/interpolate/base.rs`, `interpolate_backward` panics for `Bilinear`, `Bicubic`, and `Lanczos3` on JIT/CUDA backends. Only `InterpolateMode::Nearest` supports backward autodiff; all decoder upsampling must use `InterpolateMode::Nearest` followed by `Conv2d`.
- **Checkpointing APIs**:
  - Models save/load via `burn_store::BurnpackStore::from_file(...).auto_extension(false)` (`model_{step}.bpk`).
  - Optimizers (`OptimizerAdaptor`) implement `Optimizer::to_record()` and `Optimizer::load_record()`, **not** `ModuleSnapshot`.
  - `burn::record::NamedMpkFileRecorder::<FullPrecisionSettings>::new()` calls `PathBuf::set_extension("mpk")`, which strips a `.tmp` suffix if appended directly. Atomic checkpointing must stage files in a temporary `.staging_{step}/` directory before `std::fs::rename` into `<checkpoint_dir>/`.

## 4. Video Decoding (`libopenh264`) & Dataset Paths
- **FFmpeg / `libopenh264`**: `ffmpeg` / `ffprobe` (`9.1`) use `libopenh264`. Some SD `.mp4` files emit `[libopenh264] DecodeFrame failed` on corrupted frames/packets. Decoders must pipe `rawvideo -pix_fmt rgb24`, avoid pipe deadlocks (`Stdio::null()` on stdin/stderr), explicitly `.kill()`/`.wait()` child processes, and skip truncated/corrupted clips gracefully on short reads.
- **Dataset path resolution**:
  - Literal `/mnt/chaotix-nas/tim.pe/resources/videos/anime/h-version` is not mounted at that exact path on this host.
  - Identical dataset exists at `/mnt/chaotix-nas/tim.pe/resources/assets/videos/misc/homework/Hentai` and local mirror `/mnt/f/Videos/Anime/HVersion` (3,454 `.mp4` files across `HD/` and `SD/`).
  - Discovery priority: `--data-dir` / `DEPIXY_DATA_DIR` -> `/mnt/chaotix-nas/tim.pe/resources/videos/anime/h-version` -> `/mnt/chaotix-nas/tim.pe/resources/assets/videos/misc/homework/Hentai` -> `/mnt/f/Videos/Anime/HVersion`.
  - Never fall back silently to synthetic clips in production `train` / `validate`.

## 5. TensorBoard & `jj` Workflow
- TensorBoard `2.22.0` runs cleanly via `uvx --from tensorboard tensorboard --bind_all --logdir $TENSORBOARD_LOG_DIR`.
- Pure-Rust `TensorBoardLogger` encodes `Summary.Image` (`field 4`, `colorspace=3` RGB PNG) and renders `build_depixy_comparison_grid` (`[Input | Target | Prediction | Mask]` across `T` frames). Independent `EventAccumulator` verification confirmed 17 scalar tags and `1030x1288` PNG payloads (`val/depixy_sample`) decode cleanly.
- Version control uses `jj` (`0.45.1`) with bookmark `main` and git remotes `chaotix` and `github` (always pass `--no-pager` on `jj`).

## 6. M3/M4/M5 Implementation & Verification Learnings
- **Mosaic detection & calibration (`depixy-data`)**:
  - Must run on native-resolution decoded frames (`decode_clip_native`) before crop/Lanczos downscaling, because resizing blurs grid boundaries.
  - Adaptive tile window `(b * 4).max(tile_size)` prevents isolated anime line edges from false-triggering at large `b` (`24, 32`), while tiled `48x48` `4x4` micro-block plateau density catches localized `20%`-area and JPEG-compressed mosaics.
  - Rejects near-solid fades (`global_std < 0.03`) and static title cards (`inter_frame_mad < 0.002`).
- **Burn 0.21.0 checkpointing & CUDA training (`depixy-model`, `depixy-train`)**:
  - `AdamWConfig` (`weight_decay = 1e-4`, `GradientClippingConfig::Norm(1.0)`) + `DepixyNet` (`base_channels = 32`, `Conv3d` temporal bottleneck, `GroupNorm(8)`, `InterpolateMode::Nearest` upsampling) trains cleanly on `Autodiff<Cuda>` on the 8 GiB RTX 2080 at `[B=2, T=5, 3, 256, 256]`.
  - First-ever CUDA run compiles PTX kernels via NVRTC + CubeCL autotuner (`~230s` on step 1, cached thereafter); steady-state `256x256` NAS-streamed steps run at `~9s/step` with `num_workers = 4`.
  - Atomic checkpoint staging in `<checkpoint_dir>/.staging_{step}/` writes `model_{step}.bpk`, `optimizer_{step}.mpk` (passing path without `.mpk` to `NamedMpkFileRecorder`), and `meta_{step}.json`, renaming `meta_{step}.json` last before pruning old steps.
  - On resume, seeding the training `ClipBatchLoader` with `seed + start_step * golden_ratio` avoids replaying step 1 batches while keeping `val_batch` deterministically fixed (`seed ^ 0x5641_4c01`).
  - Bounded 60-step real-dataset CUDA smoke run (`mise run train:smoke`) dropped training loss (`0.0814` -> `0.0620`) and validation loss (`0.0864` -> `0.0850`) while achieving `psnr_masked_pred = 19.09 dB > psnr_masked_input = 19.08 dB`, `psnr_unmasked_pred = 36.81 dB` (`>= 30.0 dB`), and `temporal_consistency_error = 0.0233` (`< 0.08`).

