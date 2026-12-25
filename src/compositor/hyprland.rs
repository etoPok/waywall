use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::request::{Framing, request_json, wait_for_shutdown};
use crate::compositor::occlusion::OcclusionTracker;
use crate::compositor::{
    Compositor, CompositorEvent, OutputId, ReadEvent, ToplevelId, WorkspaceId,
};
use anyhow::Context;

type Client = (ToplevelId, bool, WorkspaceId, i64);

#[derive(Clone, Debug)]
pub struct Hyprland {
    event_socket_path: PathBuf,
    request_socket_path: PathBuf,
}

impl Hyprland {
    pub fn connect() -> anyhow::Result<Self> {
        let (request_socket, event_socket) = Self::sockets_from_env()?;

        let this = Self {
            request_socket_path: request_socket,
            event_socket_path: event_socket,
        };

        this.active_workspace()
            .context("Hyprland is reachable but did not answer a request")?;
        let probe = UnixStream::connect(&this.event_socket_path).with_context(|| {
            format!(
                "Cannot connect to Hyprland event socket {:?}",
                this.event_socket_path
            )
        })?;
        drop(probe);

        Ok(this)
    }

    fn sockets_from_env() -> anyhow::Result<(PathBuf, PathBuf)> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .context("HYPRLAND_INSTANCE_SIGNATURE not set")?;
        let xdg = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
        let dir = PathBuf::from(xdg).join("hypr").join(sig);

        let request_socket = dir.join(".socket.sock");
        let event_socket = dir.join(".socket2.sock");
        if !request_socket.exists() || !event_socket.exists() {
            anyhow::bail!("Hyprland sockets not found in {:?}", dir);
        }

