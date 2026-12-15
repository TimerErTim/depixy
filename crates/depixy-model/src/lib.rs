//! Spatio-temporal anime video depixelizer model, losses, and metrics.

pub mod blocks;
pub mod config;
pub mod loss;
pub mod model;

pub use blocks::{
    ChannelSE, NearestConvUpsample, ResBlock2d, SpaceToDepthDownsample, SpatioTemporalWindowBlock,
    conv2d_amp, linear_amp, partition_spatiotemporal_windows, select_window_size,
    temporal_shift_5d, unpartition_spatiotemporal_windows,
};
pub use config::{DepixyLossConfig, DepixyModelConfig};
pub use loss::{DepixyLossBreakdown, DepixyMetrics, compute_depixy_loss, compute_depixy_metrics};
pub use model::{DepixyNet, DepixyOutput};
