use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use depixy_model::{DepixyLossConfig, DepixyModelConfig};
use depixy_train::{TrainConfig, ValidateConfig, run_training, run_validation};

#[derive(Parser, Debug)]
#[command(
    name = "depixy-train",
    about = "Spatio-temporal anime video depixelizer trainer & validator (Burn 0.21)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run infinite or bounded depixelizer training loop.
    Train(TrainArgs),
    /// Evaluate a saved checkpoint on validation batches.
    Validate(ValidateArgs),
}

fn default_tb_dir() -> PathBuf {
    std::env::var_os("TENSORBOARD_LOG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("out/tensorboard-logs"))
}

#[derive(Args, Debug)]
struct TrainArgs {
    /// Explicit dataset directory (overrides DEPIXY_DATA_DIR and automatic discovery).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Directory for saving/resuming checkpoints.
    #[arg(long, default_value = "out/checkpoints/default")]
    checkpoint_dir: PathBuf,

    /// TensorBoard event output directory (defaults to $TENSORBOARD_LOG_DIR or out/tensorboard-logs).
    #[arg(long)]
    tb_dir: Option<PathBuf>,

    /// Resume from checkpoint ('latest' or integer step S).
    #[arg(long)]
    resume: Option<String>,

    /// Maximum global training steps (omitted = infinite training loop).
    #[arg(long)]
    max_steps: Option<usize>,

    /// Clips per training batch.
    #[arg(long, default_value_t = 2)]
    batch_size: usize,

    /// Consecutive frames per clip.
    #[arg(long, default_value_t = 5)]
    seq_len: usize,

    /// Spatial crop/resize height & width (must be divisible by 8).
    #[arg(long, default_value_t = 256)]
    image_size: usize,

    /// Peak learning rate.
    #[arg(long, default_value_t = 3e-4)]
    lr: f64,

    /// Linear warmup steps.
    #[arg(long, default_value_t = 50)]
    warmup_steps: usize,

    /// Optional cosine annealing cycle length in steps.
    #[arg(long)]
    lr_cycle_steps: Option<usize>,

    /// Log training scalars every N steps.
    #[arg(long, default_value_t = 10)]
    log_every: usize,

    /// Evaluate fixed validation batch every N steps.
    #[arg(long, default_value_t = 100)]
    val_every: usize,

    /// Save atomic checkpoint every N steps.
    #[arg(long, default_value_t = 250)]
    checkpoint_every: usize,

    /// Log TensorBoard comparison image grid every N steps.
    #[arg(long, default_value_t = 100)]
    tb_image_every: usize,

    /// Number of most recent checkpoints to retain.
    #[arg(long, default_value_t = 5)]
    keep_last_checkpoints: usize,

    /// Deterministic seed.
    #[arg(long, default_value_t = 42)]
    seed: u64,
}

#[derive(Args, Debug)]
struct ValidateArgs {
    /// Explicit dataset directory (overrides DEPIXY_DATA_DIR and automatic discovery).
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Checkpoint to evaluate ('latest' or integer step S).
    #[arg(long, default_value = "latest")]
    checkpoint: String,

    /// Directory containing checkpoints.
    #[arg(long, default_value = "out/checkpoints/default")]
    checkpoint_dir: PathBuf,

    /// Optional TensorBoard directory for logging validation scalars and sample grid.
    #[arg(long)]
    tb_dir: Option<PathBuf>,

    /// Number of validation batches to evaluate.
    #[arg(long, default_value_t = 4)]
    num_batches: usize,

    /// Clips per validation batch.
    #[arg(long, default_value_t = 2)]
    batch_size: usize,

    /// Consecutive frames per clip.
    #[arg(long, default_value_t = 5)]
    seq_len: usize,

    /// Spatial height & width (must be divisible by 8).
    #[arg(long, default_value_t = 256)]
    image_size: usize,

    /// Deterministic seed.
    #[arg(long, default_value_t = 42)]
    seed: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Train(args) => {
            let tb_dir = args.tb_dir.unwrap_or_else(default_tb_dir);
            let cfg = TrainConfig {
                data_dir: args.data_dir,
                checkpoint_dir: args.checkpoint_dir,
                tb_dir,
                resume: args.resume,
                max_steps: args.max_steps,
                batch_size: args.batch_size,
                seq_len: args.seq_len,
                image_size: args.image_size,
                lr: args.lr,
                warmup_steps: args.warmup_steps,
                lr_cycle_steps: args.lr_cycle_steps,
                log_every: args.log_every,
                val_every: args.val_every,
                checkpoint_every: args.checkpoint_every,
                tb_image_every: args.tb_image_every,
                keep_last_checkpoints: args.keep_last_checkpoints,
                seed: args.seed,
                model_config: DepixyModelConfig::default(),
                loss_config: DepixyLossConfig::default(),
                use_synthetic_for_test: false,
                num_workers: 4,
                run_id: "default".to_string(),
            };

            #[cfg(feature = "cuda")]
            {
                use burn::backend::{Autodiff, Cuda, cuda::CudaDevice};
                let device = CudaDevice::default();
                run_training::<Autodiff<Cuda>>(&cfg, &device)?;
            }

            #[cfg(not(feature = "cuda"))]
            {
                use burn::backend::{Autodiff, Flex, flex::FlexDevice};
                let device = FlexDevice;
                run_training::<Autodiff<Flex>>(&cfg, &device)?;
            }
        }
        Command::Validate(args) => {
            let cfg = ValidateConfig {
                data_dir: args.data_dir,
                checkpoint_dir: args.checkpoint_dir,
                checkpoint: args.checkpoint,
                tb_dir: args.tb_dir,
                num_batches: args.num_batches,
                batch_size: args.batch_size,
                seq_len: args.seq_len,
                image_size: args.image_size,
                seed: args.seed,
                loss_config: DepixyLossConfig::default(),
                use_synthetic_for_test: false,
            };

            #[cfg(feature = "cuda")]
            {
                use burn::backend::{Cuda, cuda::CudaDevice};
                let device = CudaDevice::default();
                run_validation::<Cuda>(&cfg, &device)?;
            }

            #[cfg(not(feature = "cuda"))]
            {
                use burn::backend::{Flex, flex::FlexDevice};
                let device = FlexDevice;
                run_validation::<Flex>(&cfg, &device)?;
            }
        }
    }

    Ok(())
}