        Ok((request_socket, event_socket))
    }

    pub fn parse_event(line: &str) -> Option<CompositorEvent> {
        let (name, data) = line.split_once(">>")?;
        match name {
            "monitoradded" => {
                let id = data.to_string();
                Some(CompositorEvent::OutputAdded(id))
            }
            "monitorremoved" => {
                let id = data.to_string();
                Some(CompositorEvent::OutputRemoved(id))
            }
            // >>output_name,workspace_address
            "focusedmonv2" => {
                let (o_id, w_id) = data.split_once(',')?;
                let w_id = w_id.strip_prefix("0x").unwrap_or(w_id);
                Some(CompositorEvent::OutputFocused(
                    o_id.to_string(),
                    w_id.to_string(),
                ))
            }

            // >>workspace_id,workspace_address
            "workspacev2" => {
                let (_, w_address) = data.split_once(',')?;
                let w_address = w_address.strip_prefix("0x").unwrap_or(w_address);
                Some(CompositorEvent::ActiveWorkspace(w_address.to_string()))
            }
            // >>workspace_id,workspace_address
            "createworkspacev2" => {
                let (_, w_address) = data.split_once(',')?;
                let w_address = w_address.strip_prefix("0x").unwrap_or(w_address);
                Some(CompositorEvent::WorkspaceCreated(w_address.to_string()))
            }
            // >>workspace_id,workspace_address
            "destroyworkspacev2" => {
                let (_, w_address) = data.split_once(',')?;
                let w_address = w_address.strip_prefix("0x").unwrap_or(w_address);
                Some(CompositorEvent::WorkspaceDestroyed(w_address.to_string()))
            }
            // >>workspace_id,workspace_address,output_name
            "moveworkspacev2" => {
                let (w_address, o_id) = data.split_once(',')?.1.split_once(',')?;
                let w_address = w_address.strip_prefix("0x").unwrap_or(w_address);
                Some(CompositorEvent::WorkspaceMoved(
                    w_address.to_string(),
                    o_id.to_string(),
                ))
            }

            "openwindow" => {
                let id = data.split_once(',')?.0;
                let id = id.strip_prefix("0x").unwrap_or(id);
                Some(CompositorEvent::OpenToplevel(id.to_string()))
            }
            "activewindowv2" => {
                let data = data.strip_prefix("0x").unwrap_or(data);
                Some(CompositorEvent::ActiveToplevel(data.to_string()))
            }
            "closewindow" => {
                let data = data.strip_prefix("0x").unwrap_or(data);
                Some(CompositorEvent::CloseToplevel(data.to_string()))
            }
            // >>window_address,workspace_id,workspace_address
            "movewindowv2" => {
                let (t_id, w_address) = data.split_once(',')?;
                let t_id = t_id.strip_prefix("0x").unwrap_or(t_id);
                let w_address = w_address.split_once(',')?.1;
                let w_address = w_address.strip_prefix("0x").unwrap_or(w_address);
                Some(CompositorEvent::ToplevelMoved(
                    t_id.to_string(),
                    w_address.to_string(),
                ))
            }
            "fullscreen" => match data {
                "1" => Some(CompositorEvent::Fullscreen(true)),
                "0" => Some(CompositorEvent::Fullscreen(false)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn occlusion_snapshot<C: Compositor>(compositor: C) -> anyhow::Result<OcclusionTracker<C>> {
        let clients = Self::clients(compositor.request_socket_path())?;
        let outputs = compositor.outputs()?;
        let workspaces = compositor.workspaces()?;
        let active_toplevel = compositor.active_toplevel()?;
        let active_output = outputs
            .iter()
            .find(|o| o.3)
            .context("Failed to find active_output")?;

        OcclusionTracker::new(
            compositor,
            active_output.1.clone(),
            active_output.2.clone(), // active workspace
            active_toplevel,
            clients.as_slice(),
            workspaces.as_slice(),
            outputs.as_slice(),
        )
    }

    fn clients(request_socket_path: &Path) -> anyhow::Result<Vec<Client>> {
        let v = request_json(request_socket_path, b"j/clients", Framing::UntilEof)?;
        v.as_array()
            .context("Hyprland clients response is not an array")?
            .iter()
            .map(|client| -> anyhow::Result<_> {
                let address = client["address"]
                    .as_str()
                    .context("missing client address")?;
                let address = address.strip_prefix("0x").unwrap_or(address).to_string();
                let fullscreen = client["fullscreen"]
                    .as_u64()
                    .context("missing client fullscreen")?;
                let is_fullscreen = fullscreen >= 2;
                let workspace_address = client["workspace"]["address"]
                    .as_str()
                    .context("missing workspace address")?;
                let workspace_address = workspace_address
                    .strip_prefix("0x")
                    .unwrap_or(workspace_address)
                    .to_string();
                let output = client["monitor"]
                    .as_i64()
                    .context("missing client monitor")?;

                Ok((address, is_fullscreen, workspace_address, output))
            })
            .collect::<anyhow::Result<Vec<_>>>()
    }
}

impl Compositor for Hyprland {
    fn request_socket_path(&self) -> &std::path::Path {
        &self.request_socket_path
    }

    fn event_socket_path(&self) -> &std::path::Path {
        &self.event_socket_path
    }

    fn reader_loop(
        &self,
        tx: calloop::channel::Sender<ReadEvent>,
        shutdown: Arc<AtomicBool>,
        stream: Arc<Mutex<Option<UnixStream>>>,
    ) {
        while !shutdown.load(Ordering::Acquire) {
            match UnixStream::connect(&self.event_socket_path) {
                Ok(s) => {
                    let clone = match s.try_clone() {
                        Ok(clone) => clone,
                        Err(_) => {
                            wait_for_shutdown(&shutdown);
                            continue;
                        }
                    };
                    *stream.lock().unwrap() = Some(clone);

                    if shutdown.load(Ordering::Acquire) {
                        *stream.lock().unwrap() = None;
                        break;
                    }

                    let mut occlusion_tracker = match Self::occlusion_snapshot(self.clone()) {
                        Ok(snapshot) => {
                            tracing::info!("{:?}", snapshot);
                            snapshot
                        }
                        Err(e) => {
                            *stream.lock().unwrap() = None;
                            drop(stream);
                            tracing::error!("Hyprland initial state snapshot failed: {e:#}");
                            // ignore error since the main loop must close anyway
                            let _ = tx.send(ReadEvent::ReaderKilled(()));
                            break;
                        }
                    };

                    if tx
                        .send(ReadEvent::OutputStatus(
                            occlusion_tracker.output_status_snapshot(),
                        ))
                        .is_err()
                    {
                        *stream.lock().unwrap() = None;
                        return; // main loop dead
                    }

                    let reader = BufReader::new(s);
                    for line in reader.lines() {
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }

                        let line = match line {
                            Ok(l) => l,
                            Err(_) => break,
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Some(event) = Self::parse_event(trimmed) {
                            if let Err(e) = occlusion_tracker.handle_event(&event) {
                                tracing::error!("{e:#}");
                                *stream.lock().unwrap() = None;
                                wait_for_shutdown(&shutdown);
                                break;
                            }
                            if tx
                                .send(ReadEvent::CompositorEvent(CompositorEvent::event_type(
                                    &event,
                                )))
                                .is_err()
                            {
                                *stream.lock().unwrap() = None;
                                return; // main loop dead
                            }
                            for change in occlusion_tracker.get_output_status().iter().flatten() {
                                if tx
                                    .send(ReadEvent::OutputStatusUpdated(change.clone()))
                                    .is_err()
                                {
                                    *stream.lock().unwrap() = None;
                                    return; // main loop dead
                                }
                            }
                        }
                    }

                    *stream.lock().unwrap() = None;
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    wait_for_shutdown(&shutdown);
                    tracing::warn!("Hyprland connection closed, reconnecting...");
                }
                Err(_) => {
                    wait_for_shutdown(&shutdown);
                    tracing::error!("Hyprland connection error, reconnecting...");
                }
            }
        }
    }

    fn active_workspace(&self) -> anyhow::Result<WorkspaceId> {
        let v = request_json(
            self.request_socket_path(),
            b"j/activeworkspace",
            Framing::UntilEof,
        )?;
        let address = v["address"].as_str().context("missing workspace address")?;
        Ok(address.strip_prefix("0x").unwrap_or(address).to_string())
    }

    fn active_output(&self) -> anyhow::Result<String> {
        let v = request_json(&self.request_socket_path, b"j/monitors", Framing::UntilEof)?;
        let active_monitor = v
            .as_array()
            .context("Hyprland monitors response is not an array")?
            .iter()
            .find(|m| m["focused"].as_bool().unwrap_or_default())
            .context("Active output not found")?;

        Ok(active_monitor["name"]
            .as_str()
            .context("missing monitor name")?
            .to_string())
    }

    fn active_toplevel(&self) -> anyhow::Result<Option<ToplevelId>> {
        let v = request_json(
            &self.request_socket_path,
            b"j/activewindow",
            Framing::UntilEof,
        )?;
        let Some(address) = v["address"].as_str() else {
            return Ok(None);
        };

        Ok(Some(
            address.strip_prefix("0x").unwrap_or(address).to_string(),
        ))
    }

    fn outputs(&self) -> anyhow::Result<Vec<(i64, String, WorkspaceId, bool)>> {
        let v = request_json(&self.request_socket_path, b"j/monitors", Framing::UntilEof)?;
        v.as_array()
            .context("Hyprland monitors response is not an array")?
            .iter()
            .map(|m| {
                let id = m["id"].as_i64().context("missing output id")?;
                let name = m["name"].as_str().context("missing output name")?;
                let focused = m["focused"].as_bool().context("missing output focused")?;
                let active_workspace_address = m["activeWorkspace"]["address"]
                    .as_str()
                    .context("missing workspace address")?;
                let active_workspace_address = active_workspace_address
                    .strip_prefix("0x")
                    .unwrap_or(active_workspace_address)
                    .to_string();
                Ok((id, name.to_string(), active_workspace_address, focused))
            })
            .collect::<anyhow::Result<Vec<_>>>()
    }

    fn workspaces(&self) -> anyhow::Result<Vec<(WorkspaceId, OutputId)>> {
        let v = request_json(
            self.request_socket_path(),
            b"j/workspaces",
            Framing::UntilEof,
        )?;
        v.as_array()
            .context("Hyprland monitors response is not an array")?
            .iter()
            .map(|m| {
                let address = m["address"].as_str().context("missing workspace address")?;
                let address = address.strip_prefix("0x").unwrap_or(address).to_string();
                let output = m["monitor"]
                    .as_str()
                    .context("missing workspace output name")?
                    .to_string();
                Ok((address, output))
            })
            .collect::<anyhow::Result<Vec<_>>>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::{CompositorEventKind, CompositorEventReader, ReadEvent};

    fn hyprland_env_available() -> bool {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
            eprintln!("skipping: HYPRLAND_INSTANCE_SIGNATURE is not set");
            return false;
        }

        true
    }

    fn wayland_env_available() -> bool {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            eprintln!("skipping: WAYLAND_DISPLAY is not set");
            return false;
        }

        true
    }

    #[test]
    fn parses_workspacev2_event() {
        assert!(matches!(
            Hyprland::parse_event("workspacev2>>1,0x55e1234"),
            Some(CompositorEvent::ActiveWorkspace(ref w)) if w == "55e1234"
        ));
        assert!(matches!(
            Hyprland::parse_event("workspacev2>>1,55e1234"),
            Some(CompositorEvent::ActiveWorkspace(ref w)) if w == "55e1234"
        ));
    }

    #[test]
    fn parses_monitor_added_event() {
        assert!(matches!(
            Hyprland::parse_event("monitoradded>>eDP-1"),
            Some(CompositorEvent::OutputAdded(ref id)) if id == "eDP-1"
        ));
    }

    #[test]
    fn parses_monitor_removed_event() {
        assert!(matches!(
            Hyprland::parse_event("monitorremoved>>eDP-1"),
            Some(CompositorEvent::OutputRemoved(ref id)) if id == "eDP-1"
        ));
    }

    #[test]
    fn parses_focused_monitor_event() {
        assert!(matches!(
            Hyprland::parse_event("focusedmonv2>>eDP-1,0x55e1234"),
            Some(CompositorEvent::OutputFocused(ref o, ref w)) if o == "eDP-1" && w == "55e1234"
        ));
    }

    #[test]
    fn parses_create_workspace_v2_event() {
        assert!(matches!(
            Hyprland::parse_event("createworkspacev2>>1,0x55e1234"),
            Some(CompositorEvent::WorkspaceCreated(ref w)) if w == "55e1234"
        ));
    }

    #[test]
    fn parses_destroy_workspace_v2_event() {
        assert!(matches!(
            Hyprland::parse_event("destroyworkspacev2>>1,0x55e1234"),
            Some(CompositorEvent::WorkspaceDestroyed(ref w)) if w == "55e1234"
        ));
    }

    #[test]
    fn parses_move_workspace_v2_event() {
        assert!(matches!(
            Hyprland::parse_event("moveworkspacev2>>1,0x55e1234,eDP-1"),
            Some(CompositorEvent::WorkspaceMoved(ref w, ref o)) if w == "55e1234" && o == "eDP-1"
        ));
    }

    #[test]
    fn parses_open_window_event() {
        assert!(matches!(
            Hyprland::parse_event("openwindow>>0x1234,1"),
            Some(CompositorEvent::OpenToplevel(ref id)) if id == "1234"
        ));
    }

    #[test]
    fn parses_active_window_v2_event() {
        assert!(matches!(
            Hyprland::parse_event("activewindowv2>>0x55952ac54350"),
            Some(CompositorEvent::ActiveToplevel(ref id)) if id == "55952ac54350"
        ));
    }

    #[test]
    fn parses_close_window_event() {
        assert!(matches!(
            Hyprland::parse_event("closewindow>>0x1234"),
            Some(CompositorEvent::CloseToplevel(ref id)) if id == "1234"
        ));
    }

    #[test]
    fn parses_move_window_v2_event() {
        assert!(matches!(
            Hyprland::parse_event("movewindowv2>>0x55952ac54350,1,0x55e1234"),
            Some(CompositorEvent::ToplevelMoved(ref t, ref w)) if t == "55952ac54350" && w == "55e1234"
        ));
    }

    #[test]
    fn parses_fullscreen_event() {
        assert!(matches!(
            Hyprland::parse_event("fullscreen>>1"),
            Some(CompositorEvent::Fullscreen(true))
        ));
        assert!(matches!(
            Hyprland::parse_event("fullscreen>>0"),
            Some(CompositorEvent::Fullscreen(false))
        ));
    }

    #[test]
    fn ignores_unknown_event() {
        assert!(Hyprland::parse_event("monitoradded").is_none());
        assert!(Hyprland::parse_event("fullscreen>>2").is_none());
    }

    #[test]
    fn ignores_malformed_event() {
        assert!(Hyprland::parse_event("no-separator-here").is_none());
        assert!(Hyprland::parse_event("workspacev2>>1").is_none());
        assert!(Hyprland::parse_event("focusedmonv2>>eDP-1").is_none());
        assert!(Hyprland::parse_event("moveworkspacev2>>1,0x55e1234").is_none());
        assert!(Hyprland::parse_event("movewindowv2>>0x1,3").is_none());
        assert!(Hyprland::parse_event("workspace>>3").is_none());
        assert!(Hyprland::parse_event("focusedmon>>eDP-1,3").is_none());
        assert!(Hyprland::parse_event("moveworkspace>>3,eDP-1").is_none());
    }

    #[test]
    #[ignore = "requires active Hyprland session"]
    fn active_requests_return_active_output_workspace_and_toplevel() {
        if !hyprland_env_available() {
            return;
        }

        let hyprland = Hyprland::connect().expect("Hyprland::connect() failed");
        let name = hyprland
            .active_output()
            .expect("active_output request failed");
        assert!(!name.is_empty(), "active output name should not be empty");

        let id = hyprland
            .active_workspace()
            .expect("active_workspace request failed");
        assert!(
            !id.is_empty(),
            "active workspace address should not be empty"
        );
        assert!(
            !id.starts_with("0x"),
            "active workspace address should not have a 0x prefix"
        );

        if let Some(address) = hyprland
            .active_toplevel()
            .expect("active_toplevel request failed")
        {
            assert!(
                !address.is_empty(),
                "active toplevel address should not be empty"
            );
            assert!(
                !address.starts_with("0x"),
                "active toplevel address should not have a 0x prefix"
            );
        }
    }

    #[test]
    #[ignore = "requires active Hyprland session"]
    fn list_requests_return_outputs_workspaces_and_clients() {
        if !hyprland_env_available() {
            return;
        }

        let hyprland = Hyprland::connect().expect("Hyprland::connect() failed");
        let outputs = hyprland.outputs().expect("outputs request failed");
        let workspaces = hyprland.workspaces().expect("workspaces request failed");
        let clients =
            Hyprland::clients(hyprland.request_socket_path()).expect("clients request failed");

        assert!(!outputs.is_empty(), "expected at least one monitor");
        assert!(
            outputs.iter().filter(|o| o.3).count() <= 1,
            "at most one monitor should be focused"
        );
        assert!(!workspaces.is_empty(), "expected at least one workspace");

        for (_, name, active_workspace, _) in &outputs {
            assert!(!name.is_empty(), "monitor name should not be empty");
            assert!(
                !active_workspace.is_empty() && !active_workspace.starts_with("0x"),
                "output active workspace address should not be empty or have a 0x prefix"
            );
            assert!(
                workspaces.iter().any(|w| w.0 == *active_workspace),
                "output active workspace should be in workspaces"
            );
        }

        for (address, output) in &workspaces {
            assert!(
                !address.is_empty() && !address.starts_with("0x"),
                "workspace address should not be empty or have a 0x prefix"
            );
            assert!(!output.is_empty(), "workspace output should not be empty");
        }

        for (address, _, workspace_address, monitor_id) in &clients {
            assert!(
                !address.is_empty() && !address.starts_with("0x"),
                "client address should not be empty or have a 0x prefix"
            );
            assert!(
                !workspace_address.is_empty() && !workspace_address.starts_with("0x"),
                "client workspace address should not be empty or have a 0x prefix"
            );
            assert!(
                workspaces.iter().any(|w| w.0 == *workspace_address),
                "client workspace should be in workspaces"
            );
            assert!(
                outputs.iter().any(|o| o.0 == *monitor_id),
                "client monitor should be in outputs"
            );
        }
    }

    #[test]
    #[ignore = "requires user interaction"]
    fn workspace_changed_event_reaches_subscribed_handler() {
        if !hyprland_env_available() || !wayland_env_available() {
            return;
        }

        let hyprland = Hyprland::connect().expect("Hyprland::connect() failed");
        let mut event_loop: calloop::EventLoop<'static, crate::app::state::App> =
            calloop::EventLoop::try_new().expect("failed to create event loop");
        let mut app = build_test_app(event_loop.handle()).expect("failed to build test App");

        let mut compositor_event_reader = CompositorEventReader::new();
        compositor_event_reader.add_dispatcher(Box::new(move |app, event| {
            if let ReadEvent::CompositorEvent(e) = event
                && *e == CompositorEventKind::ActiveWorkspace
            {
                app.stop_main_loop();
            }
        }));
        let (tx, rx) = calloop::channel::channel::<ReadEvent>();

        app.main_loop_signal = Some(event_loop.get_signal());

        let compositor_event_reader =
            std::rc::Rc::new(std::cell::RefCell::new(compositor_event_reader));
        let compositor_event_reader_for_spawn = compositor_event_reader.clone();
        let mut tx = Some(tx);
        event_loop
            .handle()
            .insert_source(calloop::timer::Timer::immediate(), move |_, _, app| {
                if let Some(tx) = tx.take()
                    && let Err(e) = compositor_event_reader_for_spawn
                        .borrow_mut()
                        .spawn(tx, hyprland.clone())
                {
                    eprintln!("{e:#}");
                    app.stop_main_loop();
                }
                calloop::timer::TimeoutAction::Drop
            })
            .expect("failed to insert spawn source");

        event_loop
            .handle()
            .insert_source(rx, move |event, _, state| {
                if let calloop::channel::Event::Msg(event) = event {
                    compositor_event_reader.borrow().dispatch(&event, state);
                }
            })
            .expect("failed to insert channel source");

        event_loop
            .handle()
            .insert_source(
                calloop::timer::Timer::from_duration(std::time::Duration::from_secs(10)),
                move |_, _, app| {
                    eprintln!("timeout: no ActiveWorkspace event received");
                    app.stop_main_loop();
                    calloop::timer::TimeoutAction::Drop
                },
            )
            .expect("failed to insert timeout timer");

        println!("Switch workspace now. Waiting 10s...");
        let _ = std::io::Write::flush(&mut std::io::stdout());

        event_loop
            .run(None, &mut app, |_| {})
            .expect("event loop failed");

        drop(app);
    }

    fn build_test_app(
        loop_handle: calloop::LoopHandle<'static, crate::app::state::App>,
    ) -> anyhow::Result<crate::app::state::App> {
        let (conn, globals, queue) = crate::wayland::connection::WlConnection::connect()?;
        let (compositor, layer_shell, viewporter) =
            crate::wayland::connection::WlConnection::bind_required_protocol_extensions(
                &globals, &queue,
            )?;
        let wl_conn = crate::wayland::connection::WlConnection::new(
            conn,
            globals,
            queue.handle(),
            compositor,
            layer_shell,
            viewporter,
        );

        let mut app = crate::app::state::App::new(
            wl_conn,
            crate::video::decoder::Decoder::new(),
            crate::video::timing::Timing::new(),
            &[],
        );
        app.occlusion = Some(crate::app::state::OcclusionRuntime::new(loop_handle));
        Ok(app)
    }
}
