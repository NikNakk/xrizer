use super::{
    ApplicationGpuTiming, GraphicsBackend, vulkan_stage::StageDevice, vulkan_stage::StageRenderer,
    vulkan_timing::VulkanGpuTiming,
};
use ash::vk::{self, Handle};
use log::warn;
use openvr as vr;
use openxr as xr;
use std::collections::HashSet;
use std::ffi::{CString, c_char};
use std::sync::{LazyLock, Mutex};

// Some applications submit VK_QUEUE_FAMILY_IGNORED instead of their queue family.
// Recover only when there is exactly one possible queue, and verify its identity.
// Probing other, potentially uncreated queues with vkGetDeviceQueue is invalid.
fn resolve_queue_family_index(
    families: &[vk::QueueFamilyProperties],
    hint: u32,
    submitted_queue: vk::Queue,
    mut get_queue: impl FnMut(u32, u32) -> vk::Queue,
) -> Option<u32> {
    if families.get(hint as usize).is_some() {
        return Some(hint);
    }
    if families.len() == 1
        && families[0].queue_count == 1
        && families[0].queue_flags.contains(vk::QueueFlags::GRAPHICS)
        && get_queue(0, 0) == submitted_queue
    {
        return Some(0);
    }
    None
}

struct RealSessionData {
    images: Vec<vk::Image>,
    format: vk::Format,
    pool: vk::CommandPool,
    bufs: Vec<vk::CommandBuffer>,
    overlay_pipeline: Option<PipelineData>,
    /// One per swapchain image: signalled when that image's last overlay copy has finished.
    overlay_fences: Vec<vk::Fence>,
    /// The game image view and framebuffer each image's last overlay copy uses. They are
    /// destroyed only after its fence signals: the GPU may still be reading them.
    overlay_pending: Vec<Option<(vk::Framebuffer, vk::ImageView)>>,
}

impl RealSessionData {
    /// Waits for every overlay copy and destroys what the copies used.
    fn release_overlay_resources(&mut self, device: &ash::Device) {
        unsafe {
            if !self.overlay_fences.is_empty() {
                device
                    .wait_for_fences(&self.overlay_fences, true, u64::MAX)
                    .unwrap();
            }
            for (fb, view) in self.overlay_pending.iter_mut().filter_map(Option::take) {
                device.destroy_framebuffer(fb, None);
                device.destroy_image_view(view, None);
            }
            for fence in self.overlay_fences.drain(..) {
                device.destroy_fence(fence, None);
            }
        }
    }
}

pub struct VulkanData {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub queue_family_index: u32,
    real_data: Option<RealSessionData>,
    depth_images: Vec<vk::Image>,
    depth_pool: Option<vk::CommandPool>,
    depth_bufs: Vec<vk::CommandBuffer>,
    gpu_timing_requested: bool,
    gpu_timing: Option<VulkanGpuTiming>,
    stage: Option<StageRenderer>,
}

impl Drop for VulkanData {
    fn drop(&mut self) {
        unsafe {
            self.device.device_wait_idle().unwrap();
            if let Some(pool) = self.depth_pool.take() {
                self.device.destroy_command_pool(pool, None);
            }
        }
        self.depth_images.clear();
        self.depth_bufs.clear();
        drop(self.gpu_timing.take());
        drop(self.stage.take());
        match self.real_data.take() {
            // Temporary session - we created these handles, so let's destroy them
            None => unsafe {
                self.device.destroy_device(None);
                self.instance.destroy_instance(None);
            },
            // Real session - the handles come from the app, only destroy the command pool we created
            Some(mut data) => unsafe {
                data.release_overlay_resources(&self.device);
                self.device.destroy_command_pool(data.pool, None);
                if let Some(data) = &data.overlay_pipeline {
                    self.device.destroy_pipeline(data.pipeline, None);
                    self.device.destroy_pipeline_layout(data.layout, None);
                    self.device.destroy_render_pass(data.renderpass, None);
                    self.device.destroy_descriptor_pool(data.pool, None);
                    self.device.destroy_sampler(data.sampler, None);
                }
            },
        }
    }
}

impl GraphicsBackend for VulkanData {
    type Api = xr::Vulkan;
    type OpenVrTexture = *const vr::VRVulkanTextureData_t;
    type NiceFormat = vk::Format;

    #[inline]
    fn to_nice_format(format: u32) -> Self::NiceFormat {
        vk::Format::from_raw(format as _)
    }

    fn session_create_info(&self) -> <Self::Api as openxr::Graphics>::SessionCreateInfo {
        let queue_families = unsafe {
            self.instance
                .get_physical_device_queue_family_properties(self.physical_device)
        };
        let family = queue_families[self.queue_family_index as usize];
        let queue_index = (0..family.queue_count)
            .find(|idx| {
                let queue = unsafe { self.device.get_device_queue(self.queue_family_index, *idx) };
                queue == self.queue
            })
            .unwrap_or_else(|| {
                panic!(
                    "Could not find queue index for queue {:?} in family {}",
                    self.queue, self.queue_family_index
                )
            });

        xr::vulkan::SessionCreateInfo {
            instance: self.instance.handle().as_raw() as _,
            physical_device: self.physical_device.as_raw() as _,
            device: self.device.handle().as_raw() as _,
            queue_family_index: self.queue_family_index,
            queue_index,
        }
    }

    fn gpu_timing_requested(&self) -> bool {
        self.gpu_timing_requested
    }
    fn begin_application_gpu_timing(&mut self, frame: u32, seconds: f64) {
        if let Some(timing) = &mut self.gpu_timing {
            timing.begin(frame, seconds);
        }
    }
    fn end_application_gpu_timing(&mut self) {
        if let Some(timing) = &mut self.gpu_timing {
            timing.end();
        }
    }
    fn application_gpu_timing(&mut self, frames_ago: u32) -> Option<ApplicationGpuTiming> {
        self.gpu_timing
            .as_mut()
            .and_then(|timing| timing.sample(frames_ago))
    }

