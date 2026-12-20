use crate::{
    clientcore::{Injected, Injector},
    graphics_backends::{GraphicsBackend, SupportedBackend, supported_backends_enum},
    input::Input,
    openxr_data::{self, FrameStream, OpenXrData, SessionCreateInfo, SessionData},
    overlay::OverlayMan,
    system::System,
    tracy_span,
};

use log::{debug, info, trace, warn};
use openvr as vr;
use openxr as xr;
use std::mem::{offset_of, size_of};
use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicU32, Ordering},
};
use std::time::Instant;
use std::{ffi::c_char, ops::Deref};

#[derive(Default)]
pub struct CompositorSessionData(Mutex<Option<DynFrameController>>);

#[derive(macros::InterfaceImpl)]
#[interface = "IVRCompositor"]
#[versions(
    029, 028, 027, 026, 022, 021, 020, 019, 018, 016, 015, 014, 012, 011, 009
)]
pub struct Compositor {
    vtables: Vtables,
    openxr: Arc<OpenXrData<Self>>,
    input: Injected<Input<Self>>,
    system: Injected<System>,
    /// Stores the backend data in between session restarts.
    tmp_backend: Mutex<Option<AnyTempBackendData>>,
    overlays: Injected<OverlayMan>,
    metrics: FrameMetrics,
    timing_mode: Mutex<vr::EVRCompositorTimingMode>,
    frame_state: Mutex<FrameState>,
    focused: Once,
    stage_override: Arc<Mutex<StageState>>,
    temporary_backend: std::sync::atomic::AtomicBool,
}

/// A stage override loads on its own thread so the game's frame is not held
/// up decoding the OBJ and its (8192x8192 for Alyx) texture.
#[derive(Default)]
struct StageState {
    generation: u64,
    loading: bool,
    worker_active: bool,
    worker: Option<std::thread::JoinHandle<()>>,
    asset: Option<Arc<crate::stage::StageAsset>>,
}

impl StageState {
    /// Stores a finished load unless the request was cleared or replaced since.
    fn publish(
        &mut self,
        generation: u64,
        result: Result<crate::stage::StageAsset, String>,
    ) -> bool {
        self.worker_active = false;
        if self.generation != generation {
            return false;
        }
        self.loading = false;
        match result {
            Ok(asset) => {
                info!(
                    "stage override ready: {:?}, {} vertices, {} triangles, texture={}x{}",
                    asset.source_path,
                    asset.vertices.len(),
                    asset.indices.len() / 3,
                    asset.texture_width,
                    asset.texture_height,
                );
                self.asset = Some(Arc::new(asset));
                true
            }
            Err(error) => {
                warn!("failed to load compositor stage override: {error}");
                false
            }
        }
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        let worker = {
            let mut state = self.stage_override.lock().unwrap();
            state.generation = state.generation.wrapping_add(1);
            state.worker.take()
        };
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FrameState {
    Waited,
    Begun,
    Submitted,
}

impl FrameState {
    fn advance_to(&mut self, new: Self) -> bool {
        let old = *self;
        let allowed: bool = match old {
            Self::Waited => new == Self::Begun,
            Self::Begun => new != Self::Begun,
            Self::Submitted => new == Self::Waited,
        };
        if allowed {
            *self = new;
            trace!("advanced frame state from {old:?} to {new:?}");
        } else {
            warn!("Tried to advance frame state from {old:?} to {new:?}, which is not allowed");
        }
        allowed
    }
}

fn valid_timing_size(size: usize) -> bool {
    size >= offset_of!(vr::Compositor_FrameTiming, m_HmdPose) + size_of::<vr::TrackedDevicePose_t>()
}

struct FrameMetrics {
    system_start: Instant,
    index: AtomicU32,
    history: Mutex<crate::timing::FrameHistory>,
}

struct TempBackendData<G: GraphicsBackend> {
    backend: G,
    swapchain_create_info: Option<xr::SwapchainCreateInfo<G::Api>>,
}
supported_backends_enum!(enum AnyTempBackendData: TempBackendData);

impl Compositor {
    pub fn new(openxr: Arc<OpenXrData<Self>>, injector: &Injector) -> Self {
        let compositor = Self {
            vtables: Default::default(),
            openxr,
            input: injector.inject(),
            system: injector.inject(),
            tmp_backend: Mutex::default(),
            overlays: injector.inject(),
            metrics: FrameMetrics {
                system_start: Instant::now(),
                index: 0.into(),
                history: Mutex::default(),
            },
            timing_mode: vr::EVRCompositorTimingMode::Implicit.into(),
            frame_state: FrameState::Submitted.into(),
            focused: Once::new(),
            stage_override: Arc::default(),
            temporary_backend: false.into(),
        };
        #[cfg(all(target_os = "windows", not(test)))]
        if let Some((backend, waiter, stream)) = compositor.openxr.take_initial_d3d11() {
            let session = compositor.openxr.session_data.get();
            let controller = FrameController::new(
                &session,
                waiter,
                stream.try_into().unwrap_or_else(|_| unreachable!()),
                backend,
                None,
            );
            *session.comp_data.0.lock().unwrap() = Some(controller.into());
            compositor.temporary_backend.store(true, Ordering::Relaxed);
        }
        compositor
    }

    fn begin_application_gpu_timing(&self, session_data: &SessionData) {
        #[macros::any_graphics(DynFrameController)]
        fn begin<G: GraphicsBackend>(ctrl: &mut FrameController<G>, frame: u32, seconds: f64) {
            ctrl.backend.begin_application_gpu_timing(frame, seconds);
        }
        if let Some(ctrl) = session_data.comp_data.0.lock().unwrap().as_mut() {
            ctrl.with_any_graphics_mut::<begin>((
                self.metrics.index.load(Ordering::Relaxed),
                self.metrics.system_start.elapsed().as_secs_f64(),
            ));
        }
    }

    fn maybe_wait_frame(&self, session_data: &SessionData) {
        tracy_span!();
        let mut frame_lock = { session_data.comp_data.0.lock().unwrap() };
        self.frame_state
            .lock()
            .unwrap()
            .advance_to(FrameState::Waited);
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not starting frame");
            return;
        };

        #[macros::any_graphics(DynFrameController)]
        fn wait_frame<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
        ) -> Option<(xr::Time, i64)> {
            ctrl.wait_frame()
        }

        let Some((display_time, display_period)) = ctrl.with_any_graphics_mut::<wait_frame>(())
        else {
            return;
        };
        self.openxr.display_time.set(display_time);
        self.openxr
            .display_period_nanos
            .store(display_period, Ordering::Relaxed);
        drop(frame_lock);
    }

    fn maybe_begin_frame(&self, session_data: &SessionData) {
        tracy_span!();
        let mut frame_lock = { session_data.comp_data.0.lock().unwrap() };
        if !self
            .frame_state
            .lock()
            .unwrap()
            .advance_to(FrameState::Begun)
        {
            debug!("not starting frame - already begun or submitted");
            return;
        };
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not starting frame");
            return;
        };

        #[macros::any_graphics(DynFrameController)]
        fn begin_frame<G: GraphicsBackend + 'static>(ctrl: &mut FrameController<G>, index: u32) {
            ctrl.begin_frame(index)
        }

        ctrl.with_any_graphics_mut::<begin_frame>(self.metrics.index.load(Ordering::Relaxed));
        #[macros::any_graphics(DynFrameController)]
        fn requires_gpu<G: GraphicsBackend + 'static>(_: &FrameController<G>) -> bool {
            G::requires_gpu_timing()
        }
        self.metrics.history.lock().unwrap().requires_gpu =
            ctrl.with_any_graphics::<requires_gpu>(());
    }

    pub fn initialize_real_session(
        &self,
        texture: &vr::Texture_t,
        bounds: vr::VRTextureBounds_t,
    ) -> Result<(), vr::EVRCompositorError> {
        let backend =
            SupportedBackend::new(texture, bounds).ok_or(vr::EVRCompositorError::InvalidTexture)?;

        #[macros::any_graphics(SupportedBackend)]
        fn swapchain_info<G: GraphicsBackend>(
            backend: G,
            texture: &vr::Texture_t,
            bounds: vr::VRTextureBounds_t,
        ) -> Result<AnyTempBackendData, vr::EVRCompositorError>
        where
            AnyTempBackendData: From<TempBackendData<G>>,
        {
            let b_texture =
                G::get_texture(texture).ok_or(vr::EVRCompositorError::InvalidTexture)?;
            let info = backend.swapchain_info_for_texture(b_texture, bounds, texture.eColorSpace);
            Ok(TempBackendData {
                backend,
                swapchain_create_info: Some(info),
            }
            .into())
        }

        let tmp_backend = backend
            .with_any_graphics_owned::<swapchain_info>((texture, bounds))
            .inspect_err(|_| debug!("received invalid texture handle, not restarting session"))?;
        *self.tmp_backend.lock().unwrap() = Some(tmp_backend);

        info!("Creating real backend for texture type {:?}", texture.eType);
        self.openxr.restart_session();
        self.temporary_backend.store(false, Ordering::Release);
        Ok(())
    }
}

fn fill_vk_extensions_buffer(extensions: String, buffer: *mut c_char, buffer_size: u32) -> u32 {
    let bytes = unsafe {
        std::slice::from_raw_parts(extensions.as_ptr() as *const c_char, extensions.len())
    };

    if !buffer.is_null() && buffer_size as usize > bytes.len() {
        let buffer = unsafe { std::slice::from_raw_parts_mut(buffer, buffer_size as usize) };
        buffer[0..bytes.len()].copy_from_slice(bytes);
        buffer[bytes.len()] = 0;
    }

    bytes.len() as u32 + 1
}

impl openxr_data::Compositor for Compositor {
    fn get_session_create_info(&self, data: CompositorSessionData) -> SessionCreateInfo {
        #[macros::any_graphics(AnyTempBackendData)]
        fn info<G: GraphicsBackend>(data: &TempBackendData<G>) -> SessionCreateInfo
        where
            SessionCreateInfo: From<openxr_data::CreateInfo<G::Api>>,
        {
            SessionCreateInfo::from_info::<G::Api>(data.backend.session_create_info())
        }

        self.tmp_backend
            .lock()
            .unwrap()
            .get_or_insert_with(|| {
                #[macros::any_graphics(DynFrameController)]
                fn take<G: GraphicsBackend>(ctrl: FrameController<G>) -> AnyTempBackendData
                where
                    AnyTempBackendData: From<TempBackendData<G>>,
                {
                    TempBackendData {
                        backend: ctrl.backend,
                        swapchain_create_info: ctrl.swapchain_data.map(|d| d.info),
                    }
                    .into()
                }
                data.0
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one of tmp backend or frame controller should be setup")
                    .with_any_graphics_owned::<take>(())
            })
            .with_any_graphics::<info>(())
    }

    fn post_session_restart(
        &self,
        session_data: &SessionData,
        waiter: xr::FrameWaiter,
        stream: FrameStream,
    ) {
        // This function is called while a write lock is called on the session, and as such should
        // not use self.openxr.session_data.get().

        let backend_data = self
            .tmp_backend
            .lock()
            .unwrap()
            .take()
            .expect("tmp backend should be set before post_session_restart is called");

        #[macros::any_graphics(AnyTempBackendData)]
        fn new_frame_controller<G: GraphicsBackend + 'static>(
            data: TempBackendData<G>,
            session_data: &SessionData,
            waiter: xr::FrameWaiter,
            stream: FrameStream,
        ) -> DynFrameController
        where
            for<'a> &'a openxr_data::GraphicalSession:
                TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
            FrameStream: TryInto<xr::FrameStream<G::Api>>,
            DynFrameController: From<FrameController<G>>,
            <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
        {
            FrameController::new(
                session_data,
                waiter,
                stream.try_into().unwrap_or_else(|_| unreachable!()),
                data.backend,
                data.swapchain_create_info,
            )
            .into()
        }

        *session_data.comp_data.0.lock().unwrap() = Some(
            backend_data.with_any_graphics_owned::<new_frame_controller>((
                session_data,
                waiter,
                stream,
            )),
        );

        let old_state = std::mem::replace(
            &mut *self.frame_state.lock().unwrap(),
            FrameState::Submitted,
        );

        trace!("returning to {old_state:?} frame state");
        match old_state {
            FrameState::Submitted => {}
            FrameState::Waited => self.maybe_wait_frame(session_data),
            FrameState::Begun => {
                self.maybe_wait_frame(session_data);
                self.maybe_begin_frame(session_data);
            }
        }
    }
}

