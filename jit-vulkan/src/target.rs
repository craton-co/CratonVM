// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! What a Vulkan device can do, filtered to what SPIR-V lowering asks.

/// The Vulkan device a kernel is lowered for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanTarget {
    /// Device name, for diagnostics only.
    pub device_name: String,
    /// `shaderFloat64`.
    pub float64: bool,
    /// `shaderInt64`.
    pub int64: bool,
    /// `shaderDenormPreserveFloat32` and `shaderSignedZeroInfNanPreserveFloat32`
    /// (`VK_KHR_shader_float_controls`). Without both, a 32-bit float
    /// kernel may flush denormals or drop NaN/Inf/-0 handling, which Java
    /// forbids, so such kernels are refused unless `approx_math` is set.
    pub float_controls_f32: bool,
    /// The same two properties for 64-bit floats.
    pub float_controls_f64: bool,
    /// `maxPushConstantsSize`: the scalar arguments live in one
    /// push-constant block.
    pub max_push_constants_size: u32,
    /// `--gpu-approx-math`: admit operations Vulkan does not
    /// round exactly (`/`, `sqrt`, `fma`) and devices without float
    /// controls.
    pub approx_math: bool,
}

impl Default for VulkanTarget {
    /// A device that can run every kernel exactly: what the golden
    /// manifest is rendered for.
    fn default() -> Self {
        Self {
            device_name: "Generic Vulkan 1.1 device".to_string(),
            float64: true,
            int64: true,
            float_controls_f32: true,
            float_controls_f64: true,
            max_push_constants_size: 128,
            approx_math: false,
        }
    }
}