    fn depth_swapchain_info_for_texture(
        &self,
        depth_handle: *mut std::ffi::c_void,
        bounds: vr::VRTextureBounds_t,
    ) -> Option<xr::SwapchainCreateInfo<Self::Api>> {
        let texture = unsafe { depth_handle.cast::<vr::VRVulkanTextureData_t>().as_ref() }?;
        if texture.m_nImage == 0
            || texture.m_nWidth == 0
            || texture.m_nHeight == 0
            || texture.m_nSampleCount > 1
        {
            return None;
        }
        let (extent, _) = texture_extent_from_bounds(texture, bounds);
        if extent.width == 0 || extent.height == 0 {
            return None;
        }
        Some(xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT
                | xr::SwapchainUsageFlags::TRANSFER_DST
                | xr::SwapchainUsageFlags::SAMPLED,
            format: texture.m_nFormat,
            sample_count: 1,
            width: extent.width,
            height: extent.height,
            face_count: 1,
            array_size: 2,
            mip_count: 1,
        })
    }

    fn store_depth_swapchain_images(&mut self, images: Vec<u64>, _format: u32) {
        let images: Vec<vk::Image> = images.into_iter().map(vk::Image::from_raw).collect();
        let pool = unsafe {
            self.device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(self.queue_family_index),
                    None,
                )
                .unwrap()
        };
        let bufs = unsafe {
            self.device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count((images.len() * 2) as u32),
                )
                .unwrap()
        };
        if let Some(old_pool) = self.depth_pool.replace(pool) {
            unsafe {
                let _ = self.device.device_wait_idle();
                self.device.destroy_command_pool(old_pool, None);
            }
        }
        self.depth_images = images;
        self.depth_bufs = bufs;
    }

    fn copy_depth_to_swapchain(
        &self,
        eye: vr::EVREye,
        depth_handle: *mut std::ffi::c_void,
        bounds: vr::VRTextureBounds_t,
        image_index: usize,
        submit_flags: vr::EVRSubmitFlags,
    ) -> Option<xr::Extent2Di> {
        let dst_image = *self.depth_images.get(image_index)?;
        let buf = *self.depth_bufs.get(2 * image_index + eye as usize)?;
        let ptr = depth_handle.cast::<vr::VRVulkanTextureData_t>();
        if ptr.is_null() {
            return None;
        }
        let (texture, array_layer) =
            if (submit_flags & vr::EVRSubmitFlags::VulkanTextureWithArrayData).0 > 0 {
                let data = unsafe { &*ptr.cast::<vr::VRVulkanTextureArrayData_t>() };
                (&data._base, data.m_unArrayIndex)
            } else {
                (unsafe { &*ptr }, 0)
            };
        let (extent, offset) = texture_extent_from_bounds(texture, bounds);
        let src_image = vk::Image::from_raw(texture.m_nImage);
        self.record_commands(buf, || unsafe {
            let dst_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::DEPTH,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: eye as u32,
                layer_count: 1,
            };
            let src_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::DEPTH,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: array_layer,
                layer_count: 1,
            };
            self.device.cmd_pipeline_barrier(
                buf,
                vk::PipelineStageFlags::LATE_FRAGMENT_TESTS | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[
                    vk::ImageMemoryBarrier {
                        src_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                        dst_access_mask: vk::AccessFlags::TRANSFER_READ,
                        old_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                        new_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        image: src_image,
                        subresource_range: src_range,
                        ..Default::default()
                    },
                    vk::ImageMemoryBarrier {
                        src_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                        dst_access_mask: vk::AccessFlags::TRANSFER_WRITE,
                        old_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                        new_layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        image: dst_image,
                        subresource_range: dst_range,
                        ..Default::default()
                    },
                ],
            );
            let region = vk::ImageCopy {
                src_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::DEPTH,
                    mip_level: 0,
                    base_array_layer: array_layer,
                    layer_count: 1,
                },
                src_offset: vk::Offset3D {
                    x: offset.x,
                    y: offset.y,
                    z: 0,
                },
                dst_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::DEPTH,
                    mip_level: 0,
                    base_array_layer: eye as u32,
                    layer_count: 1,
                },
                dst_offset: vk::Offset3D::default(),
                extent: vk::Extent3D {
                    width: extent.width,
                    height: extent.height,
                    depth: 1,
                },
            };
            self.device.cmd_copy_image(
                buf,
                src_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
            );
            self.device.cmd_pipeline_barrier(
                buf,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[
                    vk::ImageMemoryBarrier {
                        src_access_mask: vk::AccessFlags::TRANSFER_READ,
                        dst_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                            | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                        old_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        new_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                        image: src_image,
                        subresource_range: src_range,
                        ..Default::default()
                    },
                    vk::ImageMemoryBarrier {
                        src_access_mask: vk::AccessFlags::TRANSFER_WRITE,
                        dst_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                            | vk::AccessFlags::SHADER_READ,
                        old_layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        new_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                        image: dst_image,
                        subresource_range: dst_range,
                        ..Default::default()
                    },
                ],
            );
        });
        Some(xr::Extent2Di {
            width: extent.width as i32,
            height: extent.height as i32,
        })
    }

    fn get_texture(texture: &vr::Texture_t) -> Option<Self::OpenVrTexture> {
        if !texture.handle.is_null() {
            Some(texture.handle.cast())
        } else {
            None
        }
    }
    fn store_swapchain_images(&mut self, images: Vec<u64>, format: u32) {
        let images: Vec<vk::Image> = images.into_iter().map(vk::Image::from_raw).collect();
        let pool = unsafe {
            self.device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(self.queue_family_index),
                    None,
                )
                .unwrap()
        };
        let bufs = unsafe {
            self.device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        // We have to copy 2 eyes per swapchain image
                        .command_buffer_count(images.len() as u32 * 2),
                )
                .unwrap()
        };

        let overlay_fences = (0..images.len())
            .map(|_| unsafe {
                self.device
                    .create_fence(
                        &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                        None,
                    )
                    .unwrap()
            })
            .collect();
        let overlay_pending = vec![None; images.len()];
        if let Some(mut data) = self.real_data.replace(RealSessionData {
            images,
            format: vk::Format::from_raw(format as _),
            pool,
            bufs,
            overlay_pipeline: Default::default(),
            overlay_fences,
            overlay_pending,
        }) {
            data.release_overlay_resources(&self.device);
            unsafe {
                self.device.destroy_command_pool(data.pool, None);
            }
        }
    }

    fn swapchain_info_for_texture(
        &self,
        texture: *const vr::VRVulkanTextureData_t,
        bounds: vr::VRTextureBounds_t,
        color_space: vr::EColorSpace,
    ) -> xr::SwapchainCreateInfo<Self::Api> {
        let texture = unsafe { texture.as_ref() }.unwrap();
        let (extent, _) = texture_extent_from_bounds(texture, bounds);
        xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | xr::SwapchainUsageFlags::TRANSFER_DST,
            format: get_colorspace_corrected_format(
                vk::Format::from_raw(texture.m_nFormat as _),
                color_space,
            )
            .as_raw() as _,
            sample_count: texture.m_nSampleCount,
            width: extent.width,
            height: extent.height,
            face_count: 1,
            array_size: 2,
            mip_count: 1,
        }
    }

    fn copy_texture_to_swapchain(
        &self,
        eye: vr::EVREye,
        texture: *const vr::VRVulkanTextureData_t,
        color_space: vr::EColorSpace,
        bounds: vr::VRTextureBounds_t,
        image_index: usize,
        submit_flags: vr::EVRSubmitFlags,
    ) -> xr::Extent2Di {
        let (texture, array_data) =
            if (submit_flags & vr::EVRSubmitFlags::VulkanTextureWithArrayData).0 > 0 {
                let data = unsafe { &*texture.cast::<vr::VRVulkanTextureArrayData_t>() };
                (&data._base, Some(data))
            } else {
                (unsafe { &*texture }, None)
            };

        let data = self.real_data.as_ref().unwrap();
        let swapchain_image = data.images[image_index];
        let buf = data.bufs[2 * image_index + eye as usize];

        let (extent, offset) = texture_extent_from_bounds(texture, bounds);
        log::trace!("{eye:?} extent: {extent:?} | bounds: {bounds:?}");

        self.record_commands(buf, || unsafe {
            // transition swapchain image to TRANSFER_DST
            let swapchain_res = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: eye as u32,
                layer_count: 1,
            };

            self.device.cmd_pipeline_barrier(
                buf,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier {
                    src_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    dst_access_mask: vk::AccessFlags::TRANSFER_READ,
                    old_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    new_layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    image: swapchain_image,
                    subresource_range: swapchain_res,
                    ..Default::default()
                }],
            );

            // transfer image
            let subresource = vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            };

            let game_image = vk::Image::from_raw(texture.m_nImage);
            let game_layer = array_data.map(|d| d.m_unArrayIndex).unwrap_or(0);

            let copy = vk::ImageResolve {
                src_subresource: vk::ImageSubresourceLayers {
                    base_array_layer: game_layer,
                    ..subresource
                },
                src_offset: offset,
                dst_subresource: vk::ImageSubresourceLayers {
                    base_array_layer: eye as u32,
                    ..subresource
                },
                dst_offset: vk::Offset3D::default(),
                extent,
            };

            let game_format = get_colorspace_corrected_format(
                vk::Format::from_raw(texture.m_nFormat as _),
                color_space,
            );
            if texture.m_nSampleCount > 1 {
                self.device.cmd_resolve_image(
                    buf,
                    game_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    swapchain_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[copy],
                );
            } else if data.format != game_format {
                let end_img_offset = vk::Offset3D {
                    x: extent.width as _,
                    y: extent.height as _,
                    z: 1,
                };
                self.device.cmd_blit_image(
                    buf,
                    game_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    swapchain_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::ImageBlit {
                        src_subresource: copy.src_subresource,
                        src_offsets: [copy.src_offset, end_img_offset],
                        dst_subresource: copy.dst_subresource,
                        dst_offsets: [copy.dst_offset, end_img_offset],
                    }],
                    vk::Filter::NEAREST,
                );
            } else {
                self.device.cmd_copy_image(
                    buf,
                    game_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    swapchain_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[
                        // SAFETY: ImageResolve and ImageCopy have the same fields and layout.
                        #[allow(unused_unsafe, clippy::missing_transmute_annotations)]
                        unsafe {
                            std::mem::transmute(copy)
                        },
                    ],
                );
            }

            // transition swapchain image back to OPTIMAL
            self.device.cmd_pipeline_barrier(
                buf,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier {
                    src_access_mask: vk::AccessFlags::TRANSFER_WRITE,
                    dst_access_mask: vk::AccessFlags::empty(),
                    old_layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    new_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    image: swapchain_image,
                    subresource_range: swapchain_res,
                    ..Default::default()
                }],
            );
        });

        xr::Extent2Di {
            width: extent.width as _,
            height: extent.height as _,
        }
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
            format: vk::Format::R8G8B8A8_SRGB.as_raw() as _,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 2,
            mip_count: 1,
        })
    }

    fn supports_stage_rendering(&self) -> bool {
        true
    }

    fn render_stage(
        &mut self,
        stage: &crate::stage::StageAsset,
        views: &[xr::View; 2],
        image_index: usize,
        extent: xr::Extent2Di,
    ) -> Result<(), String> {
        let data = self
            .real_data
            .as_ref()
            .ok_or("stage render before swapchain images were stored")?;
        let format = data.format;
        if self
            .stage
            .as_ref()
            .is_none_or(|r| r.stage_id != stage.id || r.target_format != format)
        {
            drop(self.stage.take());
            let ctx = StageDevice {
                instance: &self.instance,
                physical_device: self.physical_device,
                device: &self.device,
                queue: self.queue,
                queue_family_index: self.queue_family_index,
            };
            let renderer = StageRenderer::new(&ctx, stage, format)?;
            log::info!(
                "Vulkan stage renderer ready for {:?}: format={format:?}",
                stage.source_path
            );
            self.stage = Some(renderer);
        }
        let images = &self.real_data.as_ref().unwrap().images;
        self.stage
            .as_mut()
            .unwrap()
            .render(stage, images, image_index, views, extent)
    }

    fn clear_stage(&mut self) {
        drop(self.stage.take());
    }

    fn copy_overlay_to_swapchain(
        &mut self,
        texture: *const vr::VRVulkanTextureData_t,
        bounds: vr::VRTextureBounds_t,
        image_index: usize,
    ) -> xr::Extent2Di {
        let data = self.real_data.as_ref().unwrap();
        let buf = data.bufs[image_index];
        let texture = unsafe { texture.as_ref() }.unwrap();
        let (extent, offset) = texture_extent_from_bounds(texture, bounds);
        let rect = vk::Rect2D {
            offset: vk::Offset2D {
                x: offset.x,
                y: offset.y,
            },
            extent: vk::Extent2D {
                width: extent.width,
                height: extent.height,
            },
        };
        match &data.overlay_pipeline {
            Some(d) => assert_eq!(
                d.image_format, data.format,
                "Overlay image format unexpectedly changed"
            ),
            None => {
                let pipeline = PipelineData::new(
                    &self.device,
                    vk::Format::from_raw(texture.m_nFormat as _),
                    data.format,
                    texture.m_nSampleCount,
                    &data.images,
                );
                self.real_data.as_mut().unwrap().overlay_pipeline = Some(pipeline);
            }
        }

        // This image's previous copy may still be running: wait for it before reusing its
        // command buffer and descriptor set, then destroy the view and framebuffer it used.
        let fence = self.real_data.as_ref().unwrap().overlay_fences[image_index];
        unsafe {
            self.device
                .wait_for_fences(&[fence], true, u64::MAX)
                .unwrap();
            self.device.reset_fences(&[fence]).unwrap();
        }
        if let Some((fb, view)) =
            self.real_data.as_mut().unwrap().overlay_pending[image_index].take()
        {
            unsafe {
                self.device.destroy_framebuffer(fb, None);
                self.device.destroy_image_view(view, None);
            }
        }
        let data = self.real_data.as_ref().unwrap();
        let pipeline_data = data.overlay_pipeline.as_ref().unwrap();
        let set = pipeline_data.sets[image_index];

        let swapchain_view = pipeline_data.image_views[image_index];
        let game_view = unsafe {
            self.device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(vk::Image::from_raw(texture.m_nImage))
                        .format(vk::Format::from_raw(texture.m_nFormat as _))
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .components(vk::ComponentMapping::default())
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
                .unwrap()
        };
        let fb = unsafe {
            self.device
                .create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(pipeline_data.renderpass)
                        .attachments(&[game_view, swapchain_view])
                        .width(texture.m_nWidth)
                        .height(texture.m_nHeight)
                        .layers(1),
                    None,
                )
                .unwrap()
        };

        unsafe {
            self.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .dst_array_element(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&[vk::DescriptorImageInfo {
                        sampler: pipeline_data.sampler,
                        image_view: game_view,
                        image_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    }])],
                &[],
            )
        }

        self.record_commands_with_fence(buf, fence, || unsafe {
            self.device.cmd_bind_pipeline(
                buf,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline_data.pipeline,
            );
            self.device.cmd_set_viewport(
                buf,
                0,
                &[vk::Viewport {
                    width: extent.width as f32,
                    height: extent.height as f32,
                    x: 0.0,
                    y: 0.0,
                    min_depth: 0.0,
                    max_depth: 0.0,
                }],
            );
            self.device.cmd_set_scissor(buf, 0, &[rect]);
            self.device.cmd_bind_descriptor_sets(
                buf,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline_data.layout,
                0,
                &[set],
                &[],
            );
            let pc = [bounds.uMin, bounds.uMax, bounds.vMin, bounds.vMax];
            self.device.cmd_push_constants(
                buf,
                pipeline_data.layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                pc.align_to().1,
            );
            self.device.cmd_begin_render_pass(
                buf,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(pipeline_data.renderpass)
                    .framebuffer(fb)
                    .render_area(rect),
                vk::SubpassContents::INLINE,
            );
            self.device.cmd_draw(buf, 4, 1, 0, 0);

            self.device.cmd_end_render_pass(buf);
        });

        // The copy is in flight: keep what it uses until its fence signals.
        self.real_data.as_mut().unwrap().overlay_pending[image_index] = Some((fb, game_view));

        xr::Extent2Di {
            width: extent.width as _,
            height: extent.height as _,
        }
    }
}
impl VulkanData {
    pub fn record_commands(&self, buf: vk::CommandBuffer, cmds: impl FnOnce()) {
        self.record_commands_with_fence(buf, vk::Fence::null(), cmds)
    }

