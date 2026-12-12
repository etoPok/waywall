use ffmpeg_sys_next::{
    _bindgen_ty_3::AV_HWFRAME_MAP_READ, AVDRMFrameDescriptor, AVFrame, AVPixelFormat,
    av_frame_alloc, av_frame_free, av_frame_move_ref, av_frame_ref, av_frame_unref, av_hwframe_map,
};
use wayland_client::{QueueHandle, protocol::wl_buffer::WlBuffer};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::Flags, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

pub struct WlBufferState {
    id: usize,
    wl_buffer: WlBuffer,
    frame: *mut AVFrame,
    desc: *mut AVFrame,
    dst_width: i32,
    dst_height: i32,
    in_use: bool,
}

impl WlBufferState {
    pub fn new(id: usize, wl_buffer: WlBuffer) -> anyhow::Result<Self> {
        let desc = unsafe { av_frame_alloc() };
        if desc.is_null() {
            anyhow::bail!("av_frame_alloc failed");
        }

        let frame = unsafe { av_frame_alloc() };
        if frame.is_null() {
            anyhow::bail!("av_frame_alloc failed");
        }

        Ok(Self {
            id,
            wl_buffer,
            frame,
            desc,
            dst_width: 0,
            dst_height: 0,
            in_use: false,
        })
    }

    pub fn id(&self) -> usize {
        self.id
    }

    pub fn wl_buffer(&self) -> &WlBuffer {
        &self.wl_buffer
    }

    pub fn dst_width(&self) -> i32 {
        self.dst_width
    }

    pub fn dst_height(&self) -> i32 {
        self.dst_height
    }

    pub fn in_use(&self) -> bool {
        self.in_use
    }
}

impl Drop for WlBufferState {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.desc);
            av_frame_free(&mut self.frame);
        }
        if self.in_use {
            self.wl_buffer.destroy();
        }
    }
}

pub struct WlBufferManager {
    qh: QueueHandle<crate::app::state::App>,
    dmabuf: ZwpLinuxDmabufV1,
    desc: *mut AVFrame,
    used_wbs: usize,
    max_wbs_count: usize,
    wbs: Vec<Option<WlBufferState>>,
}

impl WlBufferManager {
    pub fn new(
        qh: QueueHandle<crate::app::state::App>,
        dmabuf: ZwpLinuxDmabufV1,
        max_wbs_count: usize,
    ) -> Self {
        {
            let mut buffers = Vec::with_capacity(max_wbs_count);
            buffers.push(None);
            Self {
                qh,
                dmabuf,
                desc: std::ptr::null_mut(),
                used_wbs: 0,
                max_wbs_count,
                wbs: buffers,
            }
        }
    }

    pub fn used_wbs(&self) -> usize {
        self.used_wbs
    }

    pub fn max_wbs_count(&self) -> usize {
        self.max_wbs_count
    }

    pub fn wbs(&self) -> &[Option<WlBufferState>] {
        self.wbs.as_slice()
    }

    /// Raise the maximum number of `WlBufferState`s that may be used.
    ///
    /// The new maximum is applied only when it is greater than the current
    /// number of slots in `wbs`; otherwise the call is ignored. Callers raise
    /// the cap in steps as new `VaapiScaleFilterGraph`s are created.
    ///
    /// # Note
    ///
    /// Slots are appended lazily and are never removed from `wbs`, so the
    /// vector keeps its length for the rest of the program's lifetime. If all
    /// available slots are used, `wbs.len()` stays at the largest maximum ever
    /// applied, even after the corresponding graphs are removed. Lowering the
    /// maximum cannot shrink the vector, so this method is only called to
    /// increase it.
    pub fn set_max_wbs_count(&mut self, new_max: usize) {
        if new_max <= self.wbs.len() {
            return;
        }

        self.max_wbs_count = new_max;
    }

    fn try_get_next_buffer_idx(&self) -> Option<usize> {
        if self.used_wbs < self.max_wbs_count && self.wbs.len() == self.used_wbs {
            return Some(self.wbs.len());
        }
        None
    }

    pub fn get_unused_wbs_idx(&self) -> Option<usize> {
        if let Some(idx) = self.try_get_next_buffer_idx() {
            return Some(idx);
        }

        self.wbs
            .iter()
            .position(|wbs| wbs.as_ref().is_none_or(|wbs| !wbs.in_use))
    }

    pub fn release_wbs(&mut self, wbs_id: usize) {
        if let Some(slot) = self.wbs.get_mut(wbs_id)
            && let Some(wbs) = slot
        {
            unsafe {
                // release immediately and prevent the VaapiScaleFilterGraph pool from running out of surfaces
                av_frame_unref(wbs.frame);
                av_frame_unref(wbs.desc);
            };
            wbs.wl_buffer.destroy();
            wbs.in_use = false;
            self.used_wbs -= 1;
        }
    }

