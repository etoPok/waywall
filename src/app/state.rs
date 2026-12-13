use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use calloop::{LoopHandle, LoopSignal};
use wayland_backend::client::ObjectId;
use wayland_client::Proxy;
use wayland_client::protocol::{wl_output::WlOutput, wl_surface::WlSurface};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;

use crate::render::drm::frame::WlBufferManager;
use crate::render::drm::scale::ScalePolicy;
use crate::render::drm::vaapi_scale_filter_graph::VaapiScaleFilterGraph;
use crate::render::state::{GlContext, RenderState};
use crate::video::decoder::Decoder;
use crate::video::frame_queue::FrameQueue;
use crate::video::timing::Timing;
use crate::wayland::connection::WlConnection;

/// Buffers `WlOutput` events until `Done` copies them into an [`Output`].
///
/// The `WlOutput` is shared with `Output`, so its `Drop` releases it; without
/// an `Output`, the release must be done manually.
pub struct OutputState {
    pub wl_output: WlOutput,
    pub global_name: u32,
    pub name: Option<String>,
    pub pixel_size: Option<(u32, u32)>,
}

impl OutputState {
    pub fn new(wl_output: WlOutput, global_name: u32) -> Self {
        Self {
            wl_output,
            global_name,
            name: None,
            pixel_size: None,
        }
    }
}

pub struct Output {
    pub wl_output: WlOutput,
    pub global_name: u32,
    pub name: String,
    pub surface: Option<WlSurface>,
    pub layer_surface: Option<ZwlrLayerSurfaceV1>,
    pub viewport: Option<WpViewport>,
    pub layer_surface_configure: Option<(u32, u32)>,

    pub pixel_size: (u32, u32),

    pub dst_width: i32,
    pub dst_height: i32,

    pub occluded: bool,
}

impl Output {
    pub fn new(
        wl_output: WlOutput,
        global_name: u32,
        name: String,
        pixel_size: (u32, u32),
    ) -> Self {
        Self {
            wl_output,
            global_name,
            name,
            pixel_size,
            surface: None,
            layer_surface: None,
            viewport: None,
            layer_surface_configure: None,
            dst_width: 0,
            dst_height: 0,
            occluded: false,
        }
    }

    pub fn wl_surface(&self) -> *mut std::ffi::c_void {
        if let Some(surface) = self.surface.as_ref() {
            surface.id().as_ptr() as *mut std::ffi::c_void
        } else {
            std::ptr::null_mut()
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(ls) = self.layer_surface.take() {
            ls.destroy();
        }
        if let Some(s) = self.surface.take() {
            s.destroy();
        }
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        self.wl_output.release();
    }
}

fn mark_output_occluded(outputs: &mut [Output], output: &str, occluded: bool) -> bool {
    match outputs.iter_mut().find(|o| o.name == output) {
        Some(o) => {
            o.occluded = occluded;
            true
        }
        None => false,
    }
}

fn every_output_occluded(outputs: &[Output]) -> bool {
    !outputs.is_empty() && outputs.iter().all(|o| o.occluded)
}

pub struct OcclusionRuntime {
    /// Handle of the main event loop.
    pub loop_handle: LoopHandle<'static, App>,

    /// True while the render source is not registered in the event loop.
    pub render_source_removed: bool,
}

impl OcclusionRuntime {
    pub fn new(loop_handle: LoopHandle<'static, App>) -> Self {
        Self {
            loop_handle,
            render_source_removed: false,
        }
    }
}

pub struct App {
    pub wl_conn: WlConnection,

    pub output_states: Vec<OutputState>,
    pub outputs: Vec<Output>,
    pub main_loop_signal: Option<LoopSignal>,

    pub wl_buffer_manager: Option<WlBufferManager>,
    pub vaapi_scale_filter_graphs: HashMap<i64, VaapiScaleFilterGraph>,

    /// Present only when output occlusion detection is enabled.
    pub occlusion: Option<OcclusionRuntime>,

    /// runtime args
    pub use_hwdec: bool,
    pub scale_policy: ScalePolicy,
    requested_outputs: Vec<String>,

    pub render_states: HashMap<ObjectId, RenderState>,

    // Decoder + Frame Queue
    pub decoder: Decoder,
    pub frame_queue: Arc<FrameQueue>,

    // shaders + geometry + egl_ctx
    pub gl_ctx: Option<GlContext>,

    // Timing
    pub timing: Timing,
    pub last_pts: Option<i64>,

    // Stats
    pub committed_frames: u64,
    pub dropped_frames: u64,
    pub skipped_frames_unhandled_wl_callback: u64,
    pub frames_per_stats_sample: u64,

    pub error: Option<anyhow::Error>,
}

impl App {
    pub fn new(
        wl_conn: WlConnection,
        decoder: Decoder,
        timing: Timing,
        requested_outputs: &[String],
    ) -> Self {
        Self {
            wl_conn,
            decoder,
            timing,
            requested_outputs: requested_outputs.to_vec(),
            output_states: Vec::new(),
            outputs: Vec::new(),
            wl_buffer_manager: None,
            vaapi_scale_filter_graphs: HashMap::default(),
            main_loop_signal: None,
            occlusion: None,
            use_hwdec: false,
            scale_policy: ScalePolicy::Native,
            render_states: HashMap::default(),
            frame_queue: Arc::new(FrameQueue::new()),
            gl_ctx: None,
            last_pts: None,
            committed_frames: 0,
            dropped_frames: 0,
            skipped_frames_unhandled_wl_callback: 0,
            frames_per_stats_sample: 0,
            error: None,
        }
    }