    /// Records and submits `buf`, signalling `fence` (if not null) when it completes.
    pub fn record_commands_with_fence(
        &self,
        buf: vk::CommandBuffer,
        fence: vk::Fence,
        cmds: impl FnOnce(),
    ) {
        unsafe {
            self.device
                .begin_command_buffer(
                    buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();
        }

        cmds();

        unsafe {
            self.device.end_command_buffer(buf).unwrap();

            self.device
                .queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&[buf])],
                    fence,
                )
                .unwrap();
        }
    }

    pub fn new(data: &vr::VRVulkanTextureData_t) -> Self {
        let entry = new_entry();
        let instance = unsafe {
            ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(data.m_pInstance as _),
            )
        };
        let device = unsafe {
            ash::Device::load(
                instance.fp_v1_0(),
                vk::Device::from_raw(data.m_pDevice as _),
            )
        };

        let physical_device = vk::PhysicalDevice::from_raw(data.m_pPhysicalDevice as _);
        let queue = vk::Queue::from_raw(data.m_pQueue as _);
        let families =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) };
        let queue_family_index = resolve_queue_family_index(
            &families, data.m_nQueueFamilyIndex, queue,
            |family, index| unsafe { device.get_device_queue(family, index) },
        ).unwrap_or_else(|| panic!(
            "Invalid Vulkan queue-family index {} ({} families); submitted queue cannot be identified safely",
            data.m_nQueueFamilyIndex, families.len()
        ));
        if queue_family_index != data.m_nQueueFamilyIndex {
            warn!(
                "Application supplied Vulkan queue-family index {}; recovered family {} by matching its sole queue",
                data.m_nQueueFamilyIndex, queue_family_index
            );
        }
        let mut backend = Self {
            _entry: entry,
            instance,
            physical_device,
            device,
            queue,
            queue_family_index,
            real_data: Default::default(),
            depth_images: Vec::new(),
            depth_pool: None,
            depth_bufs: Vec::new(),
            gpu_timing_requested: std::env::var("XRIZER_VULKAN_GPU_TIMING").as_deref() == Ok("1"),
            gpu_timing: None,
            stage: None,
        };
        if backend.gpu_timing_requested {
            backend.gpu_timing = unsafe {
                VulkanGpuTiming::new(
                    &backend.instance,
                    backend.physical_device,
                    &backend.device,
                    backend.queue,
                    backend.queue_family_index,
                )
            }
            .inspect_err(|error| warn!("Vulkan application GPU timing unavailable: {error}"))
            .ok();
        }
        backend
    }

    pub fn new_temporary(xr_instance: &xr::Instance, system_id: xr::SystemId) -> Self {
        let entry = new_entry();

        let inst_exts = xr_instance
            .vulkan_legacy_instance_extensions(system_id)
            .unwrap();
        let inst_exts: Vec<CString> = inst_exts
            .split_ascii_whitespace()
            .map(|ext| CString::new(ext).unwrap())
            .collect();
        #[cfg_attr(any(not(target_os = "macos"), test), allow(unused_mut))]
        let mut inst_exts = inst_exts;
        #[cfg_attr(any(not(target_os = "macos"), test), allow(unused_mut))]
        let mut inst_flags = vk::InstanceCreateFlags::empty();
        // The test entry is fakexr's, which has no loader to ask.
        #[cfg(all(target_os = "macos", not(test)))]
        portability::add_instance_enumeration(&entry, &mut inst_exts, &mut inst_flags);
        let inst_exts: Vec<*const c_char> = inst_exts.iter().map(|ext| ext.as_ptr()).collect();

        let instance = unsafe {
            entry
                .create_instance(
                    &vk::InstanceCreateInfo::default()
                        .flags(inst_flags)
                        .application_info(
                            &vk::ApplicationInfo::default()
                                .api_version(if cfg!(target_os = "macos") {
                                    vk::API_VERSION_1_2
                                } else {
                                    vk::API_VERSION_1_0
                                })
                                .application_name(c"XRizer temporary session"),
                        )
                        .enabled_extension_names(&inst_exts),
                    None,
                )
                .expect("Failed to create temporary Vulkan instance")
        };

        let physical_device = vk::PhysicalDevice::from_raw(unsafe {
            xr_instance
                .vulkan_graphics_device(system_id, instance.handle().as_raw() as _)
                .expect("Failed to get temporary Vulkan physical device") as _
        });
        let dev_exts = xr_instance
            .vulkan_legacy_device_extensions(system_id)
            .unwrap();
        let dev_exts: Vec<CString> = dev_exts
            .split_ascii_whitespace()
            .map(|ext| CString::new(ext).unwrap())
            .collect();
        #[cfg_attr(any(not(target_os = "macos"), test), allow(unused_mut))]
        let mut dev_exts = dev_exts;
        // The test entry is fakexr's, which has no loader to ask.
        #[cfg(all(target_os = "macos", not(test)))]
        portability::add_device_subset(&instance, physical_device, &mut dev_exts);
        #[cfg(all(target_os = "macos", not(test)))]
        let timeline_handoff = std::env::var("XRIZER_MACOS_TIMELINE_HANDOFF").as_deref() == Ok("1");
        #[cfg(any(not(target_os = "macos"), test))]
        let timeline_handoff = false;
        if timeline_handoff {
            let supported =
                unsafe { instance.enumerate_device_extension_properties(physical_device) }
                    .expect("Could not query timeline extension support");
            assert!(
                supported.iter().any(|ext| unsafe {
                    std::ffi::CStr::from_ptr(ext.extension_name.as_ptr())
                        == ash::khr::timeline_semaphore::NAME
                }),
                "Timeline handoff requires VK_KHR_timeline_semaphore"
            );
            if !dev_exts
                .iter()
                .any(|ext| ext.as_c_str() == ash::khr::timeline_semaphore::NAME)
            {
                dev_exts.push(ash::khr::timeline_semaphore::NAME.to_owned());
            }
        }
        let dev_exts: Vec<*const c_char> = dev_exts.iter().map(|ext| ext.as_ptr()).collect();

        // find whatever graphics queue family
        let queue_family_index =
            unsafe { instance.get_physical_device_queue_family_properties(physical_device) }
                .into_iter()
                .enumerate()
                .find_map(|(idx, family)| {
                    (family.queue_flags.contains(vk::QueueFlags::GRAPHICS)).then_some(idx)
                })
                .unwrap() as u32;

        // Legacy OpenXR must only be told timeline semaphores are enabled
        // after the explicit native profile enables them on this device too.
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        if timeline_handoff {
            let mut features = vk::PhysicalDeviceFeatures2::default().push_next(&mut timeline);
            unsafe { instance.get_physical_device_features2(physical_device, &mut features) };
            assert_eq!(
                timeline.timeline_semaphore,
                vk::TRUE,
                "Timeline handoff requires supported timeline semaphores"
            );
            log::info!(
                "Vulkan temporary device: supported timelineSemaphore enabled for explicit handoff profile"
            );
        }
        let mut device_info = vk::DeviceCreateInfo::default();
        if timeline_handoff {
            device_info = device_info.push_next(&mut timeline);
        }
        let device = unsafe {
            instance
                .create_device(
                    physical_device,
                    &device_info
                        .queue_create_infos(std::slice::from_ref(
                            &vk::DeviceQueueCreateInfo::default()
                                .queue_family_index(queue_family_index)
                                .queue_priorities(&[1.0]),
                        ))
                        .enabled_extension_names(&dev_exts),
                    None,
                )
                .expect("Could not create temporary vulkan device")
        };

        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };

        Self {
            _entry: entry,
            instance,
            physical_device,
            device,
            queue,
            queue_family_index,
            real_data: Default::default(),
            depth_images: Vec::new(),
            depth_pool: None,
            depth_bufs: Vec::new(),
            gpu_timing_requested: std::env::var("XRIZER_VULKAN_GPU_TIMING").as_deref() == Ok("1"),
            gpu_timing: None,
            stage: None,
        }
    }
}

