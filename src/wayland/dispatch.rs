use wayland_backend::client::ObjectId;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::GlobalListContents,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_output::{self, WlOutput},
        wl_region::WlRegion,
        wl_registry,
        wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1, zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use crate::app::state::{App, Output, OutputState};

delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlSeat);
delegate_noop!(App: ignore ZwlrLayerShellV1);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
delegate_noop!(App: ignore ZwpLinuxDmabufV1);
delegate_noop!(App: ignore WlRegion);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut App,
        proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "wl_output"
                    && version >= 4
                    && !state.outputs.iter().any(|o| o.global_name == name)
                {
                    let wl_output = proxy.bind::<wl_output::WlOutput, _, _>(
                        name,
                        version.min(wl_output::WlOutput::interface().version),
                        &state.wl_conn.qh,
                        (),
                    );
                    state.output_states.push(OutputState::new(wl_output, name));
                    tracing::info!("Bound WlOutput: name={name}, version={version}");
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = state.remove_output(name) {
                    tracing::info!("WlOutput {} removed", o.name);
                }
                if let Err(e) = state.update_vaapi_scale_filter_graph() {
                    state.error = Some(e);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for App {
    fn event(
        state: &mut App,
        proxy: &WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        let Some(os_idx) = state
            .output_states
            .iter()
            .position(|os| os.wl_output.id() == proxy.id())
        else {
            return;
        };
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wayland_client::protocol::wl_output::Mode::Current)
                {
                    let os = &mut state.output_states[os_idx];
                    os.pixel_size = Some((width, height));
                    tracing::debug!(
                        "WlOutput {} mode: pixel_size {}x{}",
                        os.global_name,
                        width,
                        height
                    );
                }
            }

            wl_output::Event::Name { name } => {
                let os = &mut state.output_states[os_idx];
                tracing::debug!("WlOutput {} name: {name}", os.global_name);
                os.name = Some(name);
            }

            wl_output::Event::Done => {
                if let Some(o_idx) = state.outputs.iter().position(|o| {
                    o.wl_output.id() == proxy.id()
                        && o.global_name == state.output_states[os_idx].global_name
                }) {
                    if let Some(pixel_size) = state.output_states[os_idx].pixel_size
                        && pixel_size != state.outputs[o_idx].pixel_size
                    {
                        state.outputs[o_idx].pixel_size = pixel_size;

                        // Update the filter graph for the HW pipeline
                        if let Err(e) = state.update_vaapi_scale_filter_graph() {
                            state.error = Some(e);
                            return;
                        }

                        // Resize the OpenGL surface for the SW pipeline
                        let o = &state.outputs[o_idx];
                        if let Some(rs) = state.render_states.get_mut(&o.wl_output.id()) {
                            rs.resize(o.pixel_size.0, o.pixel_size.1);
                            tracing::info!(
                                "WlOutput Done: wl_egl_window_resize with {}x{}",
                                o.pixel_size.0,
                                o.pixel_size.1
                            );
                        }
                    }
                    if let Some(name) = state.output_states[os_idx].name.as_ref() {
                        state.outputs[o_idx].name = name.clone();
                    }
                } else {
                    if !state.requested_outputs().is_empty()
                        && let Some(name) = state.output_states[os_idx].name.as_ref()
                        && !state.requested_outputs().contains(name)
                    {
                        state.output_states[os_idx].wl_output.release();
                        state.output_states.swap_remove(os_idx);
                        return;
                    }

                    let os = &mut state.output_states[os_idx];
                    if os.name.is_none() || os.pixel_size.is_none() {
                        tracing::warn!(
                            "WlOutput {} Done: incomplete state, waiting for more events...",
                            os.global_name
                        );
                        return;
                    }
                    let (wl_surface, zwlr_layer_surface) = crate::wayland::surfaces::create_surface(
                        &state.wl_conn.compositor,
                        proxy,
                        &state.wl_conn.layer_shell,
                        &state.wl_conn.qh,
                    );
                    let mut o = Output::new(
                        proxy.clone(),
                        os.global_name,
                        os.name.as_ref().unwrap().clone(),
                        os.pixel_size.unwrap(),
                        wl_surface,
                        zwlr_layer_surface,
                    );
                    o.viewport = Some(state.wl_conn.viewporter.get_viewport(
                        &o.wl_surface,
                        &state.wl_conn.qh,
                        (),
                    ));
                    tracing::info!(
                        "WlOutput {}, name {}, Done: committed",
                        o.global_name,
                        o.name
                    );
                    state.outputs.push(o);

                    // Update the filter graph with the new WlOutput's resolution
                    if let Err(e) = state.update_vaapi_scale_filter_graph() {
                        state.error = Some(e);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ObjectId> for App {
    fn event(
        state: &mut App,
        proxy: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        data: &ObjectId,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        let Some(o_idx) = state.outputs.iter().position(|o| o.wl_output.id() == *data) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);

                let o = &mut state.outputs[o_idx];
                if let Some(vp) = &o.viewport {
                    vp.set_destination(width as i32, height as i32);
                    o.layer_surface_configure = Some((width, height));
                    tracing::info!(
                        "ZwlrLayerSurfaceV1 configure for WlOutput {}: logical_size {}x{} ",
                        o.name,
                        width,
                        height
                    );
                }

                o.wl_surface.commit();
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(o) = state.remove_output(state.outputs[o_idx].global_name) {
                    tracing::info!("WlOutput {} removed", o.name);
                }
                if let Err(e) = state.update_vaapi_scale_filter_graph() {
                    state.error = Some(e);
                }

                if state.output_states.is_empty()
                    && state.outputs.is_empty()
                    && let Some(signal) = &state.main_loop_signal
                {
                    signal.stop();
                }

                tracing::warn!("ZwlrLayerSurfaceV1 closed");
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, usize> for App {
    fn event(
        state: &mut App,
        _proxy: &WlBuffer,
        event: wl_buffer::Event,
        data: &usize,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(bm) = state.wl_buffer_manager.as_mut()
        {
            bm.release_wbs(*data);
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                tracing::debug!(
                    "zwp_linux_buffer_params_v1 created successfully: {:?}",
                    buffer.id()
                );
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                tracing::error!("zwp_linux_buffer_params_v1 failed to create");
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for App {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufFeedbackV1,
        event: <ZwpLinuxDmabufFeedbackV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::Event::MainDevice {
            device,
        } = event
        {
            state.wl_conn.main_device = Some(device);
        }
    }
}

impl Dispatch<WlCallback, ObjectId> for App {
    fn event(
        state: &mut Self,
        _proxy: &WlCallback,
        _event: <WlCallback as Proxy>::Event,
        data: &ObjectId,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let Some(rs) = state.render_states.get_mut(data) {
            rs.wl_callback_handled = true;
        }
    }
}
