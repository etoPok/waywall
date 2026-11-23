use ffmpeg_sys_next::{
    _bindgen_ty_3::AV_HWFRAME_MAP_READ, AVDRMFrameDescriptor, AVFrame, AVPixelFormat,
    av_frame_alloc, av_frame_free, av_frame_unref, av_hwframe_map,
};
use wayland_client::{QueueHandle, protocol::wl_buffer::WlBuffer};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use crate::render::drm::converter::VaapiConverter;

impl Default for WlBufferState {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WlBufferState {
    pub wl_buffer: Option<WlBuffer>,
    pub bgra_frame: *mut AVFrame,
    pub drm_frame: *mut AVFrame,
    pub params: Option<ZwpLinuxBufferParamsV1>,
    pub in_use: bool,
}

impl WlBufferState {
    pub fn new() -> Self {
        Self {
            wl_buffer: None,
            bgra_frame: std::ptr::null_mut(),
            drm_frame: std::ptr::null_mut(),
            params: None,
            in_use: false,
        }
    }
}

impl Drop for WlBufferState {
    fn drop(&mut self) {
        if let Some(wl_buffer) = self.wl_buffer.take() {
            wl_buffer.destroy();
        }
        if !self.drm_frame.is_null() {
            unsafe {
                av_frame_free(&mut self.drm_frame);
            }
        }
        if !self.bgra_frame.is_null() {
            unsafe {
                av_frame_free(&mut self.bgra_frame);
            }
        }
        if let Some(p) = &mut self.params {
            p.destroy();
        }
    }
}

pub struct WlBufferManager {
    qh: QueueHandle<crate::app::state::App>,
    dmabuf: ZwpLinuxDmabufV1,
    converter: VaapiConverter,
    pub buffers: [Option<WlBufferState>; 3],
}

impl WlBufferManager {
    pub fn new(
        qh: QueueHandle<crate::app::state::App>,
        dmabuf: ZwpLinuxDmabufV1,
        converter: VaapiConverter,
    ) -> Self {
        Self {
            qh,
            dmabuf,
            converter,
            buffers: std::array::from_fn(|_| None),
        }
    }

    pub fn get_wl_buffer(
        &mut self,
        vaapi_frame: &mut AVFrame,
    ) -> anyhow::Result<Option<(&WlBufferState, i32, i32)>> {
        let Some(wl_buffer_state) = self
            .buffers
            .iter_mut()
            .find(|s| s.as_ref().is_some_and(|wbs| !wbs.in_use) || s.is_none())
        else {
            return Ok(None);
        };

        if wl_buffer_state.is_some() {
            let wbs = wl_buffer_state.as_mut().unwrap();

            unsafe {
                if !wbs.bgra_frame.is_null() {
                    av_frame_unref(wbs.bgra_frame);
                }
                if !wbs.drm_frame.is_null() {
                    av_frame_unref(wbs.drm_frame);
                }
            }

            if let Some(old_buf) = wbs.wl_buffer.take() {
                old_buf.destroy();
            }
            if let Some(old_params) = wbs.params.take() {
                old_params.destroy();
            }
        } else {
            wl_buffer_state.replace(WlBufferState::new());
        }

        let wbs = wl_buffer_state.as_mut().unwrap();
        unsafe {
            self.converter
                .convert(vaapi_frame as *mut AVFrame, &mut wbs.bgra_frame)
        }?;

        let drm_frame_descriptor = unsafe { *map_drm(&mut wbs.drm_frame, wbs.bgra_frame)? };
        let params = self.dmabuf.create_params(&self.qh, ());
        let mut plane_idx_g = 0u32;

        for layer_idx in 0..drm_frame_descriptor.nb_layers {
            let layer = &drm_frame_descriptor.layers[layer_idx as usize];
            for plane_idx in 0..layer.nb_planes {
                let plane = &layer.planes[plane_idx as usize];
                let obj_idx = plane.object_index as usize;
                if obj_idx >= drm_frame_descriptor.nb_objects as usize {
                    anyhow::bail!("plane object_index out of range");
                }
                let obj = &drm_frame_descriptor.objects[obj_idx];

                tracing::debug!(
                    "drm_frame_descriptor: fd={}, nb_planes={}, object[{}], obj_size={}, modifier={:#x}, plane[{}], plane_offset={}, plane_pitch={}",
                    obj.fd,
                    layer.nb_planes,
                    obj_idx,
                    obj.size,
                    obj.format_modifier,
                    plane_idx,
                    plane.offset,
                    plane.pitch
                );

                let borrowed_fd = unsafe { std::os::unix::io::BorrowedFd::borrow_raw(obj.fd) };
                params.add(
                    borrowed_fd,
                    plane_idx_g,
                    plane.offset as u32,
                    plane.pitch as u32,
                    ((obj.format_modifier >> 32) & 0xFFFFFFFF) as u32,
                    (obj.format_modifier & 0xFFFFFFFF) as u32,
                );
                plane_idx_g += 1;
            }
        }

        let (width, height, format) = unsafe {
            (
                (*wbs.bgra_frame).width,
                (*wbs.bgra_frame).height,
                drm_frame_descriptor.layers[0].format,
            )
        };
        wbs.wl_buffer =
            Some(params.create_immed(width, height, format, Flags::empty(), &self.qh, ()));
        wbs.params = Some(params);
        wbs.in_use = true;

        Ok(Some((wl_buffer_state.as_ref().unwrap(), width, height)))
    }
}

/// Maps `src` to DRM_PRIME into `*dst`.
///
/// # Safety
/// - `src` must be a valid `AVFrame` with `hw_frames_ctx`.
/// - `*dst` must be `null` or an `AVFrame` allocated with `av_frame_alloc`.
/// - The returned descriptor is valid until `*dst` is unreffed.
fn map_drm(
    src: *mut *mut AVFrame,
    dst: *const AVFrame,
) -> anyhow::Result<*const AVDRMFrameDescriptor> {
    unsafe {
        if (*src).is_null() {
            *src = av_frame_alloc();
            if (*src).is_null() {
                anyhow::bail!("av_frame_alloc failed for DRM mapping");
            }
        }

        (**src).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
        let map_ret = av_hwframe_map(*src, dst, AV_HWFRAME_MAP_READ as i32);

        if map_ret < 0 {
            av_frame_free(src);
            anyhow::bail!("av_hwframe_map to DRM_PRIME failed: {}", map_ret);
        }

        let drm_frame_descriptor = (**src).data[0] as *mut AVDRMFrameDescriptor;
        if drm_frame_descriptor.is_null() {
            av_frame_free(src);
            anyhow::bail!("AVDRMFrameDescriptor is null after map");
        }

        Ok(drm_frame_descriptor)
    }
}