struct PipelineData {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    renderpass: vk::RenderPass,
    image_views: Vec<vk::ImageView>,
    image_format: vk::Format,
    pool: vk::DescriptorPool,
    /// One per swapchain image, so a copy still in flight keeps its own descriptor.
    sets: Vec<vk::DescriptorSet>,
    sampler: vk::Sampler,
}

impl PipelineData {
    fn new(
        device: &ash::Device,
        source_format: vk::Format,
        target_format: vk::Format,
        sample_count: u32,
        images: &[vk::Image],
    ) -> Self {
        let samples = match sample_count {
            1 => vk::SampleCountFlags::TYPE_1,
            2 => vk::SampleCountFlags::TYPE_2,
            4 => vk::SampleCountFlags::TYPE_4,
            8 => vk::SampleCountFlags::TYPE_8,
            16 => vk::SampleCountFlags::TYPE_16,
            32 => vk::SampleCountFlags::TYPE_32,
            64 => vk::SampleCountFlags::TYPE_64,
            other => {
                warn!("unexpected sample count {other} for pipeline - using 1");
                vk::SampleCountFlags::TYPE_1
            }
        };
        let attachments = [
            // game image
            vk::AttachmentDescription {
                format: source_format,
                samples,
                load_op: vk::AttachmentLoadOp::LOAD,
                store_op: vk::AttachmentStoreOp::DONT_CARE,
                initial_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                final_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                ..Default::default()
            },
            // swapchain image
            vk::AttachmentDescription {
                format: target_format,
                samples,
                load_op: vk::AttachmentLoadOp::DONT_CARE,
                store_op: vk::AttachmentStoreOp::STORE,
                initial_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                final_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                ..Default::default()
            },
        ];

        let subpass = vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .input_attachments(&[vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }])
            .color_attachments(&[vk::AttachmentReference {
                attachment: 1,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            }]);
        let info = vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(std::slice::from_ref(&subpass));

