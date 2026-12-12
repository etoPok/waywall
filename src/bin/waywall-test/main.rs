use std::time::Duration;

use anyhow::Context;
use calloop::timer::Timer;
use ffmpeg_sys_next::AVFrame;
use tracing::{debug, info, warn};

use wayland_client::Proxy;
use waywall::app::state::{App, Monitor};

mod test_args;

mod utils;

type PacerTick = fn(&mut App, &fn(&mut App, *mut AVFrame)) -> calloop::timer::TimeoutAction;

fn main() -> anyhow::Result<()> {
    waywall::logging::init_test();

    let test_args = test_args::parse();
    let frames = test_args.frames;
    let bootstrap_output = if test_args.prod.use_hwdec {
        waywall::app::bootstrap::bootstrap_drm(&test_args.prod)?
    } else {
        waywall::app::bootstrap::bootstrap_gl_egl(&test_args.prod)?
    };

    let waywall::app::bootstrap::BootstrapOutput {
        mut app,
        queue,
        mut event_loop,
        compositor,
        ping_source: _,
        error_ping_source,
    } = bootstrap_output;
    waywall::runtime::event_loop::build_common_loop(
        &mut event_loop,
        &mut app,
        queue,
        compositor,
        error_ping_source,
    )
    .context("build_common_loop")?;

    let mut stop_drm_test = false;
    event_loop
        .handle()
        .insert_source(
            Timer::from_duration(Duration::from_millis(500)),
            move |_, _, app| {
                if app.committed_frames + app.dropped_frames >= frames && !stop_drm_test {
                    debug!("Waiting 2s to finish the test...",);
                    stop_drm_test = true;
                    return calloop::timer::TimeoutAction::ToDuration(Duration::from_secs(2));
                }

                if stop_drm_test {
                    if let Some(ref signal) = app.main_loop_signal {
                        signal.stop();
                    }
                    return calloop::timer::TimeoutAction::Drop;
                }

                calloop::timer::TimeoutAction::ToDuration(Duration::from_millis(500))
            },
        )
        .map_err(|e| anyhow::anyhow!("Error registering grace timer: {}", e))?;

    let on_frame = on_frame(test_args.prod.use_hwdec, test_args.prod.use_occlusion);
    let pacer_tick: PacerTick = if test_args.prod.use_occlusion {
        waywall::runtime::event_loop::pacer_tick_occluded
    } else {
        waywall::runtime::event_loop::pacer_tick
    };
    event_loop
        .handle()
        .insert_source(Timer::immediate(), move |_, _, app| {
            if app.committed_frames + app.dropped_frames >= frames {
                return calloop::timer::TimeoutAction::ToDuration(Duration::from_secs(1));
            }

            pacer_tick(app, &on_frame)
        })
        .map_err(|e| anyhow::anyhow!("Error registering parcer_tick: {}", e))?;

    event_loop
        .run(None, &mut app, |_app| {})
        .context("Error in event loop")?;

    info!(
        "committed_frames={}, dropped_frames={}, total_frames={}",
        app.committed_frames,
        app.dropped_frames,
        (app.dropped_frames + app.committed_frames)
    );

    if test_args.prod.use_hwdec {
        let wl_buffer_manager = app.wl_buffer_manager.as_ref().unwrap();
        let total = wl_buffer_manager
            .wbs()
            .iter()
            .filter(|s| s.is_some())
            .count();
        let used_wbs = wl_buffer_manager
            .wbs()
            .iter()
            .flatten()
            .filter(|wbs| wbs.in_use())
            .count();
        info!(
            "total_buffers={}/{}, used_wbs={}, used_wbs_calculated={}, max_wbs_count={}",
            total,
            wl_buffer_manager.wbs().len(),
            wl_buffer_manager.used_wbs(),
            used_wbs,
            wl_buffer_manager.max_wbs_count()
        );
    } else {
        info!(
            "skipped_frames_unhandled_wl_callback={}",
            app.skipped_frames_unhandled_wl_callback
        );
    }

    drop(app);
    Ok(())
}

fn on_frame(use_hwdec: bool, use_occlusion: bool) -> fn(&mut App, *mut AVFrame) {
    if use_hwdec && use_occlusion {
        on_drm_frame_occluded
    } else if !use_hwdec && use_occlusion {
        on_egl_gl_frame_occluded
    } else if use_hwdec {
        on_drm_frame
    } else {
        on_egl_gl_frame
    }
}

fn on_egl_gl_frame(app: &mut App, frame: *mut AVFrame) {
    render_egl_gl_frame(app, frame, |_, _| true);
}

fn on_egl_gl_frame_occluded(app: &mut App, frame: *mut AVFrame) {
    render_egl_gl_frame(app, frame, |monitors, i| {
        !monitors.get(i).is_some_and(|m| m.occluded)
    });
}

