//! gliff for Windows: a window that shows a remote desktop served by
//! `gliff-server` over ssh, and sends the mouse and keyboard back.
//!
//! The app has no console: logs go to a file (see `log.rs`) and errors show
//! in the window. ssh runs with no console either, so until the password
//! prompt moves into the app it logs in with a key or an agent only (see
//! `ssh.rs`). Video is H.264 decoded on the CPU.

// No console window. Tests keep theirs, for their output.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod clip;
mod cursor;
mod grab;
mod gui;
mod keys;
mod layout;
mod log;
mod net;
mod ssh;
mod view;

use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use gliff_proto::{Axis, ClientMsg};
use gliff_transport::SshTarget;
use grab::Grab;
use gui::{Gui, Scene};
use net::{CursorSlot, Geometry, Slot, Ui, UiEvent};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, CustomCursor, Window, WindowId};

/// A scroll wheel notch is this many logical pixels, as in the GTK viewer.
const LINE_PX: f64 = 15.0;
/// A resize is sent once the window has stopped changing for this long.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);
/// How often a focused window looks for a keyboard layout switch that came
/// with no event of its own (keys under the grab go by the hook).
const LAYOUT_POLL: Duration = Duration::from_millis(500);

#[derive(Parser)]
#[command(
    version,
    about = "Show a remote desktop served by gliff-server over ssh"
)]
struct Cli {
    /// `user@host`, or an ssh config alias.
    host: String,
    /// Path of `gliff-server` on the remote machine.
    #[arg(long, default_value = "gliff-server")]
    server_bin: String,
    /// An extra argument for gliff-server (repeatable), e.g. `--server-arg=--headless`.
    #[arg(long = "server-arg", allow_hyphen_values = true)]
    server_args: Vec<String>,
    /// An extra argument for ssh (repeatable), e.g. `--ssh-arg=-J --ssh-arg=jump`.
    #[arg(long = "ssh-arg", allow_hyphen_values = true)]
    ssh_args: Vec<String>,
}

fn main() -> ExitCode {
    log::init();
    match run() {
        Ok(code) => code,
        Err(e) => {
            let reason = format!("{e:#}");
            tracing::error!("{reason}");
            fatal(&reason);
            ExitCode::FAILURE
        }
    }
}

/// Tell the user why the app could not start, when there is no window to
/// say it in.
fn fatal(reason: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (text, caption) = (wide(reason), wide("VexDesk"));
        // SAFETY: both strings are NUL-terminated UTF-16 that outlive the
        // call, and a null owner window is allowed.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONERROR,
            )
        };
    }
    #[cfg(not(windows))]
    eprintln!("vexdesk: {reason}");
}