#[allow(non_snake_case)]
impl vr::IVRCompositor029_Interface for Compositor {
    fn GetPosesForFrame(
        &self,
        _unPosePredictionID: u32,
        _pPoseArray: *mut vr::TrackedDevicePose_t,
        _unPoseArrayCount: u32,
    ) -> vr::EVRCompositorError {
        todo!()
    }
    fn GetLastPosePredictionIDs(
        &self,
        _pRenderPosePredictionID: *mut u32,
        _pGamePosePredictionID: *mut u32,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetLastPosePredictionIDs");
        vr::EVRCompositorError::None
    }
    fn GetCompositorBenchmarkResults(
        &self,
        _pBenchmarkResults: *mut vr::Compositor_BenchmarkResults,
        _nSizeOfBenchmarkResults: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetCompositorBenchmarkResults");
        false
    }
    fn ClearStageOverride(&self) {
        let previous = {
            let mut state = self.stage_override.lock().unwrap();
            state.generation = state.generation.wrapping_add(1);
            state.loading = false;
            state.asset.take()
        };
        if previous.is_none() {
            return;
        }

        let session_data = self.openxr.session_data.get();
        #[macros::any_graphics(DynFrameController)]
        fn clear_stage<G: GraphicsBackend + 'static>(ctrl: &mut FrameController<G>) {
            ctrl.backend.clear_stage();
        }
        session_data
            .comp_data
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|ctrl| ctrl.with_any_graphics_mut::<clear_stage>(()));

        info!("cleared compositor stage override");
    }

    fn SetStageOverride_Async(
        &self,
        pchRenderModelPath: *const std::ffi::c_char,
        pTransform: *const vr::HmdMatrix34_t,
        pRenderSettings: *const vr::Compositor_StageRenderSettings,
        nSizeOfRenderSettings: u32,
    ) -> vr::EVRCompositorError {
        {
            let session = self.openxr.session_data.get();
            let controller = session.comp_data.0.lock().unwrap();
            #[macros::any_graphics(DynFrameController)]
            fn supports_stage<G: GraphicsBackend + 'static>(ctrl: &FrameController<G>) -> bool {
                ctrl.frame_error.is_none() && ctrl.backend.stage_swapchain_info(1, 1).is_some()
            }
            if !controller
                .as_ref()
                .is_some_and(|ctrl| ctrl.with_any_graphics::<supports_stage>(()))
            {
                return vr::EVRCompositorError::RequestFailed;
            }
        }

        {
            let session = self.openxr.session_data.get();
            let controller = session.comp_data.0.lock().unwrap();
            #[macros::any_graphics(DynFrameController)]
            fn supports_stage<G: GraphicsBackend + 'static>(ctrl: &FrameController<G>) -> bool {
                ctrl.backend.supports_stage_rendering()
            }
            if !controller
                .as_ref()
                .is_some_and(|ctrl| ctrl.with_any_graphics::<supports_stage>(()))
            {
                warn!("SetStageOverride_Async: this graphics backend cannot draw stages");
                return vr::EVRCompositorError::RequestFailed;
            }
        }

        if pchRenderModelPath.is_null() {
            warn!("SetStageOverride_Async called with a null model path");
            return vr::EVRCompositorError::RequestFailed;
        }

        let path = unsafe { std::ffi::CStr::from_ptr(pchRenderModelPath) }
            .to_string_lossy()
            .into_owned();
        let transform = unsafe { pTransform.as_ref() }
            .map(crate::stage::mat4_from_hmd34)
            .unwrap_or(glam::Mat4::IDENTITY);

        let settings = if !pRenderSettings.is_null()
            && nSizeOfRenderSettings as usize >= size_of::<vr::Compositor_StageRenderSettings>()
        {
            let settings = unsafe { &*pRenderSettings };
            crate::stage::StageSettings {
                primary_color: [
                    settings.m_PrimaryColor.r,
                    settings.m_PrimaryColor.g,
                    settings.m_PrimaryColor.b,
                    settings.m_PrimaryColor.a,
                ],
                secondary_color: [
                    settings.m_SecondaryColor.r,
                    settings.m_SecondaryColor.g,
                    settings.m_SecondaryColor.b,
                    settings.m_SecondaryColor.a,
                ],
                vignette_inner_radius: settings.m_flVignetteInnerRadius,
                vignette_outer_radius: settings.m_flVignetteOuterRadius,
                fresnel_strength: settings.m_flFresnelStrength,
                backface_culling: settings.m_bBackfaceCulling,
                greyscale: settings.m_bGreyscale,
                wireframe: settings.m_bWireframe,
            }
        } else {
            crate::stage::StageSettings::default()
        };

        if settings.fresnel_strength != 0.0 {
            return vr::EVRCompositorError::RequestFailed;
        }

        info!(
            "loading compositor stage override {path:?}; settings: primary={:?} secondary={:?} vignette=({:.3},{:.3}) fresnel={:.3} cull={} greyscale={} wireframe={}",
            settings.primary_color,
            settings.secondary_color,
            settings.vignette_inner_radius,
            settings.vignette_outer_radius,
            settings.fresnel_strength,
            settings.backface_culling,
            settings.greyscale,
            settings.wireframe,
        );
        if settings.fresnel_strength != 0.0 {
            warn!("SetStageOverride_Async: fresnel stages are not supported");
            return vr::EVRCompositorError::RequestFailed;
        }

        let mut state = self.stage_override.lock().unwrap();
        if state.worker_active || state.loading || state.asset.is_some() {
            warn!("SetStageOverride_Async called while another stage override is active");
            return vr::EVRCompositorError::RequestFailed;
        }
        if let Some(worker) = state.worker.take() {
            let _ = worker.join();
        }
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.loading = true;
        state.worker_active = true;
        let shared = self.stage_override.clone();
        let input = self.input.force(|_| Input::new(self.openxr.clone()));
        match std::thread::Builder::new()
            .name("xrizer-stage-load".into())
            .spawn(move || {
                let result = crate::stage::StageAsset::load(&path, transform, settings);
                let mut state = shared.lock().unwrap();
                if state.publish(generation, result) {
                    input.queue_global_event(vr::EVREventType::Compositor_StageOverrideReady);
                }
            }) {
            Ok(worker) => state.worker = Some(worker),
            Err(error) => {
                state.loading = false;
                state.worker_active = false;
                warn!("could not start stage loader: {error}");
                return vr::EVRCompositorError::RequestFailed;
            }
        }

        vr::EVRCompositorError::None
    }
    fn IsCurrentSceneFocusAppLoading(&self) -> bool {
        let loading = {
            let state = self.stage_override.lock().unwrap();
            state.loading || state.asset.is_some()
        };
        trace!("[alyx-comp] IsCurrentSceneFocusAppLoading -> {loading}");
        loading
    }
    fn IsMotionSmoothingSupported(&self) -> bool {
        todo!()
    }
    fn IsMotionSmoothingEnabled(&self) -> bool {
        todo!()
    }
    fn SubmitExplicitTimingData(&self) -> vr::EVRCompositorError {
        if *self.timing_mode.lock().unwrap() == vr::EVRCompositorTimingMode::Implicit {
            return vr::EVRCompositorError::RequestFailed;
        }

        if !self.focused.is_completed() {
            // SteamVR doesn't seem to return an error in this case...
            return vr::EVRCompositorError::None;
        }

        let session_data = self.openxr.session_data.get();
        self.maybe_begin_frame(&session_data);
        self.begin_application_gpu_timing(&session_data);
        vr::EVRCompositorError::None
    }
    fn SetExplicitTimingMode(&self, timing_mode: vr::EVRCompositorTimingMode) {
        debug!("Setting timing mode to {timing_mode:?}");
        *self.timing_mode.lock().unwrap() = timing_mode;
    }

    fn GetVulkanDeviceExtensionsRequired(
        &self,
        _physical_device: *mut vr::VkPhysicalDevice_T,
        buffer: *mut std::ffi::c_char,
        buffer_size: u32,
    ) -> u32 {
        let exts = self
            .openxr
            .instance
            .vulkan_legacy_device_extensions(self.openxr.system_id)
            .unwrap();
        log::debug!("required device extensions: {exts}");
        fill_vk_extensions_buffer(exts, buffer, buffer_size)
    }

    fn GetVulkanInstanceExtensionsRequired(
        &self,
        buffer: *mut std::ffi::c_char,
        buffer_size: u32,
    ) -> u32 {
        let exts = self
            .openxr
            .instance
            .vulkan_legacy_instance_extensions(self.openxr.system_id)
            .unwrap();
        log::debug!("required instance extensions: {exts}");
        fill_vk_extensions_buffer(exts, buffer, buffer_size)
    }

    fn UnlockGLSharedTextureForAccess(&self, _glSharedTextureHandle: vr::glSharedTextureHandle_t) {
        todo!()
    }
    fn LockGLSharedTextureForAccess(&self, _glSharedTextureHandle: vr::glSharedTextureHandle_t) {
        todo!()
    }
    fn ReleaseSharedGLTexture(
        &self,
        _glTextureId: vr::glUInt_t,
        _glSharedTextureHandle: vr::glSharedTextureHandle_t,
    ) -> bool {
        todo!()
    }
    fn GetMirrorTextureGL(
        &self,
        _eEye: vr::EVREye,
        _pglTextureId: *mut vr::glUInt_t,
        _pglSharedTextureHandle: *mut vr::glSharedTextureHandle_t,
    ) -> vr::EVRCompositorError {
        todo!()
    }
    fn ReleaseMirrorTextureD3D11(&self, _pD3D11ShaderResourceView: *mut std::ffi::c_void) {
        todo!()
    }
    fn GetMirrorTextureD3D11(
        &self,
        _eEye: vr::EVREye,
        _pD3D11DeviceOrResource: *mut std::ffi::c_void,
        _ppD3D11ShaderResourceView: *mut *mut std::ffi::c_void,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetMirrorTextureD3D11");
        vr::EVRCompositorError::IncompatibleVersion
    }
    fn SuspendRendering(&self, bSuspend: bool) {
        trace!("SuspendRendering({bSuspend})");

        #[macros::any_graphics(DynFrameController)]
        fn set_suspend_render<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            app_suspend_render: bool,
        ) {
            ctrl.app_suspend_render = app_suspend_render;
        }

        let effective_suspend = bSuspend;
        self.openxr
            .session_data
            .get()
            .comp_data
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|ctrl| ctrl.with_any_graphics_mut::<set_suspend_render>(effective_suspend));
    }
    fn ForceReconnectProcess(&self) {
        todo!()
    }
    fn ForceInterleavedReprojectionOn(&self, _: bool) {
        crate::warn_unimplemented!("ForceInterleavedReprojectionOn");
    }
    fn ShouldAppRenderWithLowResources(&self) -> bool {
        // TODO
        false
    }
    fn CompositorDumpImages(&self) {
        todo!()
    }
    fn IsMirrorWindowVisible(&self) -> bool {
        todo!()
    }
    fn HideMirrorWindow(&self) {
        todo!()
    }
    fn ShowMirrorWindow(&self) {
        todo!()
    }
    fn CanRenderScene(&self) -> bool {
        true
    }
    fn GetLastFrameRenderer(&self) -> u32 {
        0
    }
    fn GetCurrentSceneFocusProcess(&self) -> u32 {
        todo!()
    }
    fn IsFullscreen(&self) -> bool {
        true
    }
    fn CompositorQuit(&self) {
        todo!()
    }
    fn CompositorGoToBack(&self) {
        crate::warn_unimplemented!("CompositorGoToBack");
    }
    fn CompositorBringToFront(&self) {
        crate::warn_unimplemented!("CompositorBringToFront");
    }
    fn ClearSkyboxOverride(&self) {
        if let Some(overlays) = self.overlays.get() {
            overlays.clear_skybox();
        }
    }
    fn SetSkyboxOverride(
        &self,
        pTextures: *const vr::Texture_t,
        unTextureCount: u32,
    ) -> vr::EVRCompositorError {
        let overlays = self
            .overlays
            .force(|injector| OverlayMan::new(self.openxr.clone(), injector));
        if pTextures.is_null() {
            return vr::EVRCompositorError::RequestFailed;
        }
        match unTextureCount {
            1..=2 => {
                if !self
                    .openxr
                    .enabled_extensions
                    .khr_composition_layer_equirect2
                {
                    log::info!("Could not set skybox: khr_composition_layer_equirect2 unsupported");
                    return vr::EVRCompositorError::None;
                }
                log::debug!("Setting new equirect skybox");
            }
            6 => {
                log::debug!("Setting new box skybox");
            }
            _ => {
                log::warn!("Invalid number of skybox textures: {unTextureCount}");
                return vr::EVRCompositorError::RequestFailed;
            }
        }

        let textures = unsafe { std::slice::from_raw_parts(pTextures, unTextureCount as _) };
        if let Err(e) = overlays.set_skybox(textures) {
            e
        } else {
            vr::EVRCompositorError::None
        }
    }
    fn GetCurrentGridAlpha(&self) -> f32 {
        0.0
    }
    fn FadeGrid(&self, f_seconds: f32, bFadeGridIn: bool) {
        info!("[alyx-comp] FadeGrid seconds={f_seconds:.3} fade_in={bFadeGridIn}");
        #[macros::any_graphics(DynFrameController)]
        fn set_fade_grid<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            app_fade_grid: bool,
        ) {
            ctrl.app_fade_grid = app_fade_grid;
        }

        self.openxr
            .session_data
            .get()
            .comp_data
            .0
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|ctrl| ctrl.with_any_graphics_mut::<set_fade_grid>(bFadeGridIn));
    }
    fn GetCurrentFadeColor(&self, _bBackground: bool) -> vr::HmdColor_t {
        todo!()
    }
    fn FadeToColor(
        &self,
        _fSeconds: f32,
        _fRed: f32,
        _fGreen: f32,
        _fBlue: f32,
        _fAlpha: f32,
        _bBackground: bool,
    ) {
        crate::warn_unimplemented!("FadeToColor");
    }
    fn GetCumulativeStats(
        &self,
        _pStats: *mut vr::Compositor_CumulativeStats,
        _nStatsSizeInBytes: u32,
    ) {
        todo!()
    }
    fn GetFrameTimeRemaining(&self) -> f32 {
        crate::warn_unimplemented!("GetFrameTimeRemaining");
        0.0
    }
    fn GetFrameTimings(&self, timing: *mut vr::Compositor_FrameTiming, count: u32) -> u32 {
        if timing.is_null() || !timing.is_aligned() || count == 0 {
            return 0;
        }
        let size = unsafe { (&raw const (*timing).m_nSize).read() } as usize;
        if !valid_timing_size(size) {
            return 0;
        }
        let frames = self.metrics.history.lock().unwrap().latest(count);
        for (index, frame) in frames.iter().enumerate() {
            unsafe {
                crate::timing::write_record(
                    timing.cast::<u8>().add(index * size).cast(),
                    size,
                    frame,
                );
            }
        }
        frames.len() as u32
    }
    fn GetFrameTiming(&self, timing: *mut vr::Compositor_FrameTiming, frames_ago: u32) -> bool {
        if timing.is_null() || !timing.is_aligned() {
            return false;
        }
        let size = unsafe { (&raw const (*timing).m_nSize).read() } as usize;
        if !valid_timing_size(size) {
            return false;
        }
        #[macros::any_graphics(DynFrameController)]
        fn measured<G: GraphicsBackend>(
            ctrl: &mut FrameController<G>,
            frames_ago: u32,
        ) -> (bool, Option<crate::graphics_backends::ApplicationGpuTiming>) {
            (
                ctrl.backend.gpu_timing_requested(),
                ctrl.backend.application_gpu_timing(frames_ago),
            )
        }
        let session_data = self.openxr.session_data.get();
        let mut lock = session_data.comp_data.0.lock().unwrap();
        let (requested, sample) = lock
            .as_mut()
            .map(|ctrl| ctrl.with_any_graphics_mut::<measured>(frames_ago))
            .unwrap_or((false, None));
        if requested {
            let Some(sample) = sample else {
                return false;
            };
            // Match the Wine branch's validity policy and zero unknown costs.
            // Total is the measured application interval only: OpenXR exposes
            // no compositor GPU or application post-submit measurement here.
            let mut frame = vr::Compositor_FrameTiming::default();
            frame.m_nSize = std::mem::size_of_val(&frame) as u32;
            frame.m_nFrameIndex = sample.frame;
            frame.m_flSystemTimeInSeconds = sample.system_seconds;
            frame.m_flClientFrameIntervalMs = sample.client_interval_ms;
            frame.m_flPreSubmitGpuMs = sample.pre_submit_gpu_ms;
            frame.m_flTotalRenderGpuMs = sample.pre_submit_gpu_ms;
            static REPORTS: AtomicU32 = AtomicU32::new(0);
            if REPORTS.fetch_add(1, Ordering::Relaxed).is_multiple_of(120) {
                info!(
                    "OpenVR measured timing returned: frame={}, pre_submit_gpu_ms={:.3}, total_application_gpu_ms={:.3}",
                    sample.frame, sample.pre_submit_gpu_ms, sample.pre_submit_gpu_ms
                );
            }
            // Same bounded known-prefix copy used by the Wine timing code.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&frame as *const vr::Compositor_FrameTiming).cast::<u8>(),
                    timing.cast::<u8>(),
                    size.min(std::mem::size_of_val(&frame)),
                );
                (&raw mut (*timing).m_nSize).write_unaligned(size as u32);
            }
            return true;
        }

        let Some(frame) = self.metrics.history.lock().unwrap().get(frames_ago) else {
            return false;
        };
        unsafe {
            crate::timing::write_record(timing, size, &frame);
        }
        true
    }
    fn PostPresentHandoff(&self) {
        let _api_trace =
            crate::api_trace::Span::new("handoff", self.metrics.index.load(Ordering::Relaxed), -1);
        #[macros::any_graphics(DynFrameController)]
        fn end_frame<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            session_data: &SessionData,
            system: &System,
            display_time: xr::Time,
            overlays: Option<&OverlayMan>,
            stage: Option<&crate::stage::StageAsset>,
        ) where
            for<'a> &'a openxr_data::GraphicalSession:
                TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
            for<'b> &'b crate::overlay::AnySwapchainMap:
                TryInto<&'b crate::overlay::SwapchainMap<G::Api>, Error: std::fmt::Display>,
            <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
        {
            ctrl.end_frame(session_data, system, display_time, overlays, stage)
        }

        let session_data = self.openxr.session_data.get();
        let mut frame_lock = session_data.comp_data.0.lock().unwrap();
        let Some(ctrl) = frame_lock.as_mut() else {
            debug!("no frame controller - not presenting frame");
            return;
        };

        if *self.frame_state.lock().unwrap() != FrameState::Begun {
            return;
        }

        trace!("presenting frame");
        let system = self.system.force(|i| System::new(self.openxr.clone(), i));
        let display_time = self.openxr.display_time.get();
        let overlays = self.overlays.get();
        let stage = self.stage_override.lock().unwrap().asset.clone();

        let compositor_started = Instant::now();
        ctrl.with_any_graphics_mut::<end_frame>((
            &session_data,
            &system,
            display_time,
            overlays.as_deref(),
            stage.as_deref(),
        ));

        self.frame_state
            .lock()
            .unwrap()
            .advance_to(FrameState::Submitted);

        #[macros::any_graphics(DynFrameController)]
        fn gpu_timings<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
        ) -> Vec<crate::graphics_backends::GpuTiming> {
            ctrl.backend.poll_gpu_timings()
        }
        let gpu = ctrl.with_any_graphics_mut::<gpu_timings>(());
        self.metrics
            .history
            .lock()
            .unwrap()
            .complete(compositor_started.elapsed().as_secs_f32() * 1000.0, gpu);
        self.metrics.index.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "tracing")]
        {
            tracy_client::frame_mark();
        }
    }
    fn ClearLastSubmittedFrame(&self) {
        crate::warn_unimplemented!("ClearLastSubmittedFrame");
    }
    fn SubmitWithArrayIndex(
        &self,
        _eEye: vr::EVREye,
        _pTexture: *const vr::Texture_t,
        _unTextureArrayIndex: u32,
        _pBounds: *const vr::VRTextureBounds_t,
        _nSubmitFlags: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        todo!()
    }

    fn GetSubmitTexture(
        &self,
        _: *mut vr::Texture_t,
        __bindgen_vtable: *mut bool,
        _: vr::EVRCompositorTextureUsage,
        _: *const vr::Texture_t,
        _: *const vr::VRTextureBounds_t,
        _: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        crate::warn_unimplemented!("GetSubmitTexture");
        vr::EVRCompositorError::IncompatibleVersion
    }

    fn Submit(
        &self,
        eye: vr::EVREye,
        texture: *const vr::Texture_t,
        bounds: *const vr::VRTextureBounds_t,
        submit_flags: vr::EVRSubmitFlags,
    ) -> vr::EVRCompositorError {
        let _api_trace = crate::api_trace::Span::new(
            "submit",
            self.metrics.index.load(Ordering::Relaxed),
            eye as i32,
        );
        let submit_started = Instant::now();
        let bounds = unsafe { bounds.as_ref() }
            .copied()
            .unwrap_or(vr::VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: 1.0,
            });

        // Superhot passes crazy bounds on startup.
        if !bounds.valid() {
            return vr::EVRCompositorError::InvalidBounds;
        }

        let Some(texture) = (unsafe { texture.as_ref() }) else {
            trace!("[alyx-comp] Submit eye={eye:?} -> InvalidTexture (null texture)");
            return vr::EVRCompositorError::InvalidTexture;
        };

        trace!(
            "[alyx-comp] Submit eye={eye:?} type={:?} colorspace={:?} flags={submit_flags:?} bounds=({:.4},{:.4})-({:.4},{:.4}) focused={}",
            texture.eType,
            texture.eColorSpace,
            bounds.uMin,
            bounds.vMin,
            bounds.uMax,
            bounds.vMax,
            self.focused.is_completed()
        );

        if !self.focused.is_completed() {
            trace!("[alyx-comp] Submit eye={eye:?} -> DoNotHaveFocus");
            return vr::EVRCompositorError::DoNotHaveFocus;
        }

        let mut session_lock = self.openxr.session_data.get();
        if self.temporary_backend.load(Ordering::Acquire) {
            drop(session_lock);
            if let Err(error) = self.initialize_real_session(texture, bounds) {
                return error;
            }
            session_lock = self.openxr.session_data.get();
        }
        let mut frame_lock = session_lock.comp_data.0.lock().unwrap();

        let ctrl = match frame_lock.as_mut() {
            Some(ctrl) => ctrl,
            None => {
                drop(frame_lock);
                drop(session_lock);

                if let Err(e) = self.initialize_real_session(texture, bounds) {
                    return e;
                }
                info!("Received game texture, restarted session with new data");

                session_lock = self.openxr.session_data.get();
                frame_lock = session_lock.comp_data.0.lock().unwrap();
                frame_lock.as_mut().unwrap()
            }
        };

        #[macros::any_graphics(DynFrameController)]
        fn submit<G: GraphicsBackend + 'static>(
            ctrl: &mut FrameController<G>,
            session_data: &SessionData,
            eye: vr::EVREye,
            texture: &vr::Texture_t,
            depth_info: Option<vr::VRTextureDepthInfo_t>,
            clip_planes: crate::system::RecordedClipPlanes,
            bounds: vr::VRTextureBounds_t,
            flags: vr::EVRSubmitFlags,
        ) -> xr::Result<(), vr::EVRCompositorError>
        where
            for<'d> &'d openxr_data::GraphicalSession:
                TryInto<&'d openxr_data::Session<G::Api>, Error: std::fmt::Display>,
            <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
        {
            let real_texture =
                G::get_texture(texture).ok_or(vr::EVRCompositorError::InvalidTexture)?;
            ctrl.submit_impl(
                session_data,
                eye,
                real_texture,
                depth_info,
                clip_planes,
                texture.eColorSpace,
                bounds,
                flags,
            )
        }

        let depth_info = extract_openvr_depth_info(texture as *const vr::Texture_t, submit_flags);
        let clip_planes = self
            .system
            .get()
            .map(|s| s.last_clip_planes())
            .unwrap_or_default();

        if let Err(e) = ctrl.with_any_graphics_mut::<submit>((
            &session_lock,
            eye,
            texture,
            depth_info,
            clip_planes,
            bounds,
            submit_flags,
        )) {
            trace!("[alyx-comp] Submit eye={eye:?} -> {e:?}");
            return e;
        }
        #[macros::any_graphics(DynFrameController)]
        fn stereo_complete<G: GraphicsBackend + 'static>(ctrl: &FrameController<G>) -> bool {
            ctrl.eyes_submitted.iter().all(Option::is_some)
        }
        self.metrics.history.lock().unwrap().submit(
            submit_started.elapsed().as_secs_f32() * 1000.0,
            ctrl.with_any_graphics::<stereo_complete>(()),
        );
        trace!("[alyx-comp] Submit eye={eye:?} -> None");
        vr::EVRCompositorError::None
    }

    fn GetLastPoseForTrackedDeviceIndex(
        &self,
        device_index: vr::TrackedDeviceIndex_t,
        output_pose: *mut vr::TrackedDevicePose_t,
        output_game_pose: *mut vr::TrackedDevicePose_t,
    ) -> vr::EVRCompositorError {
        if output_pose.is_null() && output_game_pose.is_null() {
            return vr::EVRCompositorError::RequestFailed;
        }

        let input = self.input.force(|_| Input::new(self.openxr.clone()));

        let Some(pose) = input.get_device_pose(device_index, None) else {
            return vr::EVRCompositorError::RequestFailed;
        };

        if !output_pose.is_null() {
            unsafe { output_pose.write(pose) };
        }

        if !output_game_pose.is_null() {
            unsafe { output_game_pose.write(pose) };
        }

        vr::EVRCompositorError::None
    }
    fn GetLastPoses(
        &self,
        render_pose_array: *mut vr::TrackedDevicePose_t,
        render_pose_count: u32,
        game_pose_array: *mut vr::TrackedDevicePose_t,
        game_pose_count: u32,
    ) -> vr::EVRCompositorError {
        tracy_span!("GetLastPoses impl");
        if render_pose_count == 0 {
            return vr::EVRCompositorError::None;
        }
        let render_poses = unsafe {
            std::slice::from_raw_parts_mut(render_pose_array, render_pose_count as usize)
        };
        self.input
            .force(|_| Input::new(self.openxr.clone()))
            .get_poses(render_poses, None);

        // Not entirely sure how the game poses are supposed to differ from the render poses,
        // but a lot of games use the game pose array for controller positions.
        if game_pose_count > 0 {
            let game_poses = unsafe {
                std::slice::from_raw_parts_mut(game_pose_array, game_pose_count as usize)
            };
            assert!(game_poses.len() <= render_poses.len());
            game_poses.copy_from_slice(&render_poses[0..game_poses.len()]);
        }

        vr::EVRCompositorError::None
    }

    fn WaitGetPoses(
        &self,
        render_pose_array: *mut vr::TrackedDevicePose_t,
        render_pose_count: u32,
        game_pose_array: *mut vr::TrackedDevicePose_t,
        game_pose_count: u32,
    ) -> vr::EVRCompositorError {
        let _api_trace = crate::api_trace::Span::new(
            "wait_poses",
            self.metrics.index.load(Ordering::Relaxed),
            -1,
        );
        let called = Instant::now();
        tracy_span!("WaitGetPoses impl");
        trace!(
            "[alyx-comp] WaitGetPoses render_poses={} game_poses={} frame_state={:?} timing={:?} stage_active={}",
            render_pose_count,
            game_pose_count,
            *self.frame_state.lock().unwrap(),
            *self.timing_mode.lock().unwrap(),
            self.stage_override.lock().unwrap().asset.is_some()
        );
        // This should be called every frame - we must regularly poll events
        self.openxr.poll_events();
        self.focused.call_once(|| {});
        {
            let session_data = self.openxr.session_data.get();
            let timing_mode = *self.timing_mode.lock().unwrap();
            if matches!(
                timing_mode,
                vr::EVRCompositorTimingMode::Implicit
                    | vr::EVRCompositorTimingMode::Explicit_RuntimePerformsPostPresentHandoff
            ) && *self.frame_state.lock().unwrap() == FrameState::Begun
            {
                self.PostPresentHandoff();
            }

            if *self.frame_state.lock().unwrap() == FrameState::Waited {
                // discard frame
                self.maybe_begin_frame(&session_data);
            }
            self.maybe_wait_frame(&session_data);

            if timing_mode == vr::EVRCompositorTimingMode::Implicit {
                self.maybe_begin_frame(&session_data);
            }
        }
        {
            let session = self.openxr.session_data.get();
            let controller = session.comp_data.0.lock().unwrap();
            #[macros::any_graphics(DynFrameController)]
            fn failed<G: GraphicsBackend + 'static>(ctrl: &FrameController<G>) -> bool {
                ctrl.frame_error.is_some()
            }
            if controller
                .as_ref()
                .is_some_and(|ctrl| ctrl.with_any_graphics::<failed>(()))
            {
                return vr::EVRCompositorError::RequestFailed;
            }
        }
        if let Some(system) = self.system.get() {
            system.reset_views();
        }
        if let Some(input) = self.input.get() {
            input.frame_start_update();
            if crate::fdm_gaze::enabled() {
                let session_data = self.openxr.session_data.get();
                input.update_fdm_gaze(&session_data, self.openxr.display_time.get());
            }
        }

        let pose = self
            .input
            .get()
            .and_then(|input| input.get_device_pose(0, None))
            .unwrap_or_default();
        self.metrics.history.lock().unwrap().begin(
            self.metrics.index.load(Ordering::Relaxed),
            called,
            Instant::now(),
            self.metrics.system_start,
            pose,
        );
        let result = self.GetLastPoses(
            render_pose_array,
            render_pose_count,
            game_pose_array,
            game_pose_count,
        );
        if *self.timing_mode.lock().unwrap() == vr::EVRCompositorTimingMode::Implicit {
            self.begin_application_gpu_timing(&self.openxr.session_data.get());
        }
        result
    }

    fn GetTrackingSpace(&self) -> vr::ETrackingUniverseOrigin {
        self.openxr.get_tracking_space()
    }

    fn SetTrackingSpace(&self, origin: vr::ETrackingUniverseOrigin) {
        self.openxr.set_tracking_space(origin);
    }
}

