use std::collections::HashMap;
use std::sync::Arc;

use calloop::{LoopHandle, LoopSignal};
use wayland_backend::client::ObjectId;
use wayland_client::Proxy;
use wayland_client::protocol::{wl_output::WlOutput, wl_surface::WlSurface};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1;

use crate::render::drm::frame::WlBufferManager;
use crate::render::drm::vaapi_scale_filter_graph::VaapiScaleFilterGraph;
use crate::render::state::{GlContext, RenderState};
use crate::video::decoder::Decoder;
use crate::video::frame_queue::FrameQueue;
use crate::video::timing::Timing;
use crate::wayland::connection::WlConnection;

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

pub struct Monitor {
    pub proxy: WlOutput,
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

impl Monitor {
    pub fn new(proxy: WlOutput, global_name: u32, name: String, pixel_size: (u32, u32)) -> Self {
        Self {
            proxy,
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

impl Drop for Monitor {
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
        self.proxy.release();
    }
}

fn set_monitor_occluded(monitors: &mut [Monitor], output: &str, occluded: bool) -> bool {
    match monitors.iter_mut().find(|m| m.name == output) {
        Some(m) => {
            m.occluded = occluded;
            true
        }
        None => false,
    }
}

fn all_monitors_occluded(monitors: &[Monitor]) -> bool {
    !monitors.is_empty() && monitors.iter().all(|m| m.occluded)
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
    pub monitors: Vec<Monitor>,
    pub main_loop_signal: Option<LoopSignal>,

    pub wl_buffer_manager: Option<WlBufferManager>,
    pub vaapi_scale_filter_graphs: HashMap<i64, VaapiScaleFilterGraph>,

    /// Present only when output occlusion detection is enabled.
    pub occlusion: Option<OcclusionRuntime>,

    pub use_hwdec: bool,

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
}

impl App {
    pub fn new(wl_conn: WlConnection, decoder: Decoder, timing: Timing) -> Self {
        Self {
            wl_conn,
            decoder,
            timing,
            output_states: Vec::new(),
            monitors: Vec::new(),
            wl_buffer_manager: None,
            vaapi_scale_filter_graphs: HashMap::default(),
            main_loop_signal: None,
            occlusion: None,
            use_hwdec: false,
            render_states: HashMap::default(),
            frame_queue: Arc::new(FrameQueue::new()),
            gl_ctx: None,
            last_pts: None,
            committed_frames: 0,
            dropped_frames: 0,
            skipped_frames_unhandled_wl_callback: 0,
            frames_per_stats_sample: 0,
        }
    }

    /// True when every bound output is occluded.
    pub fn all_outputs_occluded(&self) -> bool {
        all_monitors_occluded(&self.monitors)
    }

    /// Set the occlusion state of the bound output with the given compositor output name.
    ///
    /// Outputs that are not bound are ignored.
    pub fn set_output_occluded(&mut self, output: &str, occluded: bool) {
        set_monitor_occluded(&mut self.monitors, output, occluded);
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