fn run() -> anyhow::Result<ExitCode> {
    let event_loop = EventLoop::<UiEvent>::with_user_event().build()?;
    // winit's raw keyboard registration makes Windows skip the shortcut hook
    // while the window has focus, and the viewer has no use for device events.
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    let (ui, slot, notified, cursor_slot) = Ui::new(event_loop.create_proxy());
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let grab = {
        let proxy = event_loop.create_proxy();
        Grab::install(input_tx.clone(), move || {
            let _ = proxy.send_event(UiEvent::GrabReleased);
        })
    };
    let (layout_tx, layout_rx) = tokio::sync::watch::channel(layout::current());

    let mut app = App {
        host: None,
        slot,
        notified,
        cursor_slot,
        headless: false,
        input: None,
        window: None,
        gui: None,
        geometry: None,
        cursor: None,
        pressed: HashSet::new(),
        resize_due: None,
        last_resize: None,
        message: None,
        failed: false,
        fatal: None,
        grab,
        released: false,
        connected: false,
        notice: None,
        layout: layout_tx,
    };
    let session = match Cli::try_parse() {
        Ok(cli) => {
            let mut target = SshTarget::new(cli.host.clone());
            target.server_bin = cli.server_bin;
            target.server_args = cli.server_args;
            target.ssh_args = cli.ssh_args;
            let (clip_events_tx, clip_events_rx) = tokio::sync::mpsc::unbounded_channel();
            let clip = clip::start(clip_events_tx);
            let worker = net::spawn(
                target,
                ui,
                input_rx,
                net::ClipLink {
                    events: clip_events_rx,
                    win: clip.win.clone(),
                },
                layout_rx,
            )?;
            app.host = Some(cli.host);
            app.input = Some(input_tx);
            Some((worker, clip))
        }
        // No console to print to: the window shows what clap would have,
        // help and version included.
        Err(e) => {
            app.failed = e.use_stderr();
            app.message = Some(e.render().to_string());
            None
        }
    };

    event_loop.run_app(&mut app)?;
    // The window is gone: the worker sees its input close, says Bye and ends.
    drop(app.input.take());
    // The hook holds a sender of its own, which would keep the session open.
    app.grab.close();
    if let Some((worker, clip)) = session {
        let _ = worker.join();
        clip.shutdown();
    }
    if let Some(reason) = app.fatal {
        anyhow::bail!(reason);
    }
    Ok(if app.failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

struct App {
    /// The Machine named on the command line, if it parsed.
    host: Option<String>,
    slot: Slot,
    notified: Arc<AtomicBool>,
    /// The remote's newest cursor shape the window has not taken yet.
    cursor_slot: CursorSlot,
    /// The session's video already draws the remote cursor, so the window
    /// shows none of its own unless the server sends a usable shape.
    headless: bool,
    /// Closed (taken) when the window goes, which ends the session.
    input: Option<UnboundedSender<ClientMsg>>,
    window: Option<Arc<Window>>,
    gui: Option<Gui>,
    /// The geometry the picture on screen was encoded under.
    geometry: Option<Geometry>,
    /// The pointer in window pixels, for the mapping to the remote.
    cursor: Option<PhysicalPosition<f64>>,
    /// Keys the remote believes are down, released when focus is lost.
    pressed: HashSet<u32>,
    resize_due: Option<Instant>,
    last_resize: Option<(u32, u32, u32)>,
    /// Shown instead of the picture: why the session failed, or what the
    /// command line was missing.
    message: Option<String>,
    /// The app ends with a failure status.
    failed: bool,
    /// The window could not be opened or drawn into.
    fatal: Option<String>,
    grab: Grab,
    /// The user gave the keyboard back with the release hotkey; a click in
    /// the window takes it again.
    released: bool,
    /// The session is up, so keys have somewhere to go.
    connected: bool,
    /// A line from the session for the user (an unknown keyboard layout).
    notice: Option<String>,
    /// The window's Windows keyboard layout, which the session follows.
    layout: watch::Sender<String>,
}

impl App {
    fn send(&self, msg: ClientMsg) {
        if let Some(tx) = &self.input {
            let _ = tx.send(msg);
        }
    }

    fn area(&self) -> (u32, u32) {
        self.window.as_ref().map_or((0, 0), |w| {
            let s = w.inner_size();
            (s.width, s.height)
        })
    }

    /// The window point as a remote pointer position, once a picture says
    /// how the stream is laid out.
    fn to_remote(&self, p: PhysicalPosition<f64>) -> Option<(f64, f64)> {
        let g = self.geometry?;
        let fit = view::fit(g.view, self.area())?;
        Some(view::to_remote(&fit, g.stream, g.scale_milli, p.x, p.y))
    }

    fn redraw(&mut self) {
        let area = self.area();
        let (Some(window), Some(gui)) = (&self.window, &mut self.gui) else {
            return;
        };
        let connecting;
        let fit = self.geometry.and_then(|g| view::fit(g.view, area));
        let scene = match (&self.message, fit) {
            (Some(message), _) => Scene::Message(message),
            (None, Some(fit)) => Scene::Picture(fit),
            (None, None) => {
                connecting = format!("Connecting to {}…", self.host.as_deref().unwrap_or(""));
                Scene::Message(&connecting)
            }
        };
        gui.paint(window, scene);
    }

    /// Show the remote's cursor over the window. A shape that cannot be shown
    /// gives the ordinary arrow, or no cursor when the video carries it.
    fn show_cursor(&self, event_loop: &ActiveEventLoop, shape: &cursor::CursorShape) {
        let Some(w) = &self.window else {
            return;
        };
        let custom = cursor::to_rgba(shape).and_then(|c| {
            CustomCursor::from_rgba(c.pixels, c.width, c.height, c.hot_x, c.hot_y).ok()
        });
        match custom {
            Some(source) => {
                w.set_cursor(event_loop.create_custom_cursor(source));
                w.set_cursor_visible(true);
            }
            None if self.headless => w.set_cursor_visible(false),
            None => {
                w.set_cursor(CursorIcon::Default);
                w.set_cursor_visible(true);
            }
        }
    }

    /// Start grabbing the keyboard if the session is up, the user has not
    /// given the keyboard back, and the window has the focus.
    fn grab_if_ready(&self) {
        if self.connected && !self.released && self.window.as_ref().is_some_and(|w| w.has_focus()) {
            self.grab.set_active(true);
        }
    }

    fn title(&self) -> String {
        let mut title = match &self.host {
            Some(host) => format!("VexDesk - {host}"),
            None => "VexDesk".to_owned(),
        };
        if self.released {
            title.push_str(" (keys released, click to capture)");
        }
        if let Some(notice) = &self.notice {
            title.push_str(" - ");
            title.push_str(notice);
        }
        title
    }

    fn update_title(&self) {
        if let Some(w) = &self.window {
            w.set_title(&self.title());
        }
    }

    fn release_keys(&mut self) {
        for keycode in std::mem::take(&mut self.pressed) {
            self.send(ClientMsg::Key {
                keycode,
                pressed: false,
            });
        }
    }

    /// Tell the session if the Windows keyboard layout has changed. Windows
    /// switches it on the window's thread, so it is read here.
    fn follow_layout(&self) {
        let now = layout::current();
        self.layout.send_if_modified(|klid| {
            let changed = *klid != now;
            if changed {
                *klid = now;
            }
            changed
        });
    }

    fn request_resize(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let scale = window.scale_factor();
        let key = (size.width, size.height, (scale * 1000.0) as u32);
        if size.width < 64 || size.height < 64 || self.last_resize == Some(key) {
            return;
        }
        self.last_resize = Some(key);
        self.send(ClientMsg::Resize {
            width: size.width,
            height: size.height,
            scale: scale as f32,
        });
    }
}

impl ApplicationHandler<UiEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(self.title())
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.fatal = Some(format!("cannot open a window: {e}"));
                event_loop.exit();
                return;
            }
        };
        match Gui::new(&window) {
            Ok(gui) => self.gui = Some(gui),
            Err(e) => {
                self.fatal = Some(format!("cannot draw into the window: {e:#}"));
                event_loop.exit();
                return;
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::Frame => {
                self.notified.store(false, Ordering::Release);
                let next = self.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(p) = next {
                    if let Some(gui) = &mut self.gui {
                        gui.set_picture(&p.bgra);
                    }
                    self.geometry = Some(p.geometry);
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            UiEvent::Cursor => {
                let shape = self
                    .cursor_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(shape) = shape {
                    self.show_cursor(event_loop, &shape);
                }
            }
            UiEvent::Connected { headless } => {
                self.headless = headless;
                tracing::info!(headless, "session up");
                // Tell the server the window's size, as the GTK viewer does.
                self.last_resize = None;
                self.request_resize();
                // Not before now: while ssh may still ask for a password the
                // user needs Alt+Tab to reach it, and a key sent before the
                // session is up goes nowhere.
                self.connected = true;
                self.grab_if_ready();
            }
            UiEvent::Notice(notice) => {
                if let Some(line) = &notice {
                    tracing::warn!("{line}");
                }
                self.notice = notice;
                self.update_title();
            }
            UiEvent::GrabReleased => {
                self.released = true;
                self.update_title();
                // A focus event queued before this may have turned the hook
                // back on.
                self.grab.set_active(false);
                // Keys now reach this window as ordinary input; they stay
                // local, and the ones already sent are let go.
                self.release_keys();
            }
            UiEvent::Closed(None) => event_loop.exit(),
            // The window stays open with the reason in it.
            UiEvent::Closed(Some(reason)) => {
                tracing::error!("{reason}");
                let host = self.host.as_deref().unwrap_or_default();
                self.message = Some(if self.connected {
                    format!("The session with {host} ended:\n{reason}")
                } else {
                    format!("Cannot connect to {host}:\n{reason}")
                });
                self.failed = true;
                self.connected = false;
                self.grab.set_active(false);
                self.pressed.clear();
                self.input = None;
                self.geometry = None;
                if let Some(gui) = &mut self.gui {
                    gui.clear_picture();
                }
                if let Some(w) = &self.window {
                    w.set_cursor(CursorIcon::Default);
                    w.set_cursor_visible(true);
                    w.request_redraw();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if let (Some(window), Some(gui)) = (&self.window, &mut self.gui) {
            if gui.on_window_event(window, &event) {
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                self.send(ClientMsg::Bye);
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.resize_due = Some(Instant::now() + RESIZE_SETTLE);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(true) => {
                tracing::debug!(
                    connected = self.connected,
                    released = self.released,
                    has_focus = self.window.as_ref().is_some_and(|w| w.has_focus()),
                    "window focused"
                );
                self.grab_if_ready();
            }
            WindowEvent::Focused(false) => {
                tracing::debug!("window unfocused");
                self.grab.set_active(false);
                self.release_keys();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(position);
                if let Some((x, y)) = self.to_remote(position) {
                    self.send(ClientMsg::PointerMotion { x, y });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if state == ElementState::Pressed && self.released {
                    self.released = false;
                    self.update_title();
                    self.grab_if_ready();
                }
                let Some(button) = keys::evdev_button(button) else {
                    return;
                };
                // The pointer may not have moved since the window opened.
                if let Some((x, y)) = self.cursor.and_then(|p| self.to_remote(p)) {
                    self.send(ClientMsg::PointerMotion { x, y });
                }
                self.send(ClientMsg::PointerButton {
                    button,
                    pressed: state == ElementState::Pressed,
                });
            }
            WindowEvent::MouseWheel { delta, phase, .. } => self.scroll(delta, phase),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                // Presses winit invents when focus returns are not the
                // user's; a held key repeats on the remote by itself.
                tracing::debug!(
                    key = ?event.physical_key,
                    state = ?event.state,
                    is_synthetic,
                    repeat = event.repeat,
                    released = self.released,
                    "window key"
                );
                if is_synthetic || event.repeat || self.released {
                    return;
                }
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                let Some(keycode) = keys::evdev_key(code) else {
                    return;
                };
                let pressed = event.state == ElementState::Pressed;
                let changed = if pressed {
                    self.pressed.insert(keycode)
                } else {
                    self.pressed.remove(&keycode)
                };
                if changed {
                    self.send(ClientMsg::Key { keycode, pressed });
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.follow_layout();
        if self.resize_due.is_some_and(|due| Instant::now() >= due) {
            self.resize_due = None;
            self.request_resize();
        }
        let repaint_at = self.gui.as_ref().and_then(|g| g.repaint_at);
        if repaint_at.is_some_and(|at| Instant::now() >= at) {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
        let repaint_at = repaint_at.filter(|&at| at > Instant::now());
        let focused = self.window.as_ref().is_some_and(|w| w.has_focus());
        let poll = focused.then(|| Instant::now() + LAYOUT_POLL);
        match self
            .resize_due
            .into_iter()
            .chain(poll)
            .chain(repaint_at)
            .min()
        {
            Some(at) => event_loop.set_control_flow(ControlFlow::WaitUntil(at)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

impl App {
    /// winit reports a wheel up as a positive `y`; the protocol, like GTK,
    /// counts scrolling down as positive.
    fn scroll(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        let (dx, dy, discrete) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (
                f64::from(x) * LINE_PX,
                -f64::from(y) * LINE_PX,
                Some((x, -y)),
            ),
            MouseScrollDelta::PixelDelta(p) => (p.x, -p.y, None),
        };
        let stop = phase == TouchPhase::Ended;
        for (axis, value, step) in [
            (Axis::Vertical, dy, discrete.map(|d| d.1)),
            (Axis::Horizontal, dx, discrete.map(|d| d.0)),
        ] {
            if value == 0.0 && !stop {
                continue;
            }
            self.send(ClientMsg::PointerAxis {
                axis,
                value,
                discrete: step.map(|s| s.signum() as i32),
                stop,
            });
        }
    }
}