    pub fn requested_outputs(&self) -> &[String] {
        self.requested_outputs.as_slice()
    }

    /// True when every bound output is occluded.
    pub fn all_outputs_occluded(&self) -> bool {
        every_output_occluded(&self.outputs)
    }

    /// Set the occlusion state of the bound output with the given compositor output name.
    ///
    /// Outputs that are not bound are ignored.
    pub fn set_output_occluded(&mut self, output: &str, occluded: bool) {
        mark_output_occluded(&mut self.outputs, output, occluded);
    }

    pub fn set_output_dst_size_and_create_graphs(
        &mut self,
        scale_policy: ScalePolicy,
    ) -> anyhow::Result<()> {
        let frame = self
            .frame_queue
            .try_get_read_slot()
            .context("Frame not available for set ScalePolicy")?;
        let (frame_width, frame_height) = unsafe { ((*frame).width, (*frame).height) };
        let hw_frames_ctx = match self.decoder.hw_frames_ctx() {
            Some(hwf) => hwf,
            None => anyhow::bail!("hw_frames_ctx not initialized"),
        };

        self.scale_policy = scale_policy;

        for output in self.outputs.iter_mut() {
            let f = crate::render::drm::scale::scale_factor(
                scale_policy,
                frame_width as f64,
                frame_height as f64,
                output.pixel_size.0 as f64,
                output.pixel_size.1 as f64,
            );
            let (dst_width, dst_height) =
                crate::render::drm::scale::scaled_dimensions(frame_width, frame_height, f);
            output.dst_width = dst_width;
            output.dst_height = dst_height;

            if let std::collections::hash_map::Entry::Vacant(entry) = self
                .vaapi_scale_filter_graphs
                .entry((output.dst_width * output.dst_height) as i64)
            {
                let graph = unsafe {
                    crate::render::drm::vaapi_scale_filter_graph::VaapiScaleFilterGraph::create(
                        hw_frames_ctx.as_ptr(),
                        frame,
                        self.decoder.time_base,
                        output.dst_width,
                        output.dst_height,
                        "bgr0",
                    )
                }
                .context("Failed to create VaapiScaleFilterGraph")?;

                tracing::info!(
                    "VaapiScaleFilterGraph created: dst_w={} dst_h={}",
                    output.dst_width,
                    output.dst_height
                );
                entry.insert(graph);

                let wl_buffer_manager = self.wl_buffer_manager.as_mut().unwrap();
                wl_buffer_manager.set_max_wbs_count(wl_buffer_manager.max_wbs_count() + 2);
            }
        }
        Ok(())
    }

    pub fn bind_all_global_list_wl_output(&mut self) {
        let registry = self.wl_conn.globals.registry();
        for global in self.wl_conn.globals.contents().clone_list() {
            if global.interface == "wl_output" {
                if global.version >= 4 {
                    let wl_output = registry
                        .bind::<wayland_client::protocol::wl_output::WlOutput, _, _>(
                            global.name,
                            global.version.min(
                                wayland_client::protocol::wl_output::WlOutput::interface().version,
                            ),
                            &self.wl_conn.qh,
                            (),
                        );
                    self.output_states
                        .push(crate::app::state::OutputState::new(wl_output, global.name));
                } else {
                    tracing::warn!(
                        "Ignoring wl_output {}: supports version {}, but >= 4 is required",
                        global.name,
                        global.version
                    );
                }
            }
        }
    }

    pub fn remove_graph_if_unused(&mut self, resolution: i64) {
        if !self.use_hwdec || self.wl_buffer_manager.is_none() {
            return;
        }

        if !self
            .outputs
            .iter()
            .any(|o| ((o.dst_width * o.dst_height) as i64) == resolution)
        {
            self.vaapi_scale_filter_graphs.remove(&resolution);
        }
    }

    /// Removes the `OutputState` and `Output` with the given global name.
    ///
    /// If no `Output` was ever created for the `WlOutput`, the proxy is released
    /// here; otherwise `Output::drop` performs the release (both handles share
    /// the same `ObjectId`). The associated `RenderState` is dropped before the
    /// `Output` so its EGL surface/window does not outlive the `wl_surface`.
    ///
    /// Returns the removed `Output`.
    pub fn remove_output(&mut self, global_name: u32) -> Option<Output> {
        let o_idx = self
            .outputs
            .iter()
            .position(|o| o.global_name == global_name);

        if let Some(os_idx) = self
            .output_states
            .iter()
            .position(|os| os.global_name == global_name)
        {
            // If no Output was ever created, release the WlOutput here.
            // Otherwise Output::drop owns the release (both handles share the ObjectId).
            if o_idx.is_none() {
                self.output_states[os_idx].wl_output.release();
                self.output_states.swap_remove(os_idx);
            } else {
                self.output_states.swap_remove(os_idx);
            }
        }

        let o_idx = o_idx?;
        let o = &self.outputs[o_idx];
        // With hwdec=no, removing it drops the EGL surface/window before Output::drop
        // destroys the wl_surface they were created from, and stops frame callbacks.
        self.render_states.remove(&o.wl_output.id());
        Some(self.outputs.swap_remove(o_idx))
    }

    pub fn stop_main_loop(&self) {
        if let Some(signal) = self.main_loop_signal.as_ref() {
            signal.stop();
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.render_states.clear();

        if let Some(gl) = self.gl_ctx.take() {
            drop(gl);
        }

        if !self.wl_conn.wl_display().is_null() {
            unsafe {
                crate::render::egl::eglTerminate(self.wl_conn.wl_display());
            }
        }
    }
}