        log::info!(
            "Vulkan overlay pipeline: source={source_format:?}, target={target_format:?}, samples={sample_count}"
        );
        let renderpass = unsafe { device.create_render_pass(&info, None).unwrap() };

        let load_module = |stage, bytes| {
            struct ShaderModule<'a>(&'a ash::Device, vk::ShaderModule);
            impl Drop for ShaderModule<'_> {
                fn drop(&mut self) {
                    unsafe {
                        self.0.destroy_shader_module(self.1, None);
                    }
                }
            }

            let module = unsafe {
                device
                    .create_shader_module(
                        &vk::ShaderModuleCreateInfo::default()
                            .code(&ash::util::read_spv(&mut std::io::Cursor::new(bytes)).unwrap()),
                        None,
                    )
                    .unwrap()
            };

            (
                ShaderModule(device, module),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(stage)
                    .module(module)
                    .name(c"main"),
            )
        };

        let (_vert_module, vert_stage) = load_module(
            vk::ShaderStageFlags::VERTEX,
            &include_bytes!(concat!(env!("OUT_DIR"), "/vert_overlay.spv"))[..],
        );
        let (_frag_module, frag_stage) = load_module(
            vk::ShaderStageFlags::FRAGMENT,
            &include_bytes!(concat!(env!("OUT_DIR"), "/frag_overlay.spv"))[..],
        );

        let binding = vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT);

        let set_layout = unsafe {
            device
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default()
                        .bindings(std::slice::from_ref(&binding)),
                    None,
                )
                .unwrap()
        };
        let pool = unsafe {
            device
                .create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(images.len() as u32)
                        .pool_sizes(&[vk::DescriptorPoolSize {
                            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                            descriptor_count: images.len() as u32,
                        }]),
                    None,
                )
                .unwrap()
        };
        let set_layouts = vec![set_layout; images.len()];
        let sets = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(pool)
                        .set_layouts(&set_layouts),
                )
                .unwrap()
        };

        let texture_coordinates_pc = vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::VERTEX,
            offset: 0,
            size: std::mem::size_of::<[f32; 4]>() as u32,
        };
        let pipeline_layout = unsafe {
            device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(std::slice::from_ref(&set_layout))
                        .push_constant_ranges(&[texture_coordinates_pc]),
                    None,
                )
                .unwrap()
        };

        let stages = [vert_stage, frag_stage];
        let input_state = Default::default();
        let assembly_state = vk::PipelineInputAssemblyStateCreateInfo {
            topology: vk::PrimitiveTopology::TRIANGLE_STRIP,
            ..Default::default()
        };
        let tess_state = Default::default();
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rast_state = vk::PipelineRasterizationStateCreateInfo::default()
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0)
            .depth_bias_enable(false);
        // Ash defaults this required bitmask to zero, which is not a sample count.
        // Match the attachments in the render pass above.
        let multi_state =
            vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
        let depth_state = vk::PipelineDepthStencilStateCreateInfo::default();
        let blend = vk::PipelineColorBlendAttachmentState {
            blend_enable: vk::FALSE,
            color_write_mask: vk::ColorComponentFlags::RGBA,
            ..Default::default()
        };
        let blend_state = vk::PipelineColorBlendStateCreateInfo::default()
            .attachments(std::slice::from_ref(&blend));
        let d_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&d_states);

        let pipeline_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&input_state)
            .input_assembly_state(&assembly_state)
            .tessellation_state(&tess_state)
            .viewport_state(&viewport_state)
            .rasterization_state(&rast_state)
            .multisample_state(&multi_state)
            .depth_stencil_state(&depth_state)
            .color_blend_state(&blend_state)
            .dynamic_state(&dynamic)
            .render_pass(renderpass)
            .subpass(0)
            .layout(pipeline_layout)
            .base_pipeline_handle(vk::Pipeline::null())
            .base_pipeline_index(-1);

        let pipeline = unsafe {
            device
                .create_graphics_pipelines(
                    vk::PipelineCache::null(),
                    std::slice::from_ref(&pipeline_info),
                    None,
                )
                .unwrap()[0]
        };

        let image_views = images
            .iter()
            .copied()
            .map(|img| unsafe {
                device
                    .create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(img)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(target_format)
                            .components(vk::ComponentMapping::default())
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }),
                        None,
                    )
                    .unwrap()
            })
            .collect();

        let sampler = unsafe {
            device
                .create_sampler(&vk::SamplerCreateInfo::default(), None)
                .unwrap()
        };

        Self {
            pipeline,
            layout: pipeline_layout,
            renderpass,
            image_views,
            image_format: target_format,
            pool,
            sets,
            sampler,
        }
    }
}

