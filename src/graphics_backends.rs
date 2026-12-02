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