    /// Creates the `wl_buffer` in the slot `wbs_idx` from `frame`, leaving the slot
    /// as the owner of a reference to the content and of the associated DRM PRIME
    /// mapping.
    ///
    /// # Safety
    ///
    /// - `frame` must point to an `AVFrame` obtained from `av_frame_alloc()`, correctly
    ///   aligned and dereferenceable for `size_of::<AVFrame>()` bytes. It must remain
    ///   alive and intact from entry until return. `width`, `height` and `format` are
    ///   read, and in addition `av_hwframe_map()` and `av_frame_ref()` traverse
    ///   `hw_frames_ctx`, `buf[]`, `extended_buf`, the side data and the `metadata`
    ///   dictionary: all of those fields must be consistent. It must have a non-null
    ///   and valid `hw_frames_ctx` (a VAAPI surface exportable to DRM PRIME).
    ///
    ///   No concurrent access. No other thread —nor a reentrancy from a Wayland
    ///   callback dispatched on the same thread— may write to that struct during the
    ///   call (`av_frame_unref`, `av_frame_move_ref`, `av_frame_free`, or FFmpeg
    ///   filling it via `av_buffersink_get_frame`). The refcounts of `AVBufferRef` are
    ///   atomic; the `AVFrame` struct is not.
    ///
    /// # Errors
    ///
    /// `frame` is null; `wbs_idx` out of range; the slot is `in_use` (the compositor
    /// has not yet sent `wl_buffer.release`);
    /// empty DRM descriptor or with `object_index` out of range; failure of
    /// `av_hwframe_map()` or `av_frame_ref()`.
    pub unsafe fn use_wl_buffer(
        &mut self,
        wbs_idx: usize,
        frame: *const AVFrame,
    ) -> anyhow::Result<&WlBufferState> {
        if frame.is_null() {
            anyhow::bail!("frame is null");
        }

        match self.wbs.get(wbs_idx) {
            Some(Some(wbs)) => {
                if wbs.in_use {
                    anyhow::bail!("WlBufferState in use");
                }
            }
            Some(None) => {}
            None => {
                if self.try_get_next_buffer_idx() != Some(wbs_idx) {
                    anyhow::bail!("wlBufferState not found");
                }
                self.wbs.push(None);
            }
        }
        let wbs_slot = &mut self.wbs[wbs_idx];

        let desc = unsafe { *map_drm(&mut self.desc, frame)? };
        let params = self.dmabuf.create_params(&self.qh, ());
        let mut plane_idx_g = 0u32;

        for layer_idx in 0..desc.nb_layers {
            let layer = &desc.layers[layer_idx as usize];
            for plane_idx in 0..layer.nb_planes {
                let plane = &layer.planes[plane_idx as usize];
                let obj_idx = plane.object_index as usize;
                if obj_idx >= desc.nb_objects as usize {
                    anyhow::bail!("plane object_index out of range");
                }
                let obj = &desc.objects[obj_idx];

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

        let (w, h) = unsafe { ((*frame).width, (*frame).height) };
        let wl_buffer = params.create_immed(
            w,
            h,
            desc.layers[0].format,
            Flags::empty(),
            &self.qh,
            wbs_idx,
        );
        params.destroy();

        let wbs = if let Some(wbs) = wbs_slot {
            wbs.wl_buffer = wl_buffer;
            wbs
        } else {
            match WlBufferState::new(wbs_idx, wl_buffer.clone()) {
                Ok(wbs) => {
                    let _ = wbs_slot.insert(wbs);
                    wbs_slot.as_mut().unwrap()
                }
                Err(e) => {
                    wl_buffer.destroy();
                    anyhow::bail!("{e:#}")
                }
            }
        };
        wbs.dst_width = w;
        wbs.dst_height = h;

        unsafe {
            av_frame_move_ref(wbs.desc, self.desc);

            if av_frame_ref(wbs.frame, frame) < 0 {
                av_frame_unref(wbs.frame);
                wbs.wl_buffer.destroy();
                *wbs_slot = None;
                anyhow::bail!("av_frame_ref failed");
            }
        }

        wbs.in_use = true;
        self.used_wbs += 1;

        Ok(wbs_slot.as_ref().unwrap())
    }
}

impl Drop for WlBufferManager {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.desc);
        }
    }
}

/// Maps `src` to DRM_PRIME into `*dst`.
///
/// # Safety
/// - `src` must be a valid `AVFrame` with `hw_frames_ctx`.
/// - `*dst` must be `null` or an `AVFrame` allocated with `av_frame_alloc`.
/// - The returned descriptor is valid until `*dst` is unreffed.
fn map_drm(
    dst: *mut *mut AVFrame,
    src: *const AVFrame,
) -> anyhow::Result<*const AVDRMFrameDescriptor> {
    unsafe {
        if (*dst).is_null() {
            *dst = av_frame_alloc();
            if (*dst).is_null() {
                anyhow::bail!("av_frame_alloc failed for DRM mapping");
            }
        }
        av_frame_unref(*dst);

        (**dst).format = AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
        let map_ret = av_hwframe_map(*dst, src, AV_HWFRAME_MAP_READ as i32);

        if map_ret < 0 {
            av_frame_unref(*dst);
            anyhow::bail!("av_hwframe_map to DRM_PRIME failed: {}", map_ret);
        }

        let desc = (**dst).data[0] as *mut AVDRMFrameDescriptor;
        if desc.is_null() {
            av_frame_unref(*dst);
            anyhow::bail!("AVDRMFrameDescriptor is null after map");
        }

        Ok(desc)
    }
}