#[inline]
fn get_colorspace_corrected_format(format: vk::Format, color_space: vr::EColorSpace) -> vk::Format {
    static UNSUPPORTED: LazyLock<Mutex<HashSet<vk::Format>>> = LazyLock::new(Mutex::default);
    // https://github.com/ValveSoftware/openvr/wiki/Vulkan#image-formats
    match color_space {
        vr::EColorSpace::Auto | vr::EColorSpace::Gamma => match format {
            vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => vk::Format::R8G8B8A8_SRGB,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => vk::Format::B8G8R8A8_SRGB,
            vk::Format::BC3_SRGB_BLOCK => format,
            _ => {
                if UNSUPPORTED.lock().unwrap().insert(format) {
                    warn!("Unhandled texture format: {format:?}");
                }
                format
            }
        },
        vr::EColorSpace::Linear => todo!("Linear colorspace not implemented yet"),
    }
}

fn texture_extent_from_bounds(
    texture: &vr::VRVulkanTextureData_t,
    bounds: vr::VRTextureBounds_t,
) -> (vk::Extent3D, vk::Offset3D) {
    let width_min = bounds.uMin * texture.m_nWidth as f32;
    let width_max = bounds.uMax * texture.m_nWidth as f32;
    let height_min = bounds.vMin * texture.m_nHeight as f32;
    let height_max = bounds.vMax * texture.m_nHeight as f32;

    (
        vk::Extent3D {
            width: (width_max - width_min).abs() as u32,
            height: (height_max - height_min).abs() as u32,
            depth: 1,
        },
        vk::Offset3D {
            x: width_min.min(width_max) as i32,
            y: height_min.min(height_max) as i32,
            z: 0,
        },
    )
}