impl vr::IVRCompositor021On022 for Compositor {
    fn SetExplicitTimingMode(&self, explicit: bool) {
        let mode = if explicit {
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff
        } else {
            vr::EVRCompositorTimingMode::Implicit
        };

        <Self as vr::IVRCompositor028_Interface>::SetExplicitTimingMode(self, mode);
    }
}

impl vr::IVRCompositor016On018 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_1_0_3::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v1.0.3)");
        false
    }
}

impl vr::IVRCompositor015On016 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_1_0_1::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v1.0.1)");
        false
    }
    fn RequestScreenshot(
        &self,
        _screenshot_type: vr::EVRScreenshotType,
        _dest_file_name: *const std::ffi::c_char,
        _vr_dest_file_name: *const std::ffi::c_char,
    ) -> vr::EVRCompositorError {
        todo!("RequestScreenshot (v1.0.1)");
    }
    fn GetCurrentScreenshotType(&self) -> vr::EVRScreenshotType {
        todo!("GetCurrentScreenshotType (v1.0.1)");
    }
}

impl vr::IVRCompositor014On015 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_0_9_20::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.20)");
        false
    }
}

impl vr::IVRCompositor012On014 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_0_9_17::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.17)");
        false
    }
}

impl vr::IVRCompositor011On012 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut openvr::vr_0_9_15::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.15)");
        false
    }
}

