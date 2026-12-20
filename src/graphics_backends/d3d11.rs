use super::GraphicsBackend;
use openvr as vr;
use openxr as xr;

/// Set to 1 to copy the first-submitted eye again when the second eye arrives.
///
/// SteamVR reads a submitted texture when it composites, after the frame's last Submit,
/// but xrizer copies each eye the moment it is submitted. A game that submits its first
/// eye before it has finished drawing into it (The Witness in `-vr` mode) then shows a
/// half-drawn first eye. Copying that eye again at the second Submit picks up the rest.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const RECOPY_FIRST_EYE_VAR: &str = "XRIZER_D3D11_RECOPY_FIRST_EYE";

/// One eye's copy into the swapchain: the image and eye slice it went to, and the
/// texture, subresource and region (left, top, right, bottom) it came from.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct EyeCopy {
    image_index: usize,
    eye: u32,
    texture: usize,
    subresource: u32,
    region: [u32; 4],
}

/// Remembers the first eye copied into each swapchain image, with `T` keeping its
/// source texture alive, so that eye can be copied again when the second one arrives.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
struct FirstEyeTracker<T> {
    first: Option<(EyeCopy, T)>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl<T> FirstEyeTracker<T> {
    const fn new() -> Self {
        Self { first: None }
    }

    /// Records a copy just made. Returns the first eye's copy if it should be repeated
    /// now: this is the other eye of the same image, from a different source. A game
    /// that draws both eyes in turn into one texture and region has already overwritten
    /// its first eye, so that copy is never repeated.
    fn record(&mut self, copy: EyeCopy, source: T) -> Option<(EyeCopy, T)> {
        match self.first.take() {
            Some((first, first_source))
                if first.image_index == copy.image_index && first.eye != copy.eye =>
            {
                let same_source = first.texture == copy.texture
                    && first.subresource == copy.subresource
                    && first.region == copy.region;
                (!same_source).then_some((first, first_source))
            }
            _ => {
                self.first = Some((copy, source));
                None
            }
        }
    }
}

/// Maps a D3D11 depth or typeless depth DXGI format to a concrete OpenXR depth format.
pub(crate) fn depth_format(dxgi_format: u32) -> Option<u32> {
    match dxgi_format {
        // DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT -> DXGI_FORMAT_D32_FLOAT
        39 | 40 => Some(40),
        // DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
        19 | 20 => Some(20),
        // DXGI_FORMAT_R24G8_TYPELESS | DXGI_FORMAT_D24_UNORM_S8_UINT
        44 | 45 => Some(45),
        // DXGI_FORMAT_R16_TYPELESS | DXGI_FORMAT_D16_UNORM
        53 | 55 => Some(55),
        _ => None,
    }
}

/// Resolves OpenXR `(near_z, far_z)` for an auto-captured depth buffer using
/// `GetProjectionMatrix` history (and optional env overrides) plus the DXMT
/// clear depth value (`< 0.5` indicates reversed-Z, where OpenXR encodes
/// `near_z > far_z`).
pub(crate) fn auto_depth_clip_planes(
    clear_depth: f32,
    recorded: crate::system::RecordedClipPlanes,
) -> (f32, f32) {
    let reversed = clear_depth < 0.5;
    let env_near = std::env::var("XRIZER_AUTO_DEPTH_NEAR_Z")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let env_far = std::env::var("XRIZER_AUTO_DEPTH_FAR_Z")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let (mut near_z, mut far_z) = if let (Some(n), Some(f)) = (env_near, env_far) {
        (n, f)
    } else if reversed {
        recorded
            .reversed
            .or(recorded.forward)
            .unwrap_or((1000.0, 0.1))
    } else {
        recorded
            .forward
            .or(recorded.reversed)
            .unwrap_or((0.1, 1000.0))
    };
    if reversed && near_z < far_z {
        std::mem::swap(&mut near_z, &mut far_z);
    } else if !reversed && near_z > far_z {
        std::mem::swap(&mut near_z, &mut far_z);
    }
    (near_z, far_z)
}

#[cfg(test)]
mod first_eye_tests {
    use super::*;

    fn copy(image_index: usize, eye: u32, texture: usize, region: [u32; 4]) -> EyeCopy {
        EyeCopy {
            image_index,
            eye,
            texture,
            subresource: 0,
            region,
        }
    }

    const FULL: [u32; 4] = [0, 0, 2800, 2856];