fn new_entry() -> ash::Entry {
    #[cfg(all(not(test), not(target_os = "macos")))]
    unsafe {
        ash::Entry::load().unwrap()
    }

    #[cfg(all(not(test), target_os = "macos"))]
    {
        portability::load_entry()
    }

    #[cfg(test)]
    unsafe {
        ash::Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr: fakexr::vulkan::get_instance_proc_addr,
        })
    }
}

/// Vulkan on macOS runs on MoltenVK, a "portability" implementation: the loader only lists it when
/// the instance asks for VK_KHR_portability_enumeration, and a device that offers
/// VK_KHR_portability_subset must have it enabled. Apps that hand xrizer their own instance and
/// device have done this themselves; this is for the temporary session xrizer makes itself.
#[cfg(target_os = "macos")]
pub(super) mod portability {
    use ash::vk;
    use log::{info, warn};
    use std::ffi::{CStr, CString};

    const ENUMERATION: &CStr = c"VK_KHR_portability_enumeration";
    const SUBSET: &CStr = c"VK_KHR_portability_subset";

    fn push_unique(exts: &mut Vec<CString>, ext: &CStr) {
        if !exts.iter().any(|e| e.as_c_str() == ext) {
            exts.push(ext.to_owned());
        }
    }

    pub fn add_instance_enumeration(
        entry: &ash::Entry,
        exts: &mut Vec<CString>,
        flags: &mut vk::InstanceCreateFlags,
    ) {
        let available = unsafe { entry.enumerate_instance_extension_properties(None) }
            .unwrap_or_default()
            .iter()
            .any(|p| p.extension_name_as_c_str() == Ok(ENUMERATION));
        // Without a loader (MoltenVK loaded directly) the extension is not listed and not needed.
        if available {
            push_unique(exts, ENUMERATION);
            *flags |= vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;
        }
    }

    pub fn add_device_subset(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
        exts: &mut Vec<CString>,
    ) {
        let offered = unsafe { instance.enumerate_device_extension_properties(physical_device) }
            .unwrap_or_default()
            .iter()
            .any(|p| p.extension_name_as_c_str() == Ok(SUBSET));
        if offered {
            push_unique(exts, SUBSET);
        }
    }