impl vr::IVRCompositor009On011 for Compositor {
    fn GetFrameTiming(
        &self,
        _timing: *mut vr::vr_0_9_12::Compositor_FrameTiming,
        _frames_ago: u32,
    ) -> bool {
        crate::warn_unimplemented!("GetFrameTiming (v0.9.12)");
        false
    }
}

#[derive(Copy, Clone, Default)]
struct SubmittedEye {
    extent: xr::Extent2Di,
    flip_vertically: bool,
}

fn extract_openvr_depth_info(
    texture: *const vr::Texture_t,
    submit_flags: vr::EVRSubmitFlags,
) -> Option<vr::VRTextureDepthInfo_t> {
    if texture.is_null() || (submit_flags & vr::EVRSubmitFlags::TextureWithDepth).0 == 0 {
        return None;
    }
    let depth = if (submit_flags & vr::EVRSubmitFlags::TextureWithPose).0 != 0 {
        unsafe { (*(texture as *const vr::VRTextureWithPoseAndDepth_t)).depth }
    } else {
        unsafe { (*(texture as *const vr::VRTextureWithDepth_t)).depth }
    };
    if depth.handle.is_null() {
        None
    } else {
        Some(depth)
    }
}

struct SwapchainData<G: xr::Graphics> {
    swapchain: xr::Swapchain<G>,
    info: xr::SwapchainCreateInfo<G>,
    initial_format: G::Format,
}

struct FrameController<G: GraphicsBackend> {
    stream: xr::FrameStream<G::Api>,
    waiter: xr::FrameWaiter,
    swapchain_data: Option<SwapchainData<G::Api>>,
    image_index: usize,
    image_acquired: bool,
    depth_swapchain_data: Option<SwapchainData<G::Api>>,
    depth_image_index: usize,
    depth_image_acquired: bool,
    depth_error_logged: bool,
    frame_error: Option<xr::sys::Result>,
    should_render: bool,
    app_suspend_render: bool,
    app_fade_grid: bool,
    application_projection_override_logged: bool,
    unsupported_stage_logged: bool,
    eyes_submitted: [Option<SubmittedEye>; 2],
    eyes_depth: [Option<crate::graphics_backends::SubmittedDepth>; 2],
    submitting_null: bool,
    backend: G,
}
supported_backends_enum!(enum DynFrameController: FrameController);

type InitializedSwapchain<G> = (
    xr::Swapchain<<G as GraphicsBackend>::Api>,
    <<G as GraphicsBackend>::Api as xr::Graphics>::Format,
);

impl<G: GraphicsBackend> FrameController<G> {
    fn init_swapchain(
        session_data: &SessionData,
        create_info: &mut xr::SwapchainCreateInfo<G::Api>,
        backend: &mut G,
    ) -> xr::Result<InitializedSwapchain<G>>
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        assert!(
            is_valid_swapchain_info(create_info),
            "Recreating swapchain with invalid dimensions {}x{}",
            create_info.width,
            create_info.height
        );

        let initial_format = create_info.format;
        session_data.check_format::<G>(create_info)?;

        let swapchain = session_data.create_swapchain(create_info)?;
        let images = swapchain.enumerate_images()?;

        backend.store_swapchain_images(images, create_info.format);
        debug!(
            "Created new swapchain: {}x{}, format = {:?}",
            create_info.width, create_info.height, create_info.format
        );