fn render_egl_gl_frame<F>(app: &mut App, frame: *mut AVFrame, should_render: F)
where
    F: Fn(&[Monitor], usize) -> bool,
{
    unsafe {
        debug!(
            "process_egl_gl: read slot pts={} pkt_dts={} best_effort={} w={} h={} fmt={} ({}) queue_len={}",
            (*frame).pts,
            (*frame).pkt_dts,
            (*frame).best_effort_timestamp,
            (*frame).width,
            (*frame).height,
            (*frame).format,
            utils::pix_fmt_name((*frame).format),
            app.frame_queue.len()
        );
    }

    use ffmpeg_sys_next::AVPixelFormat;
    use waywall::render::shader::Shader;

    let fmt = unsafe { (*frame).format as u32 };
    let gl_ctx = app.gl_ctx.as_mut().unwrap();
    let shader: &Shader = if fmt == AVPixelFormat::AV_PIX_FMT_YUV420P as i32 as u32 {
        &gl_ctx.shader_yuv
    } else if fmt == AVPixelFormat::AV_PIX_FMT_NV12 as i32 as u32 {
        &gl_ctx.shader_nv12
    } else {
        warn!("Unsupported pixel format, skipping frame");
        app.frame_queue.commit_read();
        app.dropped_frames += 1;
        return;
    };
    unsafe {
        if gl_ctx.textures.is_empty() {
            gl_ctx.textures = waywall::render::texture::init_textures(frame);
            debug!("Textures created ({} textures)", gl_ctx.textures.len());
        }

        waywall::render::texture::upload_frame(&gl_ctx.textures, frame);

        for (i, monitor) in app.monitors.iter().enumerate() {
            if !should_render(&app.monitors, i) {
                continue;
            }

            let monitor_proxy_id = monitor.wl_output.id();
            let rs = if let Some(rs) = app.render_states.get_mut(&monitor_proxy_id) {
                rs
            } else {
                continue;
            };

            if !rs.wl_callback_handled {
                app.skipped_frames_unhandled_wl_callback += 1;
                continue;
            }

            waywall::render::egl::eglMakeCurrent(
                rs.egl_display,
                rs.egl_surface,
                rs.egl_surface,
                gl_ctx.egl_ctx,
            );

            gl::Viewport(0, 0, rs.width, rs.height);
            gl::ClearColor(0.0, 0.0, 0.0, 1.0);
            gl::Clear(gl::COLOR_BUFFER_BIT);

            shader.use_program();

            let num_textures = gl_ctx.textures.len();
            for t in 0..num_textures {
                gl::ActiveTexture(gl::TEXTURE0 + t as u32);
                gl::BindTexture(gl::TEXTURE_2D, gl_ctx.textures[t]);
            }

            gl_ctx.quad.draw();

            rs.surface.frame(&app.wl_conn.qh, monitor_proxy_id);
            rs.wl_callback_handled = false;

            waywall::render::egl::eglSwapBuffers(rs.egl_display, rs.egl_surface);
        }
    }

    app.frame_queue.commit_read();
    app.committed_frames += 1;
    app.frames_per_stats_sample += 1;
}

fn on_drm_frame(app: &mut App, frame: *mut AVFrame) {
    render_drm_frame(app, frame, |_, _| true);
}

fn on_drm_frame_occluded(app: &mut App, frame: *mut AVFrame) {
    render_drm_frame(app, frame, |monitors, i| {
        !monitors.get(i).is_some_and(|m| m.occluded)
    });
}

fn render_drm_frame<F>(app: &mut App, frame: *mut AVFrame, should_render: F)
where
    F: Fn(&[Monitor], usize) -> bool,
{
    unsafe {
        debug!(
            "process_drm_frame: read slot pts={} pkt_dts={} best_effort={} w={} h={} fmt={} ({}) queue_len={}",
            (*frame).pts,
            (*frame).pkt_dts,
            (*frame).best_effort_timestamp,
            (*frame).width,
            (*frame).height,
            (*frame).format,
            utils::pix_fmt_name((*frame).format),
            app.frame_queue.len()
        );
    }

    let wl_buffer_manager = app.wl_buffer_manager.as_mut().unwrap();
    let mut cached: Option<(i64, usize)> = None;
    for (i, monitor) in app.monitors.iter().enumerate() {
        if !should_render(&app.monitors, i) {
            continue;
        }

        let current_resolution = (monitor.dst_width * monitor.dst_height) as i64;
        let wbs_id = match cached {
            Some((res, id)) if res == current_resolution => id,
            _ => {
                let Some(wbs_id) = wl_buffer_manager.get_unused_wbs_idx() else {
                    if i > 0 {
                        break;
                    }
                    app.frame_queue.commit_read();
                    app.dropped_frames += 1;
                    return;
                };
                let Some(vaapi_scale_filter_graph) =
                    app.vaapi_scale_filter_graphs.get_mut(&current_resolution)
                else {
                    tracing::error!(
                        "VaapiScaleFilterGraph not found for resolution {}x{}",
                        monitor.dst_width,
                        monitor.dst_height
                    );
                    app.frame_queue.commit_read();
                    app.stop_main_loop();
                    return;
                };

                let dst_frame = match unsafe { vaapi_scale_filter_graph.convert(frame) } {
                    Ok(f) => f,
                    Err(e) => {
                        tracing::error!("convert failed: {e:#}");
                        app.frame_queue.commit_read();
                        app.stop_main_loop();
                        return;
                    }
                };

                if let Err(e) = unsafe { wl_buffer_manager.use_wl_buffer(wbs_id, dst_frame) } {
                    tracing::error!("use_wl_buffer failed: {e:#}");
                    app.frame_queue.commit_read();
                    app.stop_main_loop();
                    return;
                }

                cached = Some((current_resolution, wbs_id));
                wbs_id
            }
        };

        let wbs = wl_buffer_manager.wbs()[wbs_id].as_ref().unwrap();
        let surface = monitor.surface.as_ref().unwrap();
        surface.attach(Some(wbs.wl_buffer()), 0, 0);
        surface.damage_buffer(0, 0, wbs.dst_width(), wbs.dst_height());
        surface.commit();
    }

    app.frame_queue.commit_read();
    app.committed_frames += 1;
    app.frames_per_stats_sample += 1;
}