    /// The game's own Vulkan, when the process has one: xrizer then drives the game's instance and
    /// device with the same library that made them (the Vulkan loader, or MoltenVK linked directly).
    /// Otherwise the loader is searched for, since it is not on the default library search path on
    /// macOS (Homebrew and the LunarG SDK install it elsewhere). XRIZER_VULKAN_LIBRARY names one.
    #[cfg_attr(test, allow(dead_code))]
    pub fn load_entry() -> ash::Entry {
        // An explicit selection is a contract, never a hint followed by fallback.
        // Reject a second dispatcher before passing any application handles to it.
        if let Some(path) = std::env::var_os("XRIZER_VULKAN_LIBRARY") {
            let entry = unsafe { ash::Entry::load_from(&path) }
                .unwrap_or_else(|e| panic!("Cannot load XRIZER_VULKAN_LIBRARY={path:?}: {e}"));
            let symbol =
                unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"vkGetInstanceProcAddr".as_ptr()) };
            let selected =
                entry.static_fn().get_instance_proc_addr as *const () as *mut libc::c_void;
            assert!(
                symbol.is_null() || symbol == selected,
                "XRIZER_VULKAN_LIBRARY disagrees with the process Vulkan dispatcher; use one loader for the app and xrizer"
            );
            info!("Vulkan: explicitly loaded {path:?}, vkGetInstanceProcAddr={selected:p}");
            return entry;
        }
        {
            let symbol =
                unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"vkGetInstanceProcAddr".as_ptr()) };
            if !symbol.is_null() {
                info!("Vulkan: using the vkGetInstanceProcAddr already loaded in this process");
                return unsafe {
                    ash::Entry::from_static_fn(ash::StaticFn {
                        get_instance_proc_addr: std::mem::transmute::<
                            *mut libc::c_void,
                            vk::PFN_vkGetInstanceProcAddr,
                        >(symbol),
                    })
                };
            }
        }
        let candidates: Vec<String> = std::env::var("XRIZER_VULKAN_LIBRARY")
            .ok()
            .into_iter()
            .chain(
                [
                    "libvulkan.dylib",
                    "libvulkan.1.dylib",
                    "/opt/homebrew/lib/libvulkan.1.dylib",
                    "/usr/local/lib/libvulkan.1.dylib",
                    "libMoltenVK.dylib",
                    "/opt/homebrew/lib/libMoltenVK.dylib",
                ]
                .map(String::from),
            )
            .collect();
        for path in &candidates {
            match unsafe { ash::Entry::load_from(path) } {
                Ok(entry) => {
                    info!("Vulkan: loaded {path}");
                    return entry;
                }
                Err(e) => warn!("Vulkan: could not load {path}: {e}"),
            }
        }
        panic!("No Vulkan library found (tried {candidates:?}); set XRIZER_VULKAN_LIBRARY")
    }
}

#[cfg(all(test, target_os = "macos"))]
mod native_overlay_pipeline_tests {
    use super::*;

    /// Exercises the real private pipeline builder, not fakexr's Vulkan table.
    /// No OpenXR instance, compositor, game or headset is created.
    #[test]
    #[ignore = "requires an explicit native Vulkan ICD and Metal access"]
    fn native_overlay_pipeline() {
        let entry = portability::load_entry();
        let mut extensions = Vec::new();
        let mut flags = vk::InstanceCreateFlags::empty();
        portability::add_instance_enumeration(&entry, &mut extensions, &mut flags);
        let extension_ptrs: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
        let instance = unsafe {
            entry
                .create_instance(
                    &vk::InstanceCreateInfo::default()
                        .flags(flags)
                        .application_info(
                            &vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2),
                        )
                        .enabled_extension_names(&extension_ptrs),
                    None,
                )
                .unwrap()
        };
        let physical = unsafe { instance.enumerate_physical_devices().unwrap()[0] };
        let props = unsafe { instance.get_physical_device_properties(physical) };
        eprintln!(
            "native overlay device: {:?}, driverVersion={}",
            unsafe { std::ffi::CStr::from_ptr(props.device_name.as_ptr()) },
            props.driver_version
        );
        let family = unsafe { instance.get_physical_device_queue_family_properties(physical) }
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .unwrap() as u32;
        let mut extensions = Vec::new();
        portability::add_device_subset(&instance, physical, &mut extensions);
        let extension_ptrs: Vec<_> = extensions.iter().map(|name| name.as_ptr()).collect();
        let device = unsafe {
            instance
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&[vk::DeviceQueueCreateInfo::default()
                            .queue_family_index(family)
                            .queue_priorities(&[1.0])])
                        .enabled_extension_names(&extension_ptrs),
                    None,
                )
                .unwrap()
        };
        for (source, target) in [
            (vk::Format::R8G8B8A8_UNORM, vk::Format::R8G8B8A8_SRGB),
            (vk::Format::B8G8R8A8_UNORM, vk::Format::B8G8R8A8_SRGB),
        ] {
            let pipeline = PipelineData::new(&device, source, target, 1, &[]);
            assert_ne!(pipeline.pipeline, vk::Pipeline::null());
            eprintln!("native overlay pipeline passed: {source:?} -> {target:?}, samples=1");
            unsafe {
                device.destroy_pipeline(pipeline.pipeline, None);
                device.destroy_pipeline_layout(pipeline.layout, None);
                device.destroy_render_pass(pipeline.renderpass, None);
                device.destroy_descriptor_pool(pipeline.pool, None);
                device.destroy_sampler(pipeline.sampler, None);
            }
        }
        unsafe {
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod queue_family_recovery_tests {
    use super::*;
    #[test]
    fn recover_only_an_unambiguous_matching_queue() {
        let family = vk::QueueFamilyProperties {
            queue_flags: vk::QueueFlags::GRAPHICS,
            queue_count: 1,
            ..Default::default()
        };
        let queue = vk::Queue::from_raw(7);
        assert_eq!(
            resolve_queue_family_index(&[family], u32::MAX, queue, |f, i| {
                assert_eq!((f, i), (0, 0));
                queue
            }),
            Some(0)
        );
        assert_eq!(
            resolve_queue_family_index(&[family], u32::MAX, queue, |_, _| vk::Queue::from_raw(8)),
            None
        );
        assert_eq!(
            resolve_queue_family_index(&[family, family], u32::MAX, queue, |_, _| panic!(
                "must not probe uncreated queues"
            )),
            None
        );
        let multiple = vk::QueueFamilyProperties {
            queue_count: 2,
            ..family
        };
        assert_eq!(
            resolve_queue_family_index(&[multiple], u32::MAX, queue, |_, _| panic!(
                "must not probe uncreated queues"
            )),
            None
        );
        assert_eq!(
            resolve_queue_family_index(&[family], 0, queue, |_, _| panic!(
                "valid hint needs no recovery"
            )),
            Some(0)
        );
    }
}
