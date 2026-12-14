use burn::module::Module;
use burn::nn::conv::{Conv2d, Conv2dConfig, Conv3d, Conv3dConfig};
use burn::nn::interpolate::{Interpolate2d, Interpolate2dConfig, InterpolateMode};
use burn::nn::{
    GroupNorm, GroupNormConfig, LeakyRelu, LeakyReluConfig, Linear, LinearConfig, PaddingConfig2d,
    PaddingConfig3d,
};
use burn::tensor::Tensor;
use burn::tensor::activation::sigmoid;
use burn::tensor::backend::Backend;

/// Computes the largest divisor of `channels` not exceeding `requested_groups`.
pub fn effective_num_groups(channels: usize, requested_groups: usize) -> usize {
    let target = requested_groups.max(1).min(channels.max(1));
    for g in (1..=target).rev() {
        if channels.is_multiple_of(g) {
            return g;
        }
    }
    1
}

/// 2D Pre-activation residual block: `GroupNorm -> LeakyRelu -> Conv2d(3x3) -> GroupNorm -> LeakyRelu -> Conv2d(3x3) + skip`.
#[derive(Module, Debug)]
pub struct ResBlock2d<B: Backend> {
    pub norm1: GroupNorm<B>,
    pub act1: LeakyRelu,
    pub conv1: Conv2d<B>,
    pub norm2: GroupNorm<B>,
    pub act2: LeakyRelu,
    pub conv2: Conv2d<B>,
}

impl<B: Backend> ResBlock2d<B> {
    pub fn new(
        channels: usize,
        num_groups: usize,
        leaky_relu_slope: f64,
        device: &B::Device,
    ) -> Self {
        let groups = effective_num_groups(channels, num_groups);
        let norm1 = GroupNormConfig::new(groups, channels).init(device);
        let act1 = LeakyReluConfig::new()
            .with_negative_slope(leaky_relu_slope)
            .init();
        let conv1 = Conv2dConfig::new([channels, channels], [3, 3])
            .with_padding(PaddingConfig2d::Same)
            .init(device);
        let norm2 = GroupNormConfig::new(groups, channels).init(device);
        let act2 = LeakyReluConfig::new()
            .with_negative_slope(leaky_relu_slope)
            .init();
        let conv2 = Conv2dConfig::new([channels, channels], [3, 3])
            .with_padding(PaddingConfig2d::Same)
            .init(device);

        Self {
            norm1,
            act1,
            conv1,
            norm2,
            act2,
            conv2,
        }
    }

    pub fn forward(&self, x: Tensor<B, 4>) -> Tensor<B, 4> {
        let h = self.norm1.forward(x.clone());
        let h = self.act1.forward(h);
        let h = self.conv1.forward(h);
        let h = self.norm2.forward(h);
        let h = self.act2.forward(h);
        let h = self.conv2.forward(h);
        x + h
    }
}

/// Squeeze-and-Excitation channel attention block over `[N, C, H, W]`.
#[derive(Module, Debug)]
pub struct ChannelSE<B: Backend> {
    pub fc1: Linear<B>,
    pub act: LeakyRelu,
    pub fc2: Linear<B>,
}

impl<B: Backend> ChannelSE<B> {
    pub fn new(
        channels: usize,
        reduction: usize,
        leaky_relu_slope: f64,
        device: &B::Device,
    ) -> Self {
        let hidden = (channels / reduction.max(1)).max(4);
        let fc1 = LinearConfig::new(channels, hidden).init(device);
        let act = LeakyReluConfig::new()
            .with_negative_slope(leaky_relu_slope)
            .init();
        let fc2 = LinearConfig::new(hidden, channels).init(device);
        Self { fc1, act, fc2 }
    }

    pub fn forward(&self, x: Tensor<B, 4>) -> Tensor<B, 4> {
        let [n, c, _, _] = x.dims();
        let pooled = x.clone().mean_dims(&[2, 3]).reshape([n, c]);
        let h = self.act.forward(self.fc1.forward(pooled));
        let scale = sigmoid(self.fc2.forward(h)).reshape([n, c, 1, 1]);
        x * scale
    }
}

/// 3D spatio-temporal residual fusion block over `[B, C, T, H, W]`.
#[derive(Module, Debug)]
pub struct TemporalConv3dFuse<B: Backend> {
    pub conv1: Conv3d<B>,
    pub act: LeakyRelu,
    pub conv2: Conv3d<B>,
}

impl<B: Backend> TemporalConv3dFuse<B> {
    pub fn new(channels: usize, leaky_relu_slope: f64, device: &B::Device) -> Self {
        let conv1 = Conv3dConfig::new([channels, channels], [3, 3, 3])
            .with_padding(PaddingConfig3d::Same)
            .init(device);
        let act = LeakyReluConfig::new()
            .with_negative_slope(leaky_relu_slope)
            .init();
        let conv2 = Conv3dConfig::new([channels, channels], [3, 3, 3])
            .with_padding(PaddingConfig3d::Same)
            .init(device);
        Self { conv1, act, conv2 }
    }

    pub fn forward(&self, x: Tensor<B, 5>) -> Tensor<B, 5> {
        let h = self.conv1.forward(x.clone());
        let h = self.act.forward(h);
        let h = self.conv2.forward(h);
        x + h
    }
}

/// 2x spatial upsampling block using `InterpolateMode::Nearest` followed by `Conv2d(3x3, Same)`.
///
/// Burn 0.21.0 `burn-cubecl` `interpolate_backward` panics for `Bilinear`/`Bicubic`/`Lanczos3`;
/// only `InterpolateMode::Nearest` supports autodiff backward on CUDA.
#[derive(Module, Debug)]
pub struct NearestConvUpsample<B: Backend> {
    pub interp: Interpolate2d,
    pub conv: Conv2d<B>,
}

impl<B: Backend> NearestConvUpsample<B> {
    pub fn new(in_channels: usize, out_channels: usize, device: &B::Device) -> Self {
        let interp = Interpolate2dConfig::new()
            .with_scale_factor(Some([2.0, 2.0]))
            .with_mode(InterpolateMode::Nearest)
            .init();
        let conv = Conv2dConfig::new([in_channels, out_channels], [3, 3])
            .with_padding(PaddingConfig2d::Same)
            .init(device);
        Self { interp, conv }
    }

    pub fn forward(&self, x: Tensor<B, 4>) -> Tensor<B, 4> {
        let up = self.interp.forward(x);
        self.conv.forward(up)
    }
}
