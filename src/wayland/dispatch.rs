use tracing::{debug, error};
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
                if let Some(idx) = state
                    .output_states
                    .iter()
                    .position(|os| os.global_name == name)
                {
                    state.output_states[idx].wl_output.release();
                    state.output_states.swap_remove(idx);
                }

                if let Some(idx) = state.outputs.iter().position(|o| o.global_name == name) {
                    let o = &state.outputs[idx];
                    if let Some(viewport) = o.viewport.as_ref() {
                        viewport.destroy();
                    }
                    if let Some(surface) = o.surface.as_ref() {
                        surface.destroy();
                    }
                    if let Some(layer_surface) = o.layer_surface.as_ref() {
                        layer_surface.destroy();
                    }
                    tracing::info!("WlOutput {} removed", o.name);
                    let resolution = (o.dst_width * o.dst_height) as i64;
                    state.outputs.swap_remove(idx);
                    state.remove_graph_if_unused(resolution);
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
                    os.pixel_size = Some((width as u32, height as u32));
                    debug!(
                        "WlOutput {} mode: pixel_size {}x{}",
                        os.global_name,
                        os.pixel_size.as_ref().unwrap().0,
                        os.pixel_size.as_ref().unwrap().1
                    );
                }
            }
            wl_output::Event::Name { name } => {
                let os = &mut state.output_states[os_idx];
                debug!("WlOutput {} name: name={name}", os.global_name);
                os.name = Some(name);
            }
            wl_output::Event::Done => {
                if let Some(o) = state.outputs.iter_mut().find(|o| {
                    o.wl_output.id() == proxy.id()
                        && o.global_name == state.output_states[os_idx].global_name
                }) {
                    let os = &mut state.output_states[os_idx];
                    if let Some(pixel_size) = os.pixel_size {
                        o.pixel_size = pixel_size;
                    }
                    if let Some(name) = os.name.as_ref() {
                        o.name = name.clone();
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
                    let mut o = Output::new(
                        proxy.clone(),
                        os.global_name,
                        os.name.as_ref().unwrap().clone(),
                        os.pixel_size.unwrap(),
                    );
                    let (wl_surface, zwlr_layer_surface) = crate::wayland::surfaces::create_surface(
                        &state.wl_conn.compositor,
                        &o.wl_output,
                        &state.wl_conn.layer_shell,
                        &state.wl_conn.qh,
                    );
                    if let Some(vp) = state.wl_conn.viewporter.as_ref() {
                        o.viewport = Some(vp.get_viewport(&wl_surface, &state.wl_conn.qh, ()));
                    }
                    o.surface = Some(wl_surface);
                    o.layer_surface = Some(zwlr_layer_surface);
                    tracing::info!(
                        "WlOutput {}, name {}, Done: committed",
                        o.global_name,
                        o.name
                    );
                    state.outputs.push(o);
                    if state.use_hwdec
                        && let Err(e) =
                            state.set_output_dst_size_and_create_graphs(state.scale_policy)
                    {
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
        let Some(output_idx) = state.outputs.iter().position(|o| o.wl_output.id() == *data) else {
            return;
        };
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);

                let Some(o) = state.outputs.get_mut(output_idx) else {
                    return;
                };

                o.layer_surface_configure = Some((width, height));
                if let Some(vp) = &o.viewport {
                    vp.set_destination(width as i32, height as i32);

                    debug!(
                        "ZwlrLayerSurfaceV1 configure for WlOutput {}: logical_size {}x{} ",
                        o.name, width, height
                    );
                }

                if let Some(surface) = &o.surface {
                    surface.commit();
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                let o = &state.outputs[output_idx];
                state.render_states.remove(&o.wl_output.id());
                let resolution = (o.dst_width * o.dst_height) as i64;
                state.outputs.swap_remove(output_idx);
                state.remove_graph_if_unused(resolution);

                if state.outputs.is_empty()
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
                debug!(
                    "zwp_linux_buffer_params_v1 created successfully: {:?}",
                    buffer.id()
                );
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                error!("zwp_linux_buffer_params_v1 failed to create");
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