    #[test]
    fn separate_eye_textures_repeat_the_first_eye() {
        let mut tracker = FirstEyeTracker::new();
        let left = copy(1, 0, 0x100, FULL);
        assert_eq!(tracker.record(left, ()), None);
        assert_eq!(
            tracker.record(copy(1, 1, 0x200, FULL), ()),
            Some((left, ()))
        );
    }

    #[test]
    fn repeats_whichever_eye_came_first() {
        let mut tracker = FirstEyeTracker::new();
        let right = copy(0, 1, 0x200, FULL);
        assert_eq!(tracker.record(right, ()), None);
        assert_eq!(
            tracker.record(copy(0, 0, 0x100, FULL), ()),
            Some((right, ()))
        );
    }

    #[test]
    fn one_texture_reused_for_both_eyes_is_not_repeated() {
        let mut tracker = FirstEyeTracker::new();
        assert_eq!(tracker.record(copy(2, 0, 0x100, FULL), ()), None);
        assert_eq!(tracker.record(copy(2, 1, 0x100, FULL), ()), None);
    }

    #[test]
    fn halves_of_one_side_by_side_texture_repeat_the_first_eye() {
        let mut tracker = FirstEyeTracker::new();
        let left = copy(3, 0, 0x100, [0, 0, 1400, 2856]);
        assert_eq!(tracker.record(left, ()), None);
        assert_eq!(
            tracker.record(copy(3, 1, 0x100, [1400, 0, 2800, 2856]), ()),
            Some((left, ()))
        );
    }

    #[test]
    fn each_frame_starts_again() {
        let mut tracker = FirstEyeTracker::new();
        assert_eq!(tracker.record(copy(0, 0, 0x100, FULL), ()), None);
        assert!(tracker.record(copy(0, 1, 0x200, FULL), ()).is_some());
        // The next frame's first eye is remembered afresh, not paired with the last frame.
        let next_left = copy(1, 0, 0x100, FULL);
        assert_eq!(tracker.record(next_left, ()), None);
        assert_eq!(
            tracker.record(copy(1, 1, 0x200, FULL), ()),
            Some((next_left, ()))
        );
    }

    #[test]
    fn a_lone_eye_from_an_earlier_image_is_dropped() {
        let mut tracker = FirstEyeTracker::new();
        assert_eq!(tracker.record(copy(0, 0, 0x100, FULL), ()), None);
        // Only one eye reached image 0; image 1 must not repeat it.
        let left = copy(1, 0, 0x100, FULL);
        assert_eq!(tracker.record(left, ()), None);
        assert_eq!(
            tracker.record(copy(1, 1, 0x200, FULL), ()),
            Some((left, ()))
        );
    }

    #[test]
    fn depth_format_maps_typeless_and_concrete_depth_formats() {
        assert_eq!(depth_format(39), Some(40));
        assert_eq!(depth_format(40), Some(40));
        assert_eq!(depth_format(44), Some(45));
        assert_eq!(depth_format(45), Some(45));
        assert_eq!(depth_format(19), Some(20));
        assert_eq!(depth_format(53), Some(55));
        assert_eq!(depth_format(28), None);
    }

