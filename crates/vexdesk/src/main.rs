//! gliff for Windows: a window that shows a remote desktop served by
//! `gliff-server` over ssh, and sends the mouse and keyboard back.
//!
//! It opens on a start screen with an address bar, or on the tab of the
//! Machine named on the command line. The Machines model (`machines.rs`)
//! owns the tabs and the config file; this file runs the window and the one
//! Session's worker.
//!
//! The app has no console: logs go to a file (see `log.rs`) and errors show
//! in the tab. ssh runs with no console either, so until the password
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
mod machines;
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
use gui::{Action, Body, Gui, Scene};
use machines::{Machines, Status};
use net::{CursorSlot, Geometry, Slot, Ui, UiEvent};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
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
    /// `user@host`, or an ssh config alias. Without it the start screen
    /// shows.
    host: Option<String>,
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
    let grab = {
        let proxy = event_loop.create_proxy();
        Grab::install(move || {
            let _ = proxy.send_event(UiEvent::GrabReleased);
        })
    };
    let (layout_tx, _) = tokio::sync::watch::channel(layout::current());

    let mut app = App {
        proxy: event_loop.create_proxy(),
        options: Options::default(),
        machines: Machines::load(machines::config_in(std::env::var_os("APPDATA"))),
        session: None,
        headless: false,
        window: None,
        gui: None,
        geometry: None,
        cursor: None,
        remote_cursor: None,
        pressed: HashSet::new(),
        resize_due: None,
        last_resize: None,
        usage: None,
        failed: false,
        fatal: None,
        grab,
        released: false,
        connected: false,
        notice: None,
        layout: layout_tx,
    };
    match Cli::try_parse() {
        Ok(cli) => {
            app.options = Options {
                server_bin: cli.server_bin,
                server_args: cli.server_args,
                ssh_args: cli.ssh_args,
            };
            if let Some(host) = cli.host {
                app.connect(&host);
            }
        }
        // No console to print to: the window shows what clap would have,
        // help and version included.
        Err(e) => {
            app.failed = e.use_stderr();
            app.usage = Some(e.render().to_string());
        }
    }

    event_loop.run_app(&mut app)?;
    // The window is gone: the worker sees its input close, says Bye and ends.
    // The hook holds a sender of its own, which would keep it open.
    app.grab.set_input(None);
    if let Some(mut session) = app.session.take() {
        drop(session.input.take());
        let _ = session.worker.join();
        session.clip.shutdown();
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

/// How every Machine is reached, from the command line.
#[derive(Default)]
struct Options {
    server_bin: String,
    server_args: Vec<String>,
    ssh_args: Vec<String>,
}

/// The running Session's handles.
struct Session {
    machine: String,
    /// Closed (taken) to end the Session.
    input: Option<UnboundedSender<ClientMsg>>,
    slot: Slot,
    notified: Arc<AtomicBool>,
    /// The remote's newest cursor shape the window has not taken yet.
    cursor_slot: CursorSlot,
    worker: std::thread::JoinHandle<()>,
    clip: clip::ClipHandle,
}

/// What the pointer looks like over the picture.
#[derive(Clone)]
enum RemoteCursor {
    Shape(CustomCursor),
    /// The video draws the cursor.
    Hidden,
    Arrow,
}

struct App {
    proxy: EventLoopProxy<UiEvent>,
    options: Options,
    machines: Machines,
    session: Option<Session>,
    /// The session's video already draws the remote cursor, so the window
    /// shows none of its own unless the server sends a usable shape.
    headless: bool,
    window: Option<Arc<Window>>,
    gui: Option<Gui>,
    /// The geometry the picture on screen was encoded under.
    geometry: Option<Geometry>,
    /// The pointer in window pixels, for the mapping to the remote.
    cursor: Option<PhysicalPosition<f64>>,
    /// The remote's cursor, shown while the pointer is over the picture.
    remote_cursor: Option<RemoteCursor>,
    /// Keys the remote believes are down, released when focus is lost.
    pressed: HashSet<u32>,
    resize_due: Option<Instant>,
    last_resize: Option<(u32, u32, u32)>,
    /// What the command line was missing, shown instead of everything else.
    usage: Option<String>,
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
        if let Some(tx) = self.session.as_ref().and_then(|s| s.input.as_ref()) {
            let _ = tx.send(msg);
        }
    }

    /// The running Session's Machine is on screen, so the picture, pointer
    /// and keys are its.
    fn on_session(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| self.machines.shown() == Some(s.machine.as_str()))
    }

    /// Where the picture may go: the window below the tab bar, as its top
    /// edge and its size, in window pixels.
    fn picture_area(&self) -> (f64, (u32, u32)) {
        let Some(w) = &self.window else {
            return (0.0, (0, 0));
        };
        let size = w.inner_size();
        let top = if self.machines.tabs().next().is_some() {
            (f64::from(gui::TAB_BAR) * w.scale_factor()).round()
        } else {
            0.0
        };
        (top, (size.width, size.height.saturating_sub(top as u32)))
    }

    /// Where the picture sits in the window, once one says how the stream
    /// is laid out.
    fn fit(&self) -> Option<view::Fit> {
        let g = self.geometry?;
        let (top, area) = self.picture_area();
        let mut fit = view::fit(g.view, area)?;
        fit.y += top;
        Some(fit)
    }

    /// The window point as a remote pointer position, or `None` when the
    /// picture is not under it.
    fn to_remote(&self, p: PhysicalPosition<f64>) -> Option<(f64, f64)> {
        if !self.on_session() || p.y < self.picture_area().0 {
            return None;
        }
        let g = self.geometry?;
        let fit = self.fit()?;
        Some(view::to_remote(&fit, g.stream, g.scale_milli, p.x, p.y))
    }

    /// Connect to `address`, from the address bar, the command line or a
    /// tab, and show its tab.
    fn connect(&mut self, address: &str) {
        let Some(machine) = self.machines.connect(address) else {
            self.update_title();
            return;
        };
        self.start(machine);
        self.update_title();
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Start a Session for `machine`, whose tab the model has opened.
    fn start(&mut self, machine: String) {
        let mut target = SshTarget::new(machine.clone());
        target.server_bin = self.options.server_bin.clone();
        target.server_args = self.options.server_args.clone();
        target.ssh_args = self.options.ssh_args.clone();
        let (ui, slot, notified, cursor_slot) = Ui::new(self.proxy.clone());
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (clip_events_tx, clip_events_rx) = tokio::sync::mpsc::unbounded_channel();
        let clip = clip::start(clip_events_tx);
        let link = net::ClipLink {
            events: clip_events_rx,
            win: clip.win.clone(),
        };
        match net::spawn(target, ui, input_rx, link, self.layout.subscribe()) {
            Ok(worker) => {
                self.grab.set_input(Some(input_tx.clone()));
                self.session = Some(Session {
                    machine,
                    input: Some(input_tx),
                    slot,
                    notified,
                    cursor_slot,
                    worker,
                    clip,
                });
            }
            Err(e) => {
                clip.shutdown();
                let reason = format!("Cannot connect to {machine}:\ncannot start: {e}");
                tracing::error!("{reason}");
                self.machines.set_status(&machine, Status::Failed(reason));
            }
        }
    }

    /// The Session's worker has ended: its tab keeps the reason.
    fn ended(&mut self, reason: Option<String>) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        let machine = &session.machine;
        let reason_given = reason.is_some();
        let message = match reason {
            Some(reason) if self.connected => {
                format!("The session with {machine} ended:\n{reason}")
            }
            Some(reason) => format!("Cannot connect to {machine}:\n{reason}"),
            None => format!("The session with {machine} ended."),
        };
        tracing::error!("{message}");
        self.machines.set_status(machine, Status::Failed(message));
        self.failed |= reason_given;
        self.connected = false;
        self.grab.set_input(None);
        drop(session.input.take());
        // The worker has nothing left to do but finish; it is not waited for.
        session.clip.shutdown();
        self.pressed.clear();
        self.geometry = None;
        self.headless = false;
        self.notice = None;
        self.remote_cursor = None;
        if let Some(gui) = &mut self.gui {
            gui.clear_picture();
        }
        self.show_cursor_at(self.cursor);
        self.update_title();
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn redraw(&mut self) {
        let fit = self.fit();
        let (Some(window), Some(gui)) = (&self.window, &mut self.gui) else {
            return;
        };
        let connecting;
        let shown = self.machines.shown();
        let body = match (&self.usage, shown.and_then(|m| self.machines.status(m))) {
            (Some(usage), _) => Body::Message(usage),
            (None, None) => Body::Start,
            (None, Some(Status::Failed(message))) => Body::Message(message),
            (None, Some(_)) => match fit {
                Some(fit) => Body::Picture(fit),
                None => {
                    connecting = format!("Connecting to {}…", shown.unwrap_or_default());
                    Body::Message(&connecting)
                }
            },
        };
        let scene = Scene {
            tabs: self.machines.tabs().collect(),
            shown,
            // One Session at a time, for now.
            add: !self.machines.running(),
            body,
        };
        let action = gui.paint(window, scene);
        match action {
            Some(Action::Connect(address)) => self.connect(&address),
            Some(Action::StartScreen) => {
                self.release_keys();
                self.grab.set_active(false);
                self.machines.show(None);
                self.update_title();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            None => {}
        }
    }

    /// Show the remote's cursor over the picture. A shape that cannot be
    /// shown gives the ordinary arrow, or no cursor when the video carries it.
    fn take_cursor(&mut self, event_loop: &ActiveEventLoop, shape: &cursor::CursorShape) {
        let custom = cursor::to_rgba(shape).and_then(|c| {
            CustomCursor::from_rgba(c.pixels, c.width, c.height, c.hot_x, c.hot_y).ok()
        });
        self.remote_cursor = Some(match custom {
            Some(source) => RemoteCursor::Shape(event_loop.create_custom_cursor(source)),
            None if self.headless => RemoteCursor::Hidden,
            None => RemoteCursor::Arrow,
        });
        self.show_cursor_at(self.cursor);
    }

    /// The remote's cursor over the picture, the arrow anywhere else (the
    /// tab bar, the start screen).
    fn show_cursor_at(&self, p: Option<PhysicalPosition<f64>>) {
        let Some(w) = &self.window else {
            return;
        };
        let over_picture = p.is_none_or(|p| self.to_remote(p).is_some());
        let look = match &self.remote_cursor {
            Some(look) if over_picture => look.clone(),
            _ => RemoteCursor::Arrow,
        };
        match look {
            RemoteCursor::Shape(c) => {
                w.set_cursor(c);
                w.set_cursor_visible(true);
            }
            RemoteCursor::Hidden => w.set_cursor_visible(false),
            RemoteCursor::Arrow => {
                w.set_cursor(CursorIcon::Default);
                w.set_cursor_visible(true);
            }
        }
    }

    /// Start grabbing the keyboard if the session is up and on screen, the
    /// user has not given the keyboard back, and the window has the focus.
    fn grab_if_ready(&self) {
        if self.connected
            && self.on_session()
            && !self.released
            && self.window.as_ref().is_some_and(|w| w.has_focus())
        {
            self.grab.set_active(true);
        }
    }

    fn title(&self) -> String {
        let mut title = match self.machines.shown() {
            Some(machine) => format!("VexDesk - {machine}"),
            None => "VexDesk".to_owned(),
        };
        if self.released && self.on_session() {
            title.push_str(" (keys released, click to capture)");
        }
        if let Some(notice) = self.notice.as_ref().filter(|_| self.on_session()) {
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

    /// Tell the server the size the picture may fill.
    fn request_resize(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let (_, (width, height)) = self.picture_area();
        let scale = window.scale_factor();
        let key = (width, height, (scale * 1000.0) as u32);
        if width < 64 || height < 64 || self.last_resize == Some(key) {
            return;
        }
        self.last_resize = Some(key);
        self.send(ClientMsg::Resize {
            width,
            height,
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
                let Some(session) = &self.session else {
                    return;
                };
                session.notified.store(false, Ordering::Release);
                let next = session
                    .slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(p) = next {
                    if let Some(gui) = &mut self.gui {
                        gui.set_picture(&p.bgra);
                    }
                    // The first picture puts the remote's cursor over it.
                    if self.geometry.replace(p.geometry).is_none() {
                        self.show_cursor_at(self.cursor);
                    }
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            UiEvent::Cursor => {
                let shape = self.session.as_ref().and_then(|s| {
                    s.cursor_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                });
                if let Some(shape) = shape {
                    self.take_cursor(event_loop, &shape);
                }
            }
            UiEvent::Connected { headless } => {
                let Some(session) = &self.session else {
                    return;
                };
                self.machines
                    .set_status(&session.machine.clone(), Status::Connected);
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
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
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
            UiEvent::Closed(reason) => self.ended(reason),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if let (Some(window), Some(gui)) = (&self.window, &mut self.gui) {
            // egui-winit asks for a repaint after every redraw too, which
            // would draw forever; egui's own repaint requests come from
            // `paint`.
            if gui.on_window_event(window, &event) && event != WindowEvent::RedrawRequested {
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
                let was_over = self.cursor.and_then(|p| self.to_remote(p)).is_some();
                self.cursor = Some(position);
                let remote = self.to_remote(position);
                if let Some((x, y)) = remote {
                    self.send(ClientMsg::PointerMotion { x, y });
                }
                if was_over != remote.is_some() {
                    self.show_cursor_at(Some(position));
                }
            }
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            WindowEvent::MouseInput { state, button, .. } => {
                // Presses off the picture (the tab bar) are the window's;
                // a release always goes, so no button stays down.
                let pressed = state == ElementState::Pressed;
                let remote = self.cursor.and_then(|p| self.to_remote(p));
                if !self.on_session() || (pressed && remote.is_none()) {
                    return;
                }
                if pressed && self.released {
                    self.released = false;
                    self.update_title();
                    self.grab_if_ready();
                }
                let Some(button) = keys::evdev_button(button) else {
                    return;
                };
                // The pointer may not have moved since the window opened.
                if let Some((x, y)) = remote {
                    self.send(ClientMsg::PointerMotion { x, y });
                }
                self.send(ClientMsg::PointerButton { button, pressed });
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                if self.cursor.and_then(|p| self.to_remote(p)).is_some() {
                    self.scroll(delta, phase);
                }
            }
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
                if is_synthetic || event.repeat || self.released || !self.on_session() {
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