        Ok((swapchain, initial_format))
    }

    fn new(
        session_data: &SessionData,
        waiter: xr::FrameWaiter,
        stream: xr::FrameStream<G::Api>,
        mut backend: G,
        create_info: Option<xr::SwapchainCreateInfo<G::Api>>,
    ) -> Self
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        let mut frame_error = None;
        let swapchain_data = if let Some(mut info) = create_info {
            if !is_valid_swapchain_info(&info) {
                None
            } else {
                match Self::init_swapchain(session_data, &mut info, &mut backend) {
                    Ok((swapchain, initial_format)) => Some(SwapchainData {
                        swapchain,
                        info,
                        initial_format,
                    }),
                    Err(error) => {
                        frame_error = Some(error);
                        warn!("failed compositor swapchain creation: {error}");
                        None
                    }
                }
            }
        } else {
            None
        };

        Self {
            stream,
            waiter,
            swapchain_data,
            image_index: 0,
            image_acquired: false,
            depth_swapchain_data: None,
            depth_image_index: 0,
            depth_image_acquired: false,
            depth_error_logged: false,
            frame_error,
            should_render: false,
            app_suspend_render: false,
            app_fade_grid: false,
            application_projection_override_logged: false,
            unsupported_stage_logged: false,
            eyes_submitted: Default::default(),
            eyes_depth: Default::default(),
            submitting_null: false,
            backend,
        }
    }

    fn recreate_swapchain(
        &mut self,
        session_data: &SessionData,
        mut create_info: xr::SwapchainCreateInfo<G::Api>,
    ) where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        if self.frame_error.is_some() || !self.release_acquired_image() {
            return;
        }
        let (swapchain, initial_format) =
            match Self::init_swapchain(session_data, &mut create_info, &mut self.backend) {
                Ok(value) => value,
                Err(error) => {
                    self.runtime_error(error);
                    return;
                }
            };

        self.swapchain_data = Some(SwapchainData {
            swapchain,
            info: create_info,
            initial_format,
        });
        self.acquire_swapchain_image();
        self.eyes_submitted = Default::default();
    }

    fn runtime_error(&mut self, error: xr::sys::Result) -> bool {
        if self.frame_error.is_none() {
            warn!("retiring failed compositor frame: {error}");
        }
        self.frame_error = Some(error);
        false
    }

    fn release_acquired_image(&mut self) -> bool {
        if self.frame_error.is_some() {
            return false;
        }
        if !self.image_acquired {
            return true;
        }
        let Some(data) = self.swapchain_data.as_mut() else {
            return self.runtime_error(xr::sys::Result::ERROR_CALL_ORDER_INVALID);
        };
        let result = {
            let _api_trace = crate::api_trace::Span::new("xr_release_image", u32::MAX, -1);
            unsafe {
                (data.swapchain.instance().fp().release_swapchain_image)(
                    data.swapchain.as_raw(),
                    std::ptr::null(),
                )
            }
        };
        if result != xr::sys::Result::SUCCESS {
            return self.runtime_error(result);
        }
        self.image_acquired = false;
        self.release_depth_image();
        true
    }

    fn release_depth_image(&mut self) {
        if !self.depth_image_acquired {
            return;
        }
        if let Some(data) = self.depth_swapchain_data.as_mut() {
            let _ = unsafe {
                (data.swapchain.instance().fp().release_swapchain_image)(
                    data.swapchain.as_raw(),
                    std::ptr::null(),
                )
            };
        }
        self.depth_image_acquired = false;
    }

    fn ensure_depth_swapchain_and_acquire(
        &mut self,
        session_data: &SessionData,
        mut new_info: xr::SwapchainCreateInfo<G::Api>,
    ) -> bool
    where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        let usable = self.depth_swapchain_data.as_ref().is_some_and(|data| {
            is_usable_swapchain(&data.info, data.initial_format, &new_info)
        });
        if !usable {
            self.release_depth_image();
            let initial_format = new_info.format;
            if let Err(err) = session_data.check_format::<G>(&mut new_info) {
                if !self.depth_error_logged {
                    warn!("depth swapchain format unsupported: {err}");
                    self.depth_error_logged = true;
                }
                return false;
            }
            let swapchain = match session_data.create_swapchain(&new_info) {
                Ok(sc) => sc,
                Err(err) => {
                    if !self.depth_error_logged {
                        warn!("depth swapchain creation failed: {err}");
                        self.depth_error_logged = true;
                    }
                    return false;
                }
            };
            let images = match swapchain.enumerate_images() {
                Ok(imgs) => imgs,
                Err(err) => {
                    if !self.depth_error_logged {
                        warn!("depth swapchain enumerate_images failed: {err}");
                        self.depth_error_logged = true;
                    }
                    return false;
                }
            };
            self.backend.store_depth_swapchain_images(images, new_info.format);
            info!(
                "Created depth swapchain: {}x{}, format = {:?}",
                new_info.width, new_info.height, new_info.format
            );
            self.depth_swapchain_data = Some(SwapchainData {
                swapchain,
                info: new_info,
                initial_format,
            });
            self.eyes_depth = [None; 2];
        }
        if self.depth_image_acquired {
            return true;
        }
        let Some(data) = self.depth_swapchain_data.as_mut() else {
            return false;
        };
        let Ok(index) = data.swapchain.acquire_image() else {
            return false;
        };
        self.depth_image_index = index as usize;
        self.depth_image_acquired = true;
        let wait_info = xr::sys::SwapchainImageWaitInfo {
            ty: xr::sys::SwapchainImageWaitInfo::TYPE,
            next: std::ptr::null(),
            timeout: xr::Duration::from_nanos(500_000_000),
        };
        let res = unsafe {
            (data.swapchain.instance().fp().wait_swapchain_image)(
                data.swapchain.as_raw(),
                &wait_info,
            )
        };
        if res != xr::sys::Result::SUCCESS {
            self.release_depth_image();
            return false;
        }
        true
    }

    fn acquire_swapchain_image(&mut self) -> bool {
        const IMAGE_WAIT_SLICE_MS: u32 = 500;
        // 40 slices of 500ms: give up after 20 seconds.
        const IMAGE_WAIT_ATTEMPTS: u32 = 40;
        if self.frame_error.is_some() {
            return false;
        }
        let Some(data) = self.swapchain_data.as_mut() else {
            return self.runtime_error(xr::sys::Result::ERROR_CALL_ORDER_INVALID);
        };
        let acquired = {
            let _api_trace = crate::api_trace::Span::new("xr_acquire_image", u32::MAX, -1);
            data.swapchain.acquire_image()
        };
        let index = match acquired {
            Ok(index) => index,
            Err(error) => return self.runtime_error(error),
        };
        self.image_index = index as usize;
        self.image_acquired = true;
        // The Rust wrapper treats positive TIMEOUT_EXPIRED as a successful wait.
        // Use the raw wait/release pair so only actual readiness permits reuse.
        // A timeout leaves the image acquired, so wait again rather than fail:
        // a frame error is permanent, and a long hitch (shader compilation, a
        // stage texture upload) must not end compositing for the session.
        // Only a runtime that stays stuck for all IMAGE_WAIT_ATTEMPTS is treated as failed.
        let info = xr::sys::SwapchainImageWaitInfo {
            ty: xr::sys::SwapchainImageWaitInfo::TYPE,
            next: std::ptr::null(),
            timeout: xr::Duration::from_nanos(IMAGE_WAIT_SLICE_MS as i64 * 1_000_000),
        };
        let _api_trace = crate::api_trace::Span::new("xr_wait_image", u32::MAX, -1);
        tracy_span!("wait swapchain image");
        let mut waits = 0u32;
        loop {
            let result = unsafe {
                (data.swapchain.instance().fp().wait_swapchain_image)(
                    data.swapchain.as_raw(),
                    &info,
                )
            };
            match result {
                xr::sys::Result::SUCCESS => return true,
                xr::sys::Result::TIMEOUT_EXPIRED if waits + 1 < IMAGE_WAIT_ATTEMPTS => {
                    waits += 1;
                    warn!(
                        "swapchain image {index} not ready after {}ms; still waiting",
                        waits * IMAGE_WAIT_SLICE_MS
                    );
                }
                error => return self.runtime_error(error),
            }
        }
    }

    fn wait_frame(&mut self) -> Option<(xr::Time, i64)> {
        if self.frame_error.is_some() {
            return None;
        }
        let waited = {
            let _api_trace = crate::api_trace::Span::new("xr_wait_frame", u32::MAX, -1);
            tracy_span!("wait frame");
            self.waiter.wait()
        };
        let frame_state = match waited {
            Ok(state) => state,
            Err(error) => {
                self.runtime_error(error);
                return None;
            }
        };
        // SuspendRendering stops application projection submissions, but the compositor
        // still has work to do: stage overrides and loading environments must remain head-tracked.
        self.should_render = frame_state.should_render;
        trace!(
            "[alyx-comp] xrWaitFrame should_render={} predicted_time={} predicted_period_ns={}",
            frame_state.should_render,
            frame_state.predicted_display_time.as_nanos(),
            frame_state.predicted_display_period.as_nanos()
        );
        Some((
            frame_state.predicted_display_time,
            frame_state.predicted_display_period.as_nanos(),
        ))
    }

    fn begin_frame(&mut self, index: u32) {
        if self.frame_error.is_some() || !self.release_acquired_image() {
            return;
        }
        if self.swapchain_data.is_some() && !self.acquire_swapchain_image() {
            return;
        }
        {
            let _api_trace = crate::api_trace::Span::new("xr_begin_frame", u32::MAX, -1);
            tracy_span!("begin frame");
            if let Err(error) = self.stream.begin() {
                self.runtime_error(error);
                return;
            }
        }
        self.backend.begin_gpu_timing(index);
        self.eyes_submitted = [None; 2];
        self.eyes_depth = [None; 2];
        self.submitting_null = false;
        trace!("frame begin");
    }

    fn submit_impl(
        &mut self,
        session_data: &SessionData,
        eye: vr::EVREye,
        texture: G::OpenVrTexture,
        depth_info: Option<vr::VRTextureDepthInfo_t>,
        clip_planes: crate::system::RecordedClipPlanes,
        color_space: vr::EColorSpace,
        bounds: vr::VRTextureBounds_t,
        submit_flags: vr::EVRSubmitFlags,
    ) -> Result<(), vr::EVRCompositorError>
    where
        <G::Api as xr::Graphics>::Format: Eq,
        for<'b> &'b openxr_data::GraphicalSession:
            TryInto<&'b openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        if self.frame_error.is_some() {
            return Err(vr::EVRCompositorError::RequestFailed);
        }
        trace!(
            "[alyx-comp] submit_impl eye={eye:?} should_render={} suspended={} fade_grid={} image_acquired={} eye_ready={:?}",
            self.should_render,
            self.app_suspend_render,
            self.app_fade_grid,
            self.image_acquired,
            self.eyes_submitted
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>()
        );

        // No Man's Sky does this.
        if self.eyes_submitted[eye as usize].is_some() {
            return Err(vr::EVRCompositorError::AlreadySubmitted);
        }

        self.eyes_submitted[eye as usize] = if self.should_render && !self.app_suspend_render {
            // Make sure our image dimensions haven't changed.
            let new_info = self
                .backend
                .swapchain_info_for_texture(texture, bounds, color_space);

            is_valid_swapchain_info(&new_info)
                .then(|| {
                    assert!(
                        !self.submitting_null,
                        "App submitted a null texture and a normal texture in the same frame"
                    );

                    if !self.swapchain_data.as_ref().is_some_and(|data| {
                        is_usable_swapchain(&data.info, data.initial_format, &new_info)
                    }) {
                        info!("recreating swapchain (for {eye:?})");
                        self.recreate_swapchain(session_data, new_info);
                        if self.frame_error.is_some() {
                            return SubmittedEye::default();
                        }
                    }

                    SubmittedEye {
                        extent: self.backend.copy_texture_to_swapchain(
                            eye,
                            texture,
                            color_space,
                            bounds,
                            self.image_index,
                            submit_flags,
                        ),
                        flip_vertically: bounds.vertically_flipped(),
                    }
                })
                .or_else(|| {
                    trace!("submitting null this frame");
                    self.submitting_null = true;
                    Some(Default::default())
                })
        } else {
            Some(Default::default())
        };

        // Optional depth layer forwarding (Submit_TextureWithDepth or DXMT auto-depth).
        if self.should_render
            && !self.app_suspend_render
            && !self.submitting_null
            && self.frame_error.is_none()
            && session_data.session.instance().exts().khr_composition_layer_depth.is_some()
        {
            let mut from_auto_depth = false;
            let depth_candidate = depth_info
                .and_then(|di| {
                    if di.handle.is_null() {
                        return None;
                    }
                    let (min_depth, max_depth, near_z, far_z) =
                        crate::graphics_backends::extract_depth_planes(&di.mProjection, di.vRange.v)?;
                    Some(crate::graphics_backends::AutoDepthCandidate {
                        handle: di.handle,
                        min_depth,
                        max_depth,
                        near_z,
                        far_z,
                    })
                })
                .or_else(|| {
                    let cand = self
                        .backend
                        .auto_depth_for_eye(eye, texture, bounds, clip_planes);
                    if cand.is_some() {
                        from_auto_depth = true;
                    }
                    cand
                });
            if let Some(cand) = depth_candidate {
                if let Some(dinfo) = self.backend.depth_swapchain_info_for_texture(cand.handle, bounds) {
                    if self.ensure_depth_swapchain_and_acquire(session_data, dinfo) {
                        if let Some(extent) = self.backend.copy_depth_to_swapchain(
                            eye,
                            cand.handle,
                            bounds,
                            self.depth_image_index,
                            submit_flags,
                        ) {
                            self.eyes_depth[eye as usize] = Some(crate::graphics_backends::SubmittedDepth {
                                extent,
                                min_depth: cand.min_depth,
                                max_depth: cand.max_depth,
                                near_z: cand.near_z,
                                far_z: cand.far_z,
                            });
                        }
                    }
                }
                if from_auto_depth {
                    self.backend.release_auto_depth_handle(cand.handle);
                }
            }
        }

        trace!(
            "[alyx-comp] submitted eye={eye:?} eye_ready={:?} projection_copy_enabled={}",
            self.eyes_submitted
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>(),
            self.should_render && !self.app_suspend_render
        );
        if self.frame_error.is_some() {
            return Err(vr::EVRCompositorError::RequestFailed);
        }
        if self.eyes_submitted.iter().all(|eye| eye.is_some()) {
            if !self.app_suspend_render && self.should_render && !self.submitting_null {
                self.backend.end_application_gpu_timing();
            }
            self.backend.finish_gpu_timing();
        }
        if self.eyes_submitted.iter().all(|eye| eye.is_some())
            && !self.app_suspend_render
            && !self.release_acquired_image()
        {
            return Err(vr::EVRCompositorError::RequestFailed);
        }

        Ok(())
    }

    fn end_frame(
        &mut self,
        session_data: &SessionData,
        system: &System,
        display_time: xr::Time,
        overlays: Option<&OverlayMan>,
        stage: Option<&crate::stage::StageAsset>,
    ) where
        for<'a> &'a openxr_data::GraphicalSession:
            TryInto<&'a openxr_data::Session<G::Api>, Error: std::fmt::Display>,
        for<'b> &'b crate::overlay::AnySwapchainMap:
            TryInto<&'b crate::overlay::SwapchainMap<G::Api>, Error: std::fmt::Display>,
        <G::Api as xr::Graphics>::Format: Eq + std::fmt::Debug,
    {
        if self.frame_error.is_some() {
            return;
        }
        let mut proj_layer_views = Vec::new();
        let mut depth_layer_infos: Vec<xr::sys::CompositionLayerDepthInfoKHR> = Vec::new();
        trace!(
            "[alyx-comp] end_frame begin should_render={} suspended={} fade_grid={} stage_active={} eye_ready={:?} submitting_null={} image_acquired={}",
            self.should_render,
            self.app_suspend_render,
            self.app_fade_grid,
            stage.is_some(),
            self.eyes_submitted
                .iter()
                .map(Option::is_some)
                .collect::<Vec<_>>(),
            self.submitting_null,
            self.image_acquired
        );

        // If the application is suspended and there is no stage we can draw this
        // frame, release the image before creating any projection views that borrow
        // the swapchain.
        if self.app_suspend_render
            && (!self.should_render || stage.is_none())
            && self.image_acquired
            && !self.release_acquired_image()
        {
            return;
        }

        let application_projection_ready = self.should_render
            && !self.app_suspend_render
            && !self.submitting_null
            && self.eyes_submitted.iter().all(|eye| eye.is_some());
        let prefer_application_projection = std::env::var("XRIZER_PREFER_APPLICATION_PROJECTION")
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
        let bypass_stage = prefer_application_projection
            && application_projection_ready
            && stage.is_some()
            && self.app_fade_grid;
        if bypass_stage && !self.application_projection_override_logged {
            info!(
                "application stereo projection is ready; bypassing active stage override by request"
            );
            self.application_projection_override_logged = true;
        }

        let stage_requested = self.should_render
            && stage.is_some()
            && (self.app_suspend_render || self.app_fade_grid)
            && !bypass_stage;
        let supports_stage = self.backend.supports_stage_rendering();
        if stage_requested && !supports_stage && !self.unsupported_stage_logged {
            warn!(
                "stage overrides are unsupported by this graphics backend; retaining application/skybox layers"
            );
            self.unsupported_stage_logged = true;
        }
        let stage_requested = stage_requested && supports_stage;
        let mut stage_rendered = false;

        // Alyx can request its startup stage before submitting any frame.
        if stage_requested && self.swapchain_data.is_none() {
            let (width, height) = system.recommended_render_target_size();
            if let Some(info) = self.backend.stage_swapchain_info(width, height) {
                info!("creating swapchain for stage override: {width}x{height}");
                self.recreate_swapchain(session_data, info);
                if self.frame_error.is_some() {
                    return;
                }
            }
        }
        if stage_requested {
            let stage = stage.expect("stage_requested requires a stage asset");
            if self.swapchain_data.is_none() {
                warn!("stage override is active but no compositor swapchain exists yet");
            } else {
                let (recommended_width, recommended_height) =
                    system.recommended_render_target_size();
                let needs_recreate = self.swapchain_data.as_ref().is_some_and(|data| {
                    data.info.width != recommended_width
                        || data.info.height != recommended_height
                        || data.info.array_size != 2
                        || data.info.sample_count != 1
                });

                if needs_recreate {
                    if self.image_acquired && !self.release_acquired_image() {
                        return;
                    }

                    let current_info = &self
                        .swapchain_data
                        .as_ref()
                        .expect("stage swapchain disappeared")
                        .info;
                    let stage_info = xr::SwapchainCreateInfo {
                        create_flags: current_info.create_flags,
                        usage_flags: current_info.usage_flags
                            | xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                            | xr::SwapchainUsageFlags::TRANSFER_DST,
                        format: current_info.format,
                        sample_count: 1,
                        width: recommended_width,
                        height: recommended_height,
                        face_count: current_info.face_count,
                        array_size: 2,
                        mip_count: current_info.mip_count,
                    };

                    info!(
                        "recreating swapchain for stage override: {}x{}",
                        recommended_width, recommended_height
                    );
                    self.recreate_swapchain(session_data, stage_info);
                    if self.frame_error.is_some() {
                        return;
                    }
                } else if !self.image_acquired && !self.acquire_swapchain_image() {
                    return;
                }

                let crate::system::ViewData { flags, views } =
                    system.get_views(session_data.current_origin_as_reference_space());
                let extent = xr::Extent2Di {
                    width: recommended_width as i32,
                    height: recommended_height as i32,
                };

                match self
                    .backend
                    .render_stage(stage, &views, self.image_index, extent)
                {
                    Ok(()) => {
                        if self.image_acquired && !self.release_acquired_image() {
                            return;
                        }

                        let swapchain_data = self
                            .swapchain_data
                            .as_ref()
                            .expect("stage swapchain disappeared after render");
                        proj_layer_views = views
                            .into_iter()
                            .enumerate()
                            .map(|(eye_index, view)| {
                                let pose = xr::Posef {
                                    orientation: if flags
                                        .contains(xr::ViewStateFlags::ORIENTATION_VALID)
                                    {
                                        view.pose.orientation
                                    } else {
                                        xr::Quaternionf::IDENTITY
                                    },
                                    position: if flags.contains(xr::ViewStateFlags::POSITION_VALID)
                                    {
                                        view.pose.position
                                    } else {
                                        xr::Vector3f::default()
                                    },
                                };

                                let sub_image = xr::SwapchainSubImage::new()
                                    .swapchain(&swapchain_data.swapchain)
                                    .image_array_index(eye_index as u32)
                                    .image_rect(xr::Rect2Di {
                                        extent,
                                        offset: xr::Offset2Di::default(),
                                    });

                                xr::CompositionLayerProjectionView::new()
                                    .fov(view.fov)
                                    .pose(pose)
                                    .sub_image(sub_image)
                            })
                            .collect();
                        stage_rendered = true;
                        trace!("stage override projection rendered");
                    }
                    Err(error) => {
                        warn!("failed to render stage override: {error}");
                        if self.image_acquired && !self.release_acquired_image() {
                            return;
                        }
                    }
                }
            }
        }

        // A stage attempt can recreate the swapchain and clear the eyes.
        // Never use the pre-attempt readiness to index those discarded images.
        let application_projection_ready =
            application_projection_ready && self.eyes_submitted.iter().all(Option::is_some);
        if !stage_rendered && application_projection_ready {
            let swapchain_data = self
                .swapchain_data
                .as_ref()
                .expect("Swapchain data unexpectedly invalid on submit");

            let crate::system::ViewData { flags, views } =
                system.get_views(session_data.current_origin_as_reference_space());
            let use_depth = self.depth_swapchain_data.is_some()
                && self.eyes_depth.iter().all(Option::is_some);
            if use_depth {
                let dsc = &self.depth_swapchain_data.as_ref().unwrap().swapchain;
                depth_layer_infos = self
                    .eyes_depth
                    .iter()
                    .enumerate()
                    .map(|(eye_index, d)| {
                        let d = d.unwrap();
                        xr::sys::CompositionLayerDepthInfoKHR {
                            ty: xr::sys::CompositionLayerDepthInfoKHR::TYPE,
                            next: std::ptr::null(),
                            sub_image: xr::sys::SwapchainSubImage {
                                swapchain: dsc.as_raw(),
                                image_rect: xr::Rect2Di {
                                    extent: d.extent,
                                    offset: xr::Offset2Di::default(),
                                },
                                image_array_index: eye_index as u32,
                            },
                            min_depth: d.min_depth,
                            max_depth: d.max_depth,
                            near_z: d.near_z,
                            far_z: d.far_z,
                        }
                    })
                    .collect();
            }
            proj_layer_views = views
                .into_iter()
                .enumerate()
                .map(|(eye_index, view)| {
                    let pose = xr::Posef {
                        orientation: if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
                            view.pose.orientation
                        } else {
                            xr::Quaternionf::IDENTITY
                        },
                        position: if flags.contains(xr::ViewStateFlags::POSITION_VALID) {
                            view.pose.position
                        } else {
                            xr::Vector3f::default()
                        },
                    };

                    let SubmittedEye {
                        extent,
                        flip_vertically,
                    } = self.eyes_submitted[eye_index]
                        .unwrap_or_else(|| panic!("Eye {eye_index} has not been submitted!"));
                    let mut fov = view.fov;
                    if flip_vertically {
                        std::mem::swap(&mut fov.angle_up, &mut fov.angle_down);
                    }

                    let sub_image = xr::SwapchainSubImage::new()
                        .swapchain(&swapchain_data.swapchain)
                        .image_array_index(eye_index as u32)
                        .image_rect(xr::Rect2Di {
                            extent,
                            offset: xr::Offset2Di::default(),
                        });

                    let mut raw_view = xr::CompositionLayerProjectionView::new()
                        .fov(fov)
                        .pose(pose)
                        .sub_image(sub_image)
                        .into_raw();
                    if let Some(depth_info) = depth_layer_infos.get(eye_index) {
                        raw_view.next =
                            (depth_info as *const xr::sys::CompositionLayerDepthInfoKHR).cast();
                    }
                    unsafe { xr::CompositionLayerProjectionView::from_raw(raw_view) }
                })
                .collect()
        }

        let mut proj_layer = None;
        if !proj_layer_views.is_empty() {
            trace!(
                "{} projection layer present",
                if stage_rendered {
                    "stage"
                } else {
                    "application"
                }
            );
            proj_layer = Some(
                xr::CompositionLayerProjection::new()
                    .space(session_data.tracking_space())
                    .views(&proj_layer_views),
            );
        }

        let mut layers: Vec<&xr::CompositionLayerBase<_>> = Vec::new();
        if let Some(layer) = proj_layer.as_ref() {
            layers.push(layer);
        }

        let overlay_layers;
        if let Some(overlay_man) = overlays {
            let hide_skybox_with_projection = std::env::var("XRIZER_HIDE_SKYBOX_WITH_PROJECTION")
                .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
            // A stage override replaces SteamVR's grid/environment. Do not put the
            // equirect loading skybox in front of the stage projection.
            let render_skybox = self.app_fade_grid
                && !stage_rendered
                && !(hide_skybox_with_projection && proj_layer.is_some());

            overlay_layers = overlay_man.get_layers(session_data, render_skybox);
            layers.extend(overlay_layers.iter().map(Deref::deref));
        }

        trace!(
            "[alyx-comp] xrEndFrame layers={} projection={} projection_source={} app_projection_ready={} stage_requested={} stage_rendered={} suspended={} fade_grid={}",
            layers.len(),
            proj_layer.is_some(),
            if stage_rendered {
                "stage"
            } else if proj_layer.is_some() {
                "application"
            } else {
                "none"
            },
            application_projection_ready,
            stage_requested,
            stage_rendered,
            self.app_suspend_render,
            self.app_fade_grid
        );

        self.backend.finish_gpu_timing();
        let result = {
            let _api_trace = crate::api_trace::Span::new("xr_end_frame", u32::MAX, -1);
            self.stream
                .end(display_time, xr::EnvironmentBlendMode::OPAQUE, &layers)
        };
        if let Err(error) = result {
            self.runtime_error(error);
        }

        trace!("frame submitted");
    }
}

