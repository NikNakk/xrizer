mod d3d11;
#[cfg(target_os = "windows")]
mod d3d11_gl;
#[cfg(target_os = "windows")]
mod d3d11_stage;
#[cfg(target_os = "windows")]
mod d3d11_timing;
#[cfg(target_os = "linux")]
mod gl;
#[cfg(not(target_os = "linux"))]
mod gl_stub;
mod vulkan;
mod vulkan_stage;
mod vulkan_timing;

pub use d3d11::D3D11Data;
use derive_more::{From, TryInto};
#[cfg(target_os = "linux")]
pub use gl::GlData;
#[cfg(not(target_os = "linux"))]
pub use gl_stub::GlData;
use openvr as vr;
use openxr as xr;
pub use vulkan::VulkanData;

/// Completed application-queue timestamp interval, not compositor or scanout time.
#[derive(Clone, Copy, Debug)]
pub struct ApplicationGpuTiming {
    pub frame: u32,
    pub system_seconds: f64,
    pub client_interval_ms: f32,
    pub pre_submit_gpu_ms: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct GpuTiming {
    pub frame: u32,
    pub milliseconds: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct SubmittedDepth {
    pub extent: xr::Extent2Di,
    pub min_depth: f32,
    pub max_depth: f32,
    pub near_z: f32,
    pub far_z: f32,
}

/// Depth texture candidate discovered automatically (e.g. via DXMT auto-depth) when
/// the application did not pass `Submit_TextureWithDepth`.
#[derive(Clone, Copy, Debug)]
pub struct AutoDepthCandidate {
    pub handle: *mut std::ffi::c_void,
    pub min_depth: f32,
    pub max_depth: f32,
    pub near_z: f32,
    pub far_z: f32,
}

/// Extract OpenXR `XrCompositionLayerDepthInfoKHR` `(min_depth, max_depth, near_z, far_z)`
/// from OpenVR's `VRTextureDepthInfo_t::mProjection` and `vRange`.
/// Supports standard-Z (`near < far`), reversed-Z (`near > far`), and infinite-far projections.
pub fn extract_depth_planes(
    proj: &vr::HmdMatrix44_t,
    range: [f32; 2],
) -> Option<(f32, f32, f32, f32)> {
    let min_depth = if range[0].is_finite() { range[0] } else { 0.0 };
    let max_depth = if range[1].is_finite() && range[1] != min_depth {
        range[1]
    } else {
        1.0
    };
    let m22 = proj.m[2][2];
    let m23 = proj.m[2][3];
    if !m22.is_finite() || !m23.is_finite() || m23.abs() < 1e-9 {
        return None;
    }
    // Right-handed OpenVR projection: z_ndc(d) = -m22 + m23 / d (with d = -z_cam > 0).
    // At z_ndc = 0: d0 = m23 / m22. At z_ndc = 1: d1 = m23 / (1 + m22).
    let d_at = |z: f32| -> f32 {
        let denom = z + m22;
        if denom.abs() < 1e-7 {
            f32::INFINITY
        } else {
            m23 / denom
        }
    };
    let near_z = d_at(0.0);
    let far_z = d_at(1.0);
    if !(near_z > 0.0 && far_z > 0.0) {
        return None;
    }
    Some((min_depth, max_depth, near_z, far_z))
}

pub trait GraphicsBackend: Into<SupportedBackend> {
    fn supports_format_conversion() -> bool {
        true
    }
    fn requires_gpu_timing() -> bool {
        false
    }
    /// Whether copies already apply inverted bounds, so the layer must not be flipped.
    fn copies_apply_inverted_bounds(&self) -> bool {
        false
    }
    fn begin_gpu_timing(&mut self, _frame: u32) {}
    fn finish_gpu_timing(&mut self) {}
    fn poll_gpu_timings(&mut self) -> Vec<GpuTiming> {
        Vec::new()
    }
    type Api: xr::Graphics + 'static;
    type OpenVrTexture: Copy;
    type NiceFormat: std::fmt::Debug;

    fn to_nice_format(format: <Self::Api as xr::Graphics>::Format) -> Self::NiceFormat;

    fn session_create_info(&self) -> <Self::Api as xr::Graphics>::SessionCreateInfo;

    /// Returns None if the texture is invalid.
    fn get_texture(texture: &vr::Texture_t) -> Option<Self::OpenVrTexture>;

    fn swapchain_info_for_texture(
        &self,
        texture: Self::OpenVrTexture,
        bounds: vr::VRTextureBounds_t,
        color_space: vr::EColorSpace,
    ) -> xr::SwapchainCreateInfo<Self::Api>;

    fn store_swapchain_images(
        &mut self,
        images: Vec<<Self::Api as xr::Graphics>::SwapchainImage>,
        format: <Self::Api as xr::Graphics>::Format,
    );

    fn copy_texture_to_swapchain(
        &self,
        eye: vr::EVREye,
        texture: Self::OpenVrTexture,
        color_space: vr::EColorSpace,
        bounds: vr::VRTextureBounds_t,
        image_index: usize,
        submit_flags: vr::EVRSubmitFlags,
    ) -> xr::Extent2Di;

    fn copy_overlay_to_swapchain(
        &mut self,
        texture: Self::OpenVrTexture,
        bounds: vr::VRTextureBounds_t,
        image_index: usize,
    ) -> xr::Extent2Di;

    /// Swapchain to create for a stage override when the application has not
    /// submitted a frame yet; None if the backend cannot draw stages.
    fn stage_swapchain_info(
        &self,
        _width: u32,
        _height: u32,
    ) -> Option<xr::SwapchainCreateInfo<Self::Api>> {
        None
    }

    /// Check before changing application swapchains for a stage override.
    fn supports_stage_rendering(&self) -> bool {
        self.stage_swapchain_info(1, 1).is_some()
    }

    fn render_stage(
        &mut self,
        _stage: &crate::stage::StageAsset,
        _views: &[xr::View; 2],
        _image_index: usize,
        _extent: xr::Extent2Di,
    ) -> Result<(), String> {
        Err("stage overrides are unsupported by this graphics backend".into())
    }

    fn clear_stage(&mut self) {}
    fn gpu_timing_requested(&self) -> bool {
        false
    }
    fn begin_application_gpu_timing(&mut self, _frame: u32, _seconds: f64) {}
    fn end_application_gpu_timing(&mut self) {}
    fn application_gpu_timing(&mut self, _frames_ago: u32) -> Option<ApplicationGpuTiming> {
        None
    }

    fn depth_swapchain_info_for_texture(
        &self,
        _depth_handle: *mut std::ffi::c_void,
        _bounds: vr::VRTextureBounds_t,
    ) -> Option<xr::SwapchainCreateInfo<Self::Api>> {
        None
    }

    fn store_depth_swapchain_images(
        &mut self,
        _images: Vec<<Self::Api as xr::Graphics>::SwapchainImage>,
        _format: <Self::Api as xr::Graphics>::Format,
    ) {
    }

    fn copy_depth_to_swapchain(
        &self,
        _eye: vr::EVREye,
        _depth_handle: *mut std::ffi::c_void,
        _bounds: vr::VRTextureBounds_t,
        _image_index: usize,
        _submit_flags: vr::EVRSubmitFlags,
    ) -> Option<xr::Extent2Di> {
        None
    }

    fn auto_depth_for_eye(
        &self,
        _eye: vr::EVREye,
        _color_texture: Self::OpenVrTexture,
        _bounds: vr::VRTextureBounds_t,
        _clip_planes: crate::system::RecordedClipPlanes,
    ) -> Option<AutoDepthCandidate> {
        None
    }

    fn release_auto_depth_handle(&self, _handle: *mut std::ffi::c_void) {}
}

#[derive(macros::Backends, TryInto, From)]
#[try_into(owned, ref)]
#[allow(clippy::large_enum_variant)]
pub enum SupportedBackend {
    D3D11(D3D11Data),
    Vulkan(VulkanData),
    OpenGL(GlData),
    #[cfg(test)]
    Fake(crate::compositor::FakeGraphicsData),
}

impl<B> GraphicsEnum<B> for SupportedBackend
where
    B: GraphicsBackend + TryFrom<Self>,
{
    type Inner = B;
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use supported_apis_enum;
#[allow(clippy::single_component_path_imports)]
pub(crate) use supported_backends_enum;

// These traits are used to commit some type crimes, see macros::any_graphics
// None of them should be manually implemented
pub trait GraphicsEnum<G>: Sized {
    type Inner: TryFrom<Self>;
}

pub trait WithAnyGraphicsParams {
    type Args;
    type Ret;
}

pub trait WithAnyGraphics<G>: WithAnyGraphicsParams {
    type GraphicsEnum: GraphicsEnum<G>;
    fn with_any_graphics(
        inner: &<Self::GraphicsEnum as GraphicsEnum<G>>::Inner,
        args: Self::Args,
    ) -> Self::Ret;
}

pub trait WithAnyGraphicsMut<G>: WithAnyGraphicsParams {
    type GraphicsEnum: GraphicsEnum<G>;
    fn with_any_graphics(
        inner: &mut <Self::GraphicsEnum as GraphicsEnum<G>>::Inner,
        args: Self::Args,
    ) -> Self::Ret;
}

pub trait WithAnyGraphicsOwned<G>: WithAnyGraphicsParams {
    type GraphicsEnum: GraphicsEnum<G>;
    fn with_any_graphics(
        inner: <Self::GraphicsEnum as GraphicsEnum<G>>::Inner,
        args: Self::Args,
    ) -> Self::Ret;
}

impl SupportedBackend {
    pub fn is_texture_type_supported(texture_type: vr::ETextureType) -> bool {
        match texture_type {
            vr::ETextureType::DirectX => cfg!(target_os = "windows"),
            vr::ETextureType::Vulkan => true,
            vr::ETextureType::OpenGL => cfg!(any(target_os = "linux", target_os = "windows")),
            #[cfg(test)]
            vr::ETextureType::Reserved => true,
            _ => false,
        }
    }

    pub fn new(texture: &vr::Texture_t, _bounds: vr::VRTextureBounds_t) -> Option<Self> {
        match texture.eType {
            vr::ETextureType::DirectX => D3D11Data::new(texture).map(Self::D3D11),
            vr::ETextureType::Vulkan => {
                let vk_texture = unsafe { &*(texture.handle as *const vr::VRVulkanTextureData_t) };
                Some(Self::Vulkan(VulkanData::new(vk_texture)))
            }
            // Windows: a D3D11 session fed by CPU copies of the GL texture.
            #[cfg(target_os = "windows")]
            vr::ETextureType::OpenGL => D3D11Data::new_for_gl().map(Self::D3D11),
            #[cfg(not(target_os = "windows"))]
            vr::ETextureType::OpenGL => GlData::new().map(Self::OpenGL),
            #[cfg(test)]
            vr::ETextureType::Reserved => Some(Self::Fake(
                crate::compositor::FakeGraphicsData::new(texture),
            )),
            other => panic!("Unsupported texture type: {other:?}"),
        }
    }
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    fn make_proj(m22: f32, m23: f32, m32: f32) -> vr::HmdMatrix44_t {
        let mut m = [[0.0f32; 4]; 4];
        m[0][0] = 1.0;
        m[1][1] = 1.0;
        m[2][2] = m22;
        m[2][3] = m23;
        m[3][2] = m32;
        vr::HmdMatrix44_t { m }
    }

    #[test]
    fn extract_standard_right_handed_depth_planes() {
        let near = 0.1f32;
        let far = 1000.0f32;
        // OpenVR GetProjectionMatrix (D3D [0,1], right-handed z_eye < 0):
        // m22 = -far / (far - near), m23 = -(far * near) / (far - near), m32 = -1
        let m22 = -far / (far - near);
        let m23 = -(far * near) / (far - near);
        let proj = make_proj(m22, m23, -1.0);
        let (min_d, max_d, n, f) = extract_depth_planes(&proj, [0.0, 1.0]).expect("planes");
        assert_eq!((min_d, max_d), (0.0, 1.0));
        assert!((n - near).abs() < 1e-4, "near={n}");
        assert!((f - far).abs() < 1e-1, "far={f}");
    }

    #[test]
    fn extract_reversed_z_depth_planes() {
        let near = 0.05f32;
        let far = 500.0f32;
        // Reversed-Z [0,1]: depth=1 at near, depth=0 at far
        // m22 = near / (far - near), m23 = (far * near) / (far - near), m32 = -1
        let m22 = near / (far - near);
        let m23 = (far * near) / (far - near);
        let proj = make_proj(m22, m23, -1.0);
        let (min_d, max_d, n, f) = extract_depth_planes(&proj, [0.0, 1.0]).expect("planes");
        assert_eq!((min_d, max_d), (0.0, 1.0));
        // OpenXR reversed-Z: near_z > far_z (near_z = far, far_z = near)
        assert!((n - far).abs() < 1e-1, "near_z (far)={n}");
        assert!((f - near).abs() < 1e-4, "far_z (near)={f}");
    }

    #[test]
    fn extract_reversed_z_infinite_far() {
        let near = 0.1f32;
        // Reversed-Z infinite far: z_ndc = near / (-z_eye) -> m22 = 0, m23 = near, m32 = -1
        let proj = make_proj(0.0, near, -1.0);
        let (_, _, n, f) = extract_depth_planes(&proj, [0.0, 1.0]).expect("planes");
        assert!(n.is_infinite() && n > 0.0, "expected +inf near_z, got {n}");
        assert!((f - near).abs() < 1e-4, "far_z (near)={f}");
    }
}