    #[test]
    fn auto_depth_clip_planes_respects_clear_depth_orientation() {
        let rec = crate::system::RecordedClipPlanes {
            forward: Some((0.05, 500.0)),
            reversed: None,
        };
        // Standard-Z clear (1.0) keeps near < far.
        assert_eq!(auto_depth_clip_planes(1.0, rec), (0.05, 500.0));
        // Reversed-Z clear (0.0) flips to OpenXR near_z > far_z.
        assert_eq!(auto_depth_clip_planes(0.0, rec), (500.0, 0.05));
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::super::d3d11_gl::GlSource;
    use super::super::d3d11_stage::StageRenderer;
    use super::super::d3d11_timing::GpuTimer;
    use super::*;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::sync::Mutex;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BOX, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::core::Interface;

    pub struct D3D11Data {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        images: Vec<usize>,
        depth_images: Vec<usize>,
        stage_renderer: Option<StageRenderer>,
        timings: GpuTimer,
        /// Set when the application submits OpenGL textures (names, not D3D11 pointers).
        gl: Option<GlSource>,
        /// Present when `XRIZER_D3D11_RECOPY_FIRST_EYE` is enabled.
        first_eye: Option<Mutex<FirstEyeTracker<ID3D11Texture2D>>>,
    }

    type DxmtGetAutoDepthFn = unsafe extern "system" fn(
        device: *mut c_void,
        eye: u32,
        expected_width: u32,
        expected_height: u32,
        out_texture: *mut *mut c_void,
        out_clear_depth: *mut f32,
    ) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(module_name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    }

    fn resolve_dxmt_auto_depth() -> Option<DxmtGetAutoDepthFn> {
        static FN: std::sync::OnceLock<Option<DxmtGetAutoDepthFn>> = std::sync::OnceLock::new();
        *FN.get_or_init(|| unsafe {
            let hmod = GetModuleHandleA(b"d3d11.dll\0".as_ptr());
            if hmod.is_null() {
                return None;
            }
            let proc = GetProcAddress(hmod, b"DXMTGetAutoDepthForEye\0".as_ptr());
            if proc.is_null() {
                None
            } else {
                log::info!("xrizer: resolved DXMTGetAutoDepthForEye from d3d11.dll");
                Some(std::mem::transmute::<*mut c_void, DxmtGetAutoDepthFn>(proc))
            }
        })
    }

    fn auto_depth_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            let check = |var: &str| {
                std::env::var(var)
                    .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
            };
            check("DXMT_AUTO_DEPTH") || check("XRIZER_AUTO_DEPTH")
        })
    }

    fn first_eye_tracker() -> Option<Mutex<FirstEyeTracker<ID3D11Texture2D>>> {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        let enabled = std::env::var(RECOPY_FIRST_EYE_VAR)
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"));
        if enabled {
            LOGGED.call_once(|| {
                log::info!(
                    "{RECOPY_FIRST_EYE_VAR}: copying the first eye again at the second Submit"
                )
            });
        }
        enabled.then(|| Mutex::new(FirstEyeTracker::new()))
    }

    impl D3D11Data {
        pub fn new(texture: &vr::Texture_t) -> Option<Self> {
            if texture.handle.is_null() {
                return None;
            }

            unsafe {
                let texture = ManuallyDrop::new(ID3D11Texture2D::from_raw(texture.handle));
                let device = texture.GetDevice().ok()?;

                let context = device.GetImmediateContext().ok()?;

                let timings = GpuTimer::new(&device, &context);
                Some(Self {
                    timings,
                    device,
                    context,
                    images: Vec::new(),
                    depth_images: Vec::new(),
                    stage_renderer: None,
                    gl: None,
                    first_eye: first_eye_tracker(),
                })
            }
        }

        pub fn new_temporary() -> Option<Self> {
            unsafe {
                let mut device = None;
                let mut context = None;
                if D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_err()
                {
                    return None;
                }

                let device = device?;
                let context = context?;
                let timings = GpuTimer::new(&device, &context);
                Some(Self {
                    timings,
                    device,
                    context,
                    images: Vec::new(),
                    depth_images: Vec::new(),
                    stage_renderer: None,
                    gl: None,
                    first_eye: first_eye_tracker(),
                })
            }
        }

        /// A D3D11 session fed by OpenGL textures. Called from Submit, where the
        /// application's GL context is current.
        pub fn new_for_gl() -> Option<Self> {
            let gl = GlSource::new()?;
            let mut data = Self::new_temporary()?;
            data.gl = Some(gl);
            Some(data)
        }

        /// Copies an OpenGL texture (`self.gl`) upright into slice `slice` of `dst`,
        /// unless its bounds are inverted.
        fn copy_gl(
            &self,
            gl: &GlSource,
            eye: vr::EVREye,
            texture: *mut c_void,
            bounds: vr::VRTextureBounds_t,
            dst: usize,
            slice: u32,
        ) -> xr::Extent2Di {
            let dst = Self::borrow_texture(dst as *mut c_void);
            gl.copy(
                &self.device,
                &self.context,
                eye,
                texture as usize as u32,
                bounds,
                bounds.vMin <= bounds.vMax,
                &dst,
                slice,
            )
            .unwrap_or(xr::Extent2Di {
                width: 0,
                height: 0,
            })
        }

        fn borrow_texture(handle: *mut c_void) -> ManuallyDrop<ID3D11Texture2D> {
            unsafe { ManuallyDrop::new(ID3D11Texture2D::from_raw(handle)) }
        }

        fn texture_desc(handle: *mut c_void) -> D3D11_TEXTURE2D_DESC {
            let texture = Self::borrow_texture(handle);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            desc
        }

        fn rect_from_bounds(
            desc: &D3D11_TEXTURE2D_DESC,
            bounds: vr::VRTextureBounds_t,
        ) -> (D3D11_BOX, xr::Extent2Di) {
            let x0 = (bounds.uMin * desc.Width as f32).round() as i32;
            let x1 = (bounds.uMax * desc.Width as f32).round() as i32;
            let y0 = (bounds.vMin * desc.Height as f32).round() as i32;
            let y1 = (bounds.vMax * desc.Height as f32).round() as i32;

            let left = x0.min(x1).max(0) as u32;
            let right = x0.max(x1).clamp(0, desc.Width as i32) as u32;
            let top = y0.min(y1).max(0) as u32;
            let bottom = y0.max(y1).clamp(0, desc.Height as i32) as u32;

            (
                D3D11_BOX {
                    left,
                    top,
                    front: 0,
                    right,
                    bottom,
                    back: 1,
                },
                xr::Extent2Di {
                    width: right.saturating_sub(left) as i32,
                    height: bottom.saturating_sub(top) as i32,
                },
            )
        }
    }

    fn color_format(format: u32, color: vr::EColorSpace) -> Option<u32> {
        // Auto means gamma for 8-bit component formats and linear otherwise.
        let gamma = color != vr::EColorSpace::Linear;
        match format {
            27..=29 => Some(if gamma { 29 } else { 28 }),
            87 | 90 | 91 => Some(if gamma { 91 } else { 87 }),
            10 if color != vr::EColorSpace::Gamma => Some(10),
            _ => None,
        }
    }

    impl GraphicsBackend for D3D11Data {
        fn supports_format_conversion() -> bool {
            false
        }
        fn requires_gpu_timing() -> bool {
            true
        }
        fn copies_apply_inverted_bounds(&self) -> bool {
            self.gl.is_some()
        }
        fn begin_gpu_timing(&mut self, frame: u32) {
            self.timings.begin(frame);
        }
        fn finish_gpu_timing(&mut self) {
            self.timings.finish();
        }
        fn poll_gpu_timings(&mut self) -> Vec<super::super::GpuTiming> {
            self.timings.poll()
        }
        type Api = xr::D3D11;
        type OpenVrTexture = *mut c_void;
        type NiceFormat = u32;

        fn to_nice_format(format: u32) -> Self::NiceFormat {
            format
        }

        fn session_create_info(&self) -> <Self::Api as xr::Graphics>::SessionCreateInfo {
            xr::d3d::SessionCreateInfoD3D11 {
                device: self.device.as_raw() as _,
            }
        }

        fn get_texture(texture: &vr::Texture_t) -> Option<Self::OpenVrTexture> {
            if texture.handle.is_null() {
                return None;
            }
            // An OpenGL texture name; only a D3D11Data made by new_for_gl receives these.
            if texture.eType == vr::ETextureType::OpenGL {
                return Some(texture.handle);
            }
            let desc = Self::texture_desc(texture.handle);
            // Resolving MSAA requires a separate path. A texture array is accepted, as
            // SteamVR does for single-pass stereo: each eye reads its own slice.
            if desc.SampleDesc.Count != 1 || desc.ArraySize == 0 {
                static REPORTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!(
                        "Unsupported D3D11 texture: {}x{} format={} samples={} array={}",
                        desc.Width,
                        desc.Height,
                        desc.Format.0,
                        desc.SampleDesc.Count,
                        desc.ArraySize
                    );
                }
                return None;
            }
            Some(texture.handle)
        }

        fn swapchain_info_for_texture(
            &self,
            texture: Self::OpenVrTexture,
            bounds: vr::VRTextureBounds_t,
            color_space: vr::EColorSpace,
        ) -> xr::SwapchainCreateInfo<Self::Api> {
            let (extent, format, samples) = match &self.gl {
                Some(gl) => (
                    gl.extent(texture as usize as u32, bounds),
                    gl.swapchain_format(&self.device, texture as usize as u32),
                    1,
                ),
                None => {
                    let desc = Self::texture_desc(texture);
                    let (_, extent) = Self::rect_from_bounds(&desc, bounds);
                    (extent, desc.Format.0 as u32, desc.SampleDesc.Count)
                }
            };

            xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                    | xr::SwapchainUsageFlags::TRANSFER_DST,
                format: color_format(format, color_space).unwrap_or(0),
                sample_count: samples.max(1),
                width: extent.width.max(1) as u32,
                height: extent.height.max(1) as u32,
                face_count: 1,
                array_size: 2,
                mip_count: 1,
            }
        }

        fn store_swapchain_images(
            &mut self,
            images: Vec<<Self::Api as xr::Graphics>::SwapchainImage>,
            format: u32,
        ) {
            if let Some(renderer) = self.stage_renderer.as_mut() {
                renderer.reset_images();
            }
            self.images = images.into_iter().map(|image| image as usize).collect();
            let _ = format;
        }

        fn copy_texture_to_swapchain(
            &self,
            eye: vr::EVREye,
            texture: Self::OpenVrTexture,
            _color_space: vr::EColorSpace,
            bounds: vr::VRTextureBounds_t,
            image_index: usize,
            _submit_flags: vr::EVRSubmitFlags,
        ) -> xr::Extent2Di {
            let Some(&dst) = self.images.get(image_index) else {
                return xr::Extent2Di {
                    width: 0,
                    height: 0,
                };
            };

            if let Some(gl) = &self.gl {
                return self.copy_gl(gl, eye, texture, bounds, dst, eye as u32);
            }
            let src_desc = Self::texture_desc(texture);
            let (src_box, extent) = Self::rect_from_bounds(&src_desc, bounds);
            let src = Self::borrow_texture(texture);
            let dst = Self::borrow_texture(dst as *mut c_void);
            // Single-pass stereo submits one array for both eyes: left in slice 0,
            // right in slice 1 (D3D11CalcSubresource for mip 0). Otherwise slice 0.
            let src_subresource = if src_desc.ArraySize > 1 {
                (eye as u32).min(src_desc.ArraySize - 1) * src_desc.MipLevels.max(1)
            } else {
                0
            };

            unsafe {
                self.context.CopySubresourceRegion(
                    &*dst,
                    eye as u32,
                    0,
                    0,
                    0,
                    &*src,
                    src_subresource,
                    Some(&src_box),
                );
            }

            if let Some(tracker) = &self.first_eye {
                let copy = EyeCopy {
                    image_index,
                    eye: eye as u32,
                    texture: texture as usize,
                    subresource: src_subresource,
                    region: [src_box.left, src_box.top, src_box.right, src_box.bottom],
                };
                let repeat = tracker.lock().unwrap().record(copy, (*src).clone());
                if let Some((first, first_src)) = repeat {
                    let [left, top, right, bottom] = first.region;
                    let first_box = D3D11_BOX {
                        left,
                        top,
                        front: 0,
                        right,
                        bottom,
                        back: 1,
                    };
                    // Same swapchain image as this eye: the tracker only pairs copies
                    // with the same image index.
                    unsafe {
                        self.context.CopySubresourceRegion(
                            &*dst,
                            first.eye,
                            0,
                            0,
                            0,
                            &first_src,
                            first.subresource,
                            Some(&first_box),
                        );
                    }
                }
            }

            extent
        }

        fn copy_overlay_to_swapchain(
            &mut self,
            texture: Self::OpenVrTexture,
            bounds: vr::VRTextureBounds_t,
            image_index: usize,
        ) -> xr::Extent2Di {
            let Some(&dst) = self.images.get(image_index) else {
                return xr::Extent2Di {
                    width: 0,
                    height: 0,
                };
            };

            if let Some(gl) = &self.gl {
                return self.copy_gl(gl, vr::EVREye::Left, texture, bounds, dst, 0);
            }
            let src_desc = Self::texture_desc(texture);
            let (src_box, extent) = Self::rect_from_bounds(&src_desc, bounds);
            let src = Self::borrow_texture(texture);
            let dst = Self::borrow_texture(dst as *mut c_void);

            unsafe {
                self.context.CopySubresourceRegion(
                    &*dst,
                    0,
                    0,
                    0,
                    0,
                    &*src,
                    0,
                    Some(&src_box as *const D3D11_BOX),
                );
            }

            extent
        }

        fn stage_swapchain_info(
            &self,
            width: u32,
            height: u32,
        ) -> Option<xr::SwapchainCreateInfo<Self::Api>> {
            Some(xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                    | xr::SwapchainUsageFlags::TRANSFER_DST,
                format: 28,
                sample_count: 1,
                width,
                height,
                face_count: 1,
                array_size: 2,
                mip_count: 1,
            })
        }

        fn render_stage(
            &mut self,
            stage: &crate::stage::StageAsset,
            views: &[xr::View; 2],
            image_index: usize,
            extent: xr::Extent2Di,
        ) -> Result<(), String> {
            let Some(&dst) = self.images.get(image_index) else {
                return Err(format!(
                    "stage swapchain image index {image_index} is unavailable"
                ));
            };
            let dst = Self::borrow_texture(dst as *mut c_void);

            if self
                .stage_renderer
                .as_ref()
                .is_none_or(|renderer| renderer.stage_id() != stage.id)
            {
                log::info!(
                    "creating D3D11 stage renderer for {:?}: {} vertices, {} indices, texture {}x{}",
                    stage.source_path,
                    stage.vertices.len(),
                    stage.indices.len(),
                    stage.texture_width,
                    stage.texture_height,
                );
                self.stage_renderer = Some(StageRenderer::new(&self.device, stage)?);
            }

            self.stage_renderer
                .as_mut()
                .expect("stage renderer was just initialized")
                .render(&self.device, &self.context, stage, views, &dst, extent)
        }

        fn clear_stage(&mut self) {
            self.stage_renderer = None;
        }

        fn depth_swapchain_info_for_texture(
            &self,
            depth_handle: *mut c_void,
            bounds: vr::VRTextureBounds_t,
        ) -> Option<xr::SwapchainCreateInfo<Self::Api>> {
            if self.gl.is_some() || depth_handle.is_null() {
                return None;
            }
            let desc = Self::texture_desc(depth_handle);
            if desc.SampleDesc.Count != 1 || desc.ArraySize == 0 {
                return None;
            }
            let format = depth_format(desc.Format.0 as u32)?;
            let (_, extent) = Self::rect_from_bounds(&desc, bounds);
            if extent.width <= 0 || extent.height <= 0 {
                return None;
            }
            Some(xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT
                    | xr::SwapchainUsageFlags::TRANSFER_DST,
                format,
                sample_count: 1,
                width: extent.width as u32,
                height: extent.height as u32,
                face_count: 1,
                array_size: 2,
                mip_count: 1,
            })
        }

        fn store_depth_swapchain_images(
            &mut self,
            images: Vec<<Self::Api as xr::Graphics>::SwapchainImage>,
            _format: u32,
        ) {
            self.depth_images = images.into_iter().map(|image| image as usize).collect();
        }

        fn copy_depth_to_swapchain(
            &self,
            eye: vr::EVREye,
            depth_handle: *mut c_void,
            bounds: vr::VRTextureBounds_t,
            image_index: usize,
            _submit_flags: vr::EVRSubmitFlags,
        ) -> Option<xr::Extent2Di> {
            if self.gl.is_some() || depth_handle.is_null() {
                return None;
            }
            let &dst = self.depth_images.get(image_index)?;
            let src_desc = Self::texture_desc(depth_handle);
            let (src_box, extent) = Self::rect_from_bounds(&src_desc, bounds);
            if extent.width <= 0 || extent.height <= 0 {
                return None;
            }
            let src = Self::borrow_texture(depth_handle);
            let dst = Self::borrow_texture(dst as *mut c_void);
            let src_subresource = if src_desc.ArraySize > 1 {
                (eye as u32).min(src_desc.ArraySize - 1) * src_desc.MipLevels.max(1)
            } else {
                0
            };
            unsafe {
                self.context.CopySubresourceRegion(
                    &*dst,
                    eye as u32,
                    0,
                    0,
                    0,
                    &*src,
                    src_subresource,
                    Some(&src_box),
                );
            }
            Some(extent)
        }

        fn auto_depth_for_eye(
            &self,
            eye: vr::EVREye,
            color_texture: Self::OpenVrTexture,
            bounds: vr::VRTextureBounds_t,
            clip_planes: crate::system::RecordedClipPlanes,
        ) -> Option<crate::graphics_backends::AutoDepthCandidate> {
            if self.gl.is_some() || !auto_depth_enabled() || color_texture.is_null() {
                return None;
            }
            let get_auto_depth = resolve_dxmt_auto_depth()?;
            let color_desc = Self::texture_desc(color_texture);
            let (_, extent) = Self::rect_from_bounds(&color_desc, bounds);
            let mut raw_tex: *mut c_void = std::ptr::null_mut();
            let mut clear_depth: f32 = 1.0;
            let hr = unsafe {
                get_auto_depth(
                    self.device.as_raw(),
                    eye as u32,
                    extent.width.max(0) as u32,
                    extent.height.max(0) as u32,
                    &mut raw_tex,
                    &mut clear_depth,
                )
            };
            if hr != 0 || raw_tex.is_null() {
                return None;
            }
            let (near_z, far_z) = auto_depth_clip_planes(clear_depth, clip_planes);
            Some(crate::graphics_backends::AutoDepthCandidate {
                handle: raw_tex,
                min_depth: 0.0,
                max_depth: 1.0,
                near_z,
                far_z,
            })
        }

        fn release_auto_depth_handle(&self, handle: *mut c_void) {
            if !handle.is_null() {
                unsafe {
                    drop(ID3D11Texture2D::from_raw(handle));
                }
            }
        }
    }

    #[cfg(test)]
    mod format_tests {
        use super::*;
        #[test]
        fn openvr_color_space_selects_compatible_typed_format() {
            assert_eq!(color_format(28, vr::EColorSpace::Auto), Some(29));
            assert_eq!(color_format(29, vr::EColorSpace::Linear), Some(28));
            assert_eq!(color_format(27, vr::EColorSpace::Gamma), Some(29));
            assert_eq!(color_format(90, vr::EColorSpace::Auto), Some(91));
            assert_eq!(color_format(91, vr::EColorSpace::Linear), Some(87));
            assert_eq!(color_format(10, vr::EColorSpace::Auto), Some(10));
            assert_eq!(color_format(10, vr::EColorSpace::Gamma), None);
            assert_eq!(color_format(40, vr::EColorSpace::Auto), None);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::*;

    pub enum DummyD3D11 {}

    impl xr::Graphics for DummyD3D11 {
        type Requirements = ();
        type SessionCreateInfo = ();
        type Format = u32;
        type SwapchainImage = u64;

        fn raise_format(x: i64) -> Self::Format {
            x as u32
        }

        fn lower_format(x: Self::Format) -> i64 {
            x as i64
        }

        fn requirements(
            _instance: &xr::Instance,
            _system: xr::SystemId,
        ) -> xr::Result<Self::Requirements> {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }

        unsafe fn create_session(
            _instance: &xr::Instance,
            _system: xr::SystemId,
            _info: &Self::SessionCreateInfo,
        ) -> xr::Result<xr::sys::Session> {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }

        fn enumerate_swapchain_images(
            _swapchain: &xr::Swapchain<Self>,
        ) -> xr::Result<Vec<Self::SwapchainImage>> {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }
    }

    pub struct D3D11Data;

    impl D3D11Data {
        pub fn new(_texture: &vr::Texture_t) -> Option<Self> {
            None
        }
    }

    impl GraphicsBackend for D3D11Data {
        type Api = DummyD3D11;
        type OpenVrTexture = *mut std::ffi::c_void;
        type NiceFormat = u32;

        fn to_nice_format(format: u32) -> Self::NiceFormat {
            format
        }

        fn session_create_info(&self) -> <Self::Api as xr::Graphics>::SessionCreateInfo {}

        fn get_texture(_texture: &vr::Texture_t) -> Option<Self::OpenVrTexture> {
            None
        }

        fn swapchain_info_for_texture(
            &self,
            _texture: Self::OpenVrTexture,
            _bounds: vr::VRTextureBounds_t,
            _color_space: vr::EColorSpace,
        ) -> xr::SwapchainCreateInfo<Self::Api> {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }

        fn store_swapchain_images(
            &mut self,
            _images: Vec<<Self::Api as xr::Graphics>::SwapchainImage>,
            _format: <Self::Api as xr::Graphics>::Format,
        ) {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }

        fn copy_texture_to_swapchain(
            &self,
            _eye: vr::EVREye,
            _texture: Self::OpenVrTexture,
            _color_space: vr::EColorSpace,
            _bounds: vr::VRTextureBounds_t,
            _image_index: usize,
            _submit_flags: vr::EVRSubmitFlags,
        ) -> xr::Extent2Di {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }

        fn copy_overlay_to_swapchain(
            &mut self,
            _texture: Self::OpenVrTexture,
            _bounds: vr::VRTextureBounds_t,
            _image_index: usize,
        ) -> xr::Extent2Di {
            unreachable!("D3D11 is unavailable on non-Windows targets")
        }
    }
}

pub use platform::D3D11Data;