pub fn is_usable_swapchain<G: xr::Graphics>(
    current: &xr::SwapchainCreateInfo<G>,
    creation_format: G::Format,
    new: &xr::SwapchainCreateInfo<G>,
) -> bool
where
    G::Format: Eq,
{
    creation_format == new.format
        && current.width >= new.width
        && current.height >= new.height
        && current.array_size == new.array_size
        && current.sample_count == new.sample_count
}

fn is_valid_swapchain_info<G: xr::Graphics>(info: &xr::SwapchainCreateInfo<G>) -> bool {
    info.width > 0 && info.height > 0
}

#[cfg(test)]
pub use tests::FakeGraphicsData;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics_backends::{GraphicsBackend, VulkanData};
    use std::cell::Cell;
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::thread_local;
    use vr::EVRCompositorError::*;
    use vr::IVRCompositor028_Interface;

    pub struct FakeGraphicsData {
        vk: Arc<VulkanData>,
        swapchain_format: Option<u32>,
    }
    thread_local! {
        static SWAPCHAIN_WIDTH: Cell<u32> = const { Cell::new(10) };
        static SWAPCHAIN_HEIGHT: Cell<u32> = const { Cell::new(10) };
        static SWAPCHAIN_FORMAT: Cell<u32> = const { Cell::new(0) };
        static STAGE_SUPPORTED: Cell<bool> = const { Cell::new(false) };
        static GPU_REQUESTED: Cell<bool> = const { Cell::new(false) };
        static GPU_SAMPLE: Cell<Option<crate::graphics_backends::ApplicationGpuTiming>> = const { Cell::new(Option::None) };
        static GPU_BEGINS: Cell<u32> = const { Cell::new(0) };
        static GPU_ENDS: Cell<u32> = const { Cell::new(0) };
    }

    pub enum FakeApi {}
    impl xr::Graphics for FakeApi {
        type Requirements = xr::vulkan::Requirements;
        type SessionCreateInfo = xr::vulkan::SessionCreateInfo;
        type Format = <xr::Vulkan as xr::Graphics>::Format;
        type SwapchainImage = <xr::Vulkan as xr::Graphics>::SwapchainImage;

        fn raise_format(x: i64) -> Self::Format {
            xr::Vulkan::raise_format(x)
        }

        fn lower_format(x: Self::Format) -> i64 {
            xr::Vulkan::lower_format(x)
        }

        fn requirements(
            instance: &openxr::Instance,
            system: openxr::SystemId,
        ) -> openxr::Result<Self::Requirements> {
            xr::Vulkan::requirements(instance, system)
        }

        unsafe fn create_session(
            instance: &openxr::Instance,
            system: openxr::SystemId,
            info: &Self::SessionCreateInfo,
        ) -> openxr::Result<openxr::sys::Session> {
            unsafe { xr::Vulkan::create_session(instance, system, info) }
        }

        fn enumerate_swapchain_images(
            _: &openxr::Swapchain<Self>,
        ) -> openxr::Result<Vec<Self::SwapchainImage>> {
            Ok(Vec::new())
        }
    }

    impl GraphicsBackend for FakeGraphicsData {
        fn gpu_timing_requested(&self) -> bool {
            GPU_REQUESTED.get()
        }
        fn begin_application_gpu_timing(&mut self, _: u32, _: f64) {
            GPU_BEGINS.set(GPU_BEGINS.get() + 1);
        }
        fn end_application_gpu_timing(&mut self) {
            GPU_ENDS.set(GPU_ENDS.get() + 1);
        }
        fn application_gpu_timing(
            &mut self,
            _: u32,
        ) -> Option<crate::graphics_backends::ApplicationGpuTiming> {
            GPU_SAMPLE.get()
        }

        fn supports_stage_rendering(&self) -> bool {
            STAGE_SUPPORTED.get()
        }
        type Api = FakeApi;
        type OpenVrTexture = <VulkanData as GraphicsBackend>::OpenVrTexture;
        type NiceFormat = <VulkanData as GraphicsBackend>::NiceFormat;

        fn to_nice_format(format: <Self::Api as openxr::Graphics>::Format) -> Self::NiceFormat {
            VulkanData::to_nice_format(format)
        }
        fn session_create_info(&self) -> <Self::Api as openxr::Graphics>::SessionCreateInfo {
            self.vk.session_create_info()
        }

        fn get_texture(texture: &openvr::Texture_t) -> Option<Self::OpenVrTexture> {
            VulkanData::get_texture(texture)
        }

        fn swapchain_info_for_texture(
            &self,
            _: Self::OpenVrTexture,
            _: openvr::VRTextureBounds_t,
            _: openvr::EColorSpace,
        ) -> openxr::SwapchainCreateInfo<Self::Api> {
            xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::EMPTY,
                format: SWAPCHAIN_FORMAT.get(),
                sample_count: 1,
                width: SWAPCHAIN_WIDTH.get(),
                height: SWAPCHAIN_HEIGHT.get(),
                face_count: 1,
                array_size: 2,
                mip_count: 1,
            }
        }

        fn store_swapchain_images(
            &mut self,
            _images: Vec<<Self::Api as openxr::Graphics>::SwapchainImage>,
            format: u32,
        ) {
            self.swapchain_format.replace(format);
        }

        fn copy_texture_to_swapchain(
            &self,
            _eye: openvr::EVREye,
            _texture: Self::OpenVrTexture,
            _color_space: vr::EColorSpace,
            _bounds: openvr::VRTextureBounds_t,
            _image_index: usize,
            _submit_flags: openvr::EVRSubmitFlags,
        ) -> openxr::Extent2Di {
            xr::Extent2Di::default()
        }

        fn copy_overlay_to_swapchain(
            &mut self,
            _texture: Self::OpenVrTexture,
            _bounds: openvr::VRTextureBounds_t,
            _image_index: usize,
        ) -> openxr::Extent2Di {
            xr::Extent2Di::default()
        }
    }

    impl FakeGraphicsData {
        fn texture(data: &Arc<VulkanData>) -> vr::Texture_t {
            vr::Texture_t {
                eType: vr::ETextureType::Reserved,
                handle: Arc::into_raw(data.clone()) as _,
                eColorSpace: vr::EColorSpace::Auto,
            }
        }

        pub fn new(texture: &vr::Texture_t) -> Self {
            assert_eq!(texture.eType, vr::ETextureType::Reserved);
            let ptr = texture.handle as *const VulkanData;
            let vk = unsafe {
                Arc::increment_strong_count(ptr);
                Arc::from_raw(ptr)
            };
            Self {
                vk,
                swapchain_format: Option::None,
            }
        }
    }

    struct Fixture {
        comp: Arc<Compositor>,
        vk: Arc<VulkanData>,
    }

    impl Fixture {
        fn new() -> Self {
            let xr = Arc::new(OpenXrData::new(&Injector::default()).unwrap());
            let vk = Arc::new(VulkanData::new_temporary(&xr.instance, xr.system_id));
            let comp = Arc::new(Compositor::new(xr.clone(), &Injector::default()));
            xr.compositor.set(Arc::downgrade(&comp));
            crate::init_logging();

            Self { comp, vk }
        }

        fn wait_get_poses(&self) -> vr::EVRCompositorError {
            self.comp
                .WaitGetPoses(std::ptr::null_mut(), 0, std::ptr::null_mut(), 0)
        }

        fn submit(&self, eye: vr::EVREye) -> vr::EVRCompositorError {
            self.comp.Submit(
                eye,
                &FakeGraphicsData::texture(&self.vk),
                std::ptr::null(),
                vr::EVRSubmitFlags::Default,
            )
        }

        fn ensure_real_session(&self, explicit: bool) {
            // synchronize session
            assert_eq!(self.wait_get_poses(), None);
            if explicit {
                assert_eq!(self.comp.SubmitExplicitTimingData(), None);
            }
            assert_eq!(self.submit(vr::EVREye::Left), None);
            assert_eq!(self.submit(vr::EVREye::Right), None);
            if explicit {
                self.comp.PostPresentHandoff();
            } else {
                assert_eq!(self.wait_get_poses(), None);
            }

            let data = self.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(!ctrl.should_render);
        }

        #[track_caller]
        fn check_frame_state(&self, state: fakexr::FrameState) {
            let session = self.comp.openxr.session_data.get().session.as_raw();
            assert_eq!(fakexr::session_frame_state(session), state);
        }
    }

    #[test]
    fn bad_bounds() {
        let f = Fixture::new();

        let bad_bounds = [
            // bound greater than 1 (Superhot does this)
            vr::VRTextureBounds_t {
                vMin: 0.0,
                vMax: 1.1,
                uMin: 0.0,
                uMax: 1.0,
            },
            // bound greater than 1
            vr::VRTextureBounds_t {
                vMin: 0.0,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.1,
            },
            // negative bound
            vr::VRTextureBounds_t {
                vMin: -0.1,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.0,
            },
            // min/max equal
            vr::VRTextureBounds_t {
                vMin: 1.0,
                vMax: 1.0,
                uMin: 0.0,
                uMax: 1.0,
            },
        ];

        for bound in bad_bounds {
            assert_eq!(
                f.comp.Submit(
                    vr::EVREye::Left,
                    &FakeGraphicsData::texture(&f.vk),
                    &bound,
                    vr::EVRSubmitFlags::Default,
                ),
                InvalidBounds,
                "Bound didn't return InvalidBounds: {bound:?}"
            );
        }
    }

    #[test]
    fn allow_flipped_bounds() {
        let Fixture { comp, .. } = Fixture::new();

        assert_ne!(
            comp.Submit(
                vr::EVREye::Left,
                std::ptr::null(),
                &vr::VRTextureBounds_t {
                    uMin: 0.0,
                    vMin: 1.0,
                    uMax: 1.0,
                    vMax: 0.0
                },
                vr::EVRSubmitFlags::Default
            ),
            InvalidBounds
        );
    }

    #[test]
    fn error_on_multiple_same_eye_submit() {
        let f = Fixture::new();

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert_eq!(f.submit(vr::EVREye::Left), AlreadySubmitted);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
    }

    #[test]
    fn allow_waitgetposes_without_submit() {
        let f = Fixture::new();

        // Enable frame controller
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.wait_get_poses(), None);
    }

    #[test]
    fn unsupported_stage_keeps_submitted_application_eyes() {
        check_stage_fallback(false);
    }

    #[test]
    fn failed_stage_recreation_does_not_reuse_discarded_eyes() {
        check_stage_fallback(true);
    }

    fn check_stage_fallback(supported: bool) {
        STAGE_SUPPORTED.set(supported);
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.openxr.poll_events();
        // Match a complete application stereo pair while a loading-stage asset
        // is active, with a different recommended stage target size.
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        let data = f.comp.openxr.session_data.get();
        let system = f
            .comp
            .system
            .force(|injector| System::new(f.comp.openxr.clone(), injector));
        let mut lock = data.comp_data.0.lock().unwrap();
        let DynFrameController::Fake(ctrl) = lock.as_mut().unwrap() else {
            panic!("missing fake controller");
        };
        ctrl.should_render = true;
        ctrl.app_fade_grid = true;
        ctrl.eyes_submitted = [Some(SubmittedEye {
            extent: xr::Extent2Di {
                width: 40,
                height: 40,
            },
            flip_vertically: false,
        }); 2];
        let original = ctrl.swapchain_data.as_ref().unwrap().swapchain.as_raw();
        let stage = crate::stage::StageAsset {
            id: 1,
            source_path: "regression-stage".into(),
            vertices: Vec::new(),
            indices: Vec::new(),
            texture_rgba: vec![255; 4],
            texture_width: 1,
            texture_height: 1,
            texture_luminance: false,
            model_transform: glam::Mat4::IDENTITY,
            settings: crate::stage::StageSettings::default(),
        };
        ctrl.end_frame(
            &data,
            &system,
            xr::Time::from_nanos(0),
            Option::None,
            Some(&stage),
        );
        let current = ctrl.swapchain_data.as_ref().unwrap().swapchain.as_raw();
        if supported {
            assert_ne!(current, original);
            assert!(ctrl.eyes_submitted.iter().all(Option::is_none));
        } else {
            assert_eq!(current, original);
            assert!(ctrl.eyes_submitted.iter().all(Option::is_some));
        }
        STAGE_SUPPORTED.set(false);
    }

    #[test]
    fn recreate_swapchain() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        let get_swapchain_width = || {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            ctrl.swapchain_data
                .as_ref()
                .expect("swapchain info missing")
                .info
                .width
        };

        let old_width = get_swapchain_width();
        SWAPCHAIN_WIDTH.set(40);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        let new_width = get_swapchain_width();
        assert_ne!(old_width, new_width);

        assert_eq!(f.wait_get_poses(), None);
        SWAPCHAIN_WIDTH.set(20);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        let newer_width = get_swapchain_width();
        assert_eq!(newer_width, new_width);
    }

    #[test]
    fn explicit_timing_keeps_waitposes_off_queue_and_marks_after_stereo() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.PostPresentHandoff();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        let before = GPU_BEGINS.get();
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(GPU_BEGINS.get(), before);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        assert_eq!(GPU_BEGINS.get(), before + 1);
        let ends = GPU_ENDS.get();
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(GPU_ENDS.get(), ends);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        assert_eq!(GPU_ENDS.get(), ends + 1);
    }

    #[test]
    fn measured_timing_is_unavailable_until_gpu_result_and_preserves_abi_tail() {
        let f = Fixture::new();
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        GPU_REQUESTED.set(true);
        GPU_SAMPLE.set(Option::None);
        let mut record = vr::Compositor_FrameTiming::default();
        record.m_nSize = std::mem::size_of_val(&record) as u32;
        assert!(!f.comp.GetFrameTiming(&mut record, 0));
        GPU_SAMPLE.set(Some(crate::graphics_backends::ApplicationGpuTiming {
            frame: 42,
            system_seconds: 1.25,
            client_interval_ms: 22.2,
            pre_submit_gpu_ms: 17.75,
        }));
        assert!(f.comp.GetFrameTiming(&mut record, 0));
        assert_eq!(record.m_nFrameIndex, 42);
        assert_eq!(record.m_flPreSubmitGpuMs, 17.75);
        assert_eq!(record.m_flTotalRenderGpuMs, 17.75);
        assert_eq!(record.m_flCompositorRenderGpuMs, 0.0);
        let size = offset_of!(vr::Compositor_FrameTiming, m_HmdPose)
            + size_of::<vr::TrackedDevicePose_t>();
        let words = (size + 32).div_ceil(8);
        let mut storage = vec![0xa5a5a5a5a5a5a5a5u64; words];
        let pointer = storage.as_mut_ptr().cast::<vr::Compositor_FrameTiming>();
        unsafe {
            (&raw mut (*pointer).m_nSize).write(size as u32);
        }
        assert!(f.comp.GetFrameTiming(pointer, 0));
        let bytes =
            unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), storage.len() * 8) };
        assert!(bytes[size..].iter().all(|byte| *byte == 0xa5));
        GPU_SAMPLE.set(Option::None);
        GPU_REQUESTED.set(false);
    }

    #[test]
    fn get_frame_timing() {
        let f = Fixture::new();
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        f.comp.PostPresentHandoff();

        let mut timing = MaybeUninit::new(vr::Compositor_FrameTiming::default());
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize)
                .write(std::mem::size_of::<vr::Compositor_FrameTiming>() as u32);
        }
        assert!(f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
        let snapshot = unsafe { timing.assume_init() };
        assert_eq!(snapshot.m_flCompositorRenderGpuMs, 0.0);
        assert_eq!(snapshot.m_flTotalRenderGpuMs, 0.0);
        assert!(snapshot.m_flNewPosesReadyMs >= 0.0);
        let mut range = [vr::Compositor_FrameTiming::default(); 4];
        range[0].m_nSize = size_of::<vr::Compositor_FrameTiming>() as u32;
        assert_eq!(f.comp.GetFrameTimings(range.as_mut_ptr(), 4), 1);
        assert_eq!(range[0].m_nFrameIndex, snapshot.m_nFrameIndex);
        let small_size = std::mem::offset_of!(vr::Compositor_FrameTiming, m_HmdPose)
            + std::mem::size_of::<vr::TrackedDevicePose_t>();
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize).write(small_size as u32);
        }
        assert!(f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
        unsafe {
            (&raw mut (*timing.as_mut_ptr()).m_nSize).write(0);
        }
        assert!(!f.comp.GetFrameTiming(timing.as_mut_ptr(), 1));
    }

    #[test]
    fn zero_dims_texture() {
        let f = Fixture::new();
        SWAPCHAIN_WIDTH.set(0);
        SWAPCHAIN_HEIGHT.set(0);

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_none());
            assert!(!ctrl.should_render);
        }
        SWAPCHAIN_WIDTH.set(10);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_none());
            assert!(ctrl.should_render);
        }
        SWAPCHAIN_HEIGHT.set(10);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        assert_eq!(f.wait_get_poses(), None);
        {
            let data = f.comp.openxr.session_data.get();
            let lock = data.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
                panic!("Frame controller was not set up or not faked!");
            };
            assert!(ctrl.swapchain_data.is_some());
            assert!(ctrl.should_render);
        }
    }

    #[test]
    fn vulkan_extensions() {
        let f = Fixture::new();

        fn tst(func: impl Fn(*mut c_char, u32) -> u32, dbg: &str) {
            // Normal flow
            let size = func(std::ptr::null_mut(), 0);
            let mut exts = vec![0; size as usize];
            func(exts.as_mut_ptr(), exts.len() as u32);

            let data = unsafe { CStr::from_ptr(exts.as_ptr()) };
            assert_eq!(data, c"VK_foo VK_bar", "{dbg}");

            // Oversized buffer
            let mut exts = vec![0; size as usize * 2];
            func(exts.as_mut_ptr(), exts.len() as u32);

            let data = unsafe { CStr::from_ptr(exts.as_ptr()) };
            assert_eq!(data, c"VK_foo VK_bar", "{dbg}");

            // Undersized buffer - should not crash
            let mut exts = vec![0];
            func(exts.as_mut_ptr(), exts.len() as u32);
        }

        tst(
            |buf, size| f.comp.GetVulkanInstanceExtensionsRequired(buf, size),
            "instance exts",
        );
        tst(
            |buf, size| {
                f.comp
                    .GetVulkanDeviceExtensionsRequired(std::ptr::null_mut(), buf, size)
            },
            "device exts",
        );
    }

    #[test]
    fn cleared_stage_worker_cannot_publish_a_stale_ready_event() {
        let mut state = StageState {
            generation: 2,
            loading: true,
            worker_active: true,
            ..Default::default()
        };
        // Clear advances the generation; the old worker must still retire but
        // cannot publish either an asset or readiness for the replacement.
        state.generation = 3;
        state.loading = false;
        let stale = crate::stage::StageAsset {
            id: 1,
            source_path: "stale".into(),
            vertices: Vec::new(),
            indices: Vec::new(),
            texture_rgba: vec![255; 4],
            texture_width: 1,
            texture_height: 1,
            texture_luminance: false,
            model_transform: glam::Mat4::IDENTITY,
            settings: crate::stage::StageSettings::default(),
        };
        assert!(!state.publish(2, Ok(stale)));
        assert!(!state.worker_active);
        assert!(!state.loading);
        assert!(state.asset.is_none());
    }

    #[test]
    fn release_failure_stops_submission_without_reusing_image() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        let raw = {
            let session = f.comp.openxr.session_data.get();
            let controller = session.comp_data.0.lock().unwrap();
            let DynFrameController::Fake(controller) = controller.as_ref().unwrap() else {
                panic!("expected fake controller");
            };
            controller
                .swapchain_data
                .as_ref()
                .unwrap()
                .swapchain
                .as_raw()
        };
        fakexr::set_swapchain_results(
            raw,
            xr::sys::Result::SUCCESS,
            xr::sys::Result::ERROR_SESSION_LOST,
        );
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), RequestFailed);
        let ownership = fakexr::swapchain_ownership(raw);
        assert!(ownership.0);
        assert_eq!(f.wait_get_poses(), RequestFailed);
        assert_eq!(f.submit(vr::EVREye::Left), RequestFailed);
        assert_eq!(fakexr::swapchain_ownership(raw), ownership);
    }

    #[test]
    fn wait_timeout_and_error_never_make_an_image_reusable() {
        for error in [
            xr::sys::Result::TIMEOUT_EXPIRED,
            xr::sys::Result::ERROR_RUNTIME_FAILURE,
        ] {
            let f = Fixture::new();
            f.ensure_real_session(false);
            {
                let session = f.comp.openxr.session_data.get();
                let mut controller = session.comp_data.0.lock().unwrap();
                let DynFrameController::Fake(controller) = controller.as_mut().unwrap() else {
                    panic!("expected fake controller");
                };
                assert!(controller.release_acquired_image());
                let raw = controller
                    .swapchain_data
                    .as_ref()
                    .unwrap()
                    .swapchain
                    .as_raw();
                fakexr::set_swapchain_results(raw, error, xr::sys::Result::SUCCESS);
                assert!(!controller.acquire_swapchain_image());
                assert_eq!(controller.frame_error, Some(error));
                let ownership = fakexr::swapchain_ownership(raw);
                assert!(ownership.0);
                assert!(!controller.release_acquired_image());
                assert!(!controller.acquire_swapchain_image());
                assert_eq!(fakexr::swapchain_ownership(raw), ownership);
            }
            assert_eq!(f.submit(vr::EVREye::Left), RequestFailed);
        }
    }

    #[test]
    fn unsupported_format() {
        let f = Fixture::new();
        SWAPCHAIN_FORMAT.set(1);
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        let data = f.comp.openxr.session_data.get();
        let lock = data.comp_data.0.lock().unwrap();
        let DynFrameController::Fake(ctrl) = lock.as_ref().unwrap() else {
            panic!("Frame controller was not set up or not faked!");
        };
        let data = ctrl
            .swapchain_data
            .as_ref()
            .expect("Swapchain data is missing");
        assert_eq!(data.initial_format, 1);
        assert_eq!(data.info.format, 0);
    }

    #[test]
    fn explicit_timing() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);

        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);

        assert_eq!(f.submit(vr::EVREye::Left), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.check_frame_state(fakexr::FrameState::Begun);

        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_no_submit() {
        let f = Fixture::new();
        f.ensure_real_session(false);

        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_multiple_waitgetposes() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);
        assert_eq!(f.wait_get_poses(), None);
        f.check_frame_state(fakexr::FrameState::Waited);
    }

    #[test]
    fn explicit_timing_multiple_submit_explicit_timing_data() {
        let f = Fixture::new();
        f.ensure_real_session(false);
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
    }

    #[test]
    fn explicit_timing_session_restart_after_waitgetposes() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        f.ensure_real_session(true);
        f.comp.openxr.restart_session();
        assert_eq!(f.wait_get_poses(), None);

        f.check_frame_state(fakexr::FrameState::Waited);
    }

    #[test]
    fn explicit_timing_submit_without_begun_frame() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        // The first Submit restarts the session while no frame has been begun, so the new swapchain has no acquired image when both eyes have been submitted
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);

        // The next frame should proceed as usual
        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(f.comp.SubmitExplicitTimingData(), None);
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }

    #[test]
    fn explicit_timing_unfocused() {
        let f = Fixture::new();
        f.comp.SetExplicitTimingMode(
            vr::EVRCompositorTimingMode::Explicit_ApplicationPerformsPostPresentHandoff,
        );

        f.comp.SubmitExplicitTimingData();
        assert_eq!(f.submit(vr::EVREye::Left), DoNotHaveFocus);
        assert_eq!(f.submit(vr::EVREye::Right), DoNotHaveFocus);

        assert_eq!(f.wait_get_poses(), None);
        f.comp.SubmitExplicitTimingData();
        assert_eq!(f.submit(vr::EVREye::Left), None);
        assert_eq!(f.submit(vr::EVREye::Right), None);
    }

    #[test]
    fn submit_overlay_without_projection_layer() {
        use crate::overlay::OverlayMan;
        use vr::IVROverlay027_Interface;

        let f = Fixture::new();
        let overlays = Arc::new(OverlayMan::new(f.comp.openxr.clone(), &Injector::default()));
        f.comp.overlays.set(Arc::downgrade(&overlays));
        overlays.compositor.set(Arc::downgrade(&f.comp));

        let mut overlay = 0;
        assert_eq!(
            overlays.CreateOverlay(
                c"test_overlay".as_ptr(),
                c"TestOverlay".as_ptr(),
                &mut overlay
            ),
            vr::EVROverlayError::None
        );

        assert_eq!(f.wait_get_poses(), None);
        assert_eq!(
            overlays.SetOverlayTexture(overlay, &FakeGraphicsData::texture(&f.vk)),
            vr::EVROverlayError::None
        );
        f.check_frame_state(fakexr::FrameState::Begun);
        assert_eq!(overlays.ShowOverlay(overlay), vr::EVROverlayError::None);
        f.comp.PostPresentHandoff();
        f.check_frame_state(fakexr::FrameState::Ended);
    }
}
