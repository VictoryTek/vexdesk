//! gliff for Windows: a window that shows a remote desktop served by
//! `gliff-server` over ssh, and sends the mouse and keyboard back.
//!
//! It opens with the address bar in the tab bar, or on the tab of the
//! Machine named on the command line, and connects again the Machines open
//! when it last closed. A launch while the app runs hands its Machine to
//! the open window and exits (see `instance.rs`). The Machines model
//! (`machines.rs`) owns the tabs and the config file; this file runs the
//! window and a worker per running Session. Background tabs keep streaming;
//! only the shown one gets the keys, the pointer and the local clipboard.
//!
//! The app has no console: logs go to a file (see `log.rs`) and errors show
//! in the tab. ssh runs with no console either, and asks for passwords in
//! the tab: ssh runs this same program as its `SSH_ASKPASS` helper (see
//! `askpass.rs`). Video is H.264 decoded on the CPU.

// No console window. Tests keep theirs, for their output.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod adwaita;
mod askpass;
mod clip;
mod cursor;
mod grab;
mod gui;
mod icon;
mod instance;
mod keys;
mod layout;
mod log;
mod machines;
mod net;
mod ssh;
mod touch;
mod update;
mod view;

use std::collections::{BTreeMap, HashSet};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use askpass::Question;
use clap::Parser;
use gliff_proto::{Axis, ClientMsg};
use gliff_transport::clipboard::progress::{Progress, State};
use gliff_transport::SshTarget;
use grab::{Grab, Hotkey, ReleaseHotkey};
use gui::{Action, Body, Gui, Scene};
use machines::{Machines, Status};
use net::{CursorSlot, Geometry, Slot, Stats, Ui, UiEvent};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

/// A scroll wheel notch is this many logical pixels, as in the GTK viewer.
const LINE_PX: f64 = 15.0;
/// A resize is sent once the window has stopped changing for this long.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);
/// How often a focused window looks for a keyboard layout switch that came
/// with no event of its own (keys under the grab go by the hook).
const LAYOUT_POLL: Duration = Duration::from_millis(500);

#[derive(Parser)]
#[command(
    version = update::VERSION_TEXT,
    about = "Show a remote desktop served by gliff-server over ssh"
)]
struct Cli {
    /// `user@host`, or an ssh config alias. Without it the address bar
    /// shows.
    host: Option<String>,
    /// Path of `gliff-server` on the remote machine.
    #[arg(long, default_value = "gliff-server")]
    server_bin: String,
    /// An extra argument for gliff-server (repeatable), e.g. `--server-arg=--headless`.
    #[arg(long = "server-arg", allow_hyphen_values = true)]
    server_args: Vec<String>,
    /// Keep the local pointer visible on a headless screen. It moves with no
    /// delay, and the remote pointer drawn into the picture trails it.
    #[arg(long)]
    show_local_pointer: bool,
    /// An extra argument for ssh (repeatable), e.g. `--ssh-arg=-J --ssh-arg=jump`.
    #[arg(long = "ssh-arg", allow_hyphen_values = true)]
    ssh_args: Vec<String>,
    /// Disable clipboard sharing in both directions for every tab.
    /// `clipboard = false` in config.toml does the same.
    #[arg(long)]
    no_clipboard: bool,
    /// Hotkey that gives the keyboard back to Windows while shortcuts are
    /// captured. Forms: a chord like `shift+escape`, `ctrl+alt+q` or
    /// `super+escape`; `double-<key>` for a double tap (e.g.
    /// `double-escape`); or `none` to disable. Click the screen to capture
    /// again.
    #[arg(long, default_value = "shift+escape")]
    release_hotkey: ReleaseHotkey,
}

fn main() -> ExitCode {
    // Started by ssh to ask for a password: no window, no log (opening it
    // would empty the app's).
    if let Some(endpoint) = std::env::var_os(askpass::ENDPOINT_VAR) {
        let prompt = std::env::args_os().nth(1).unwrap_or_default();
        return askpass::helper(endpoint, &prompt.to_string_lossy());
    }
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
    let cli = Cli::try_parse();
    // A launch while the app runs opens its Machine there instead. One that
    // only needs help or a usage line shows it itself.
    let listener = match &cli {
        Ok(cli) => match instance::claim(&instance::app_name(), cli.host.as_deref()) {
            Ok(instance::Claim::First(listener)) => Ok(Some(listener)),
            Ok(instance::Claim::Handed) => return Ok(ExitCode::SUCCESS),
            Err(e) => Err(e),
        },
        Err(_) => Ok(None),
    };
    // Not before: a launch that hands over would empty the running app's log.
    log::init();
    let listener = listener.unwrap_or_else(|e| {
        tracing::warn!("cannot reach or become the running app: {e}");
        None
    });
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;
    // winit's raw keyboard registration makes Windows skip the shortcut hook
    // while the window has focus, and the viewer has no use for device events.
    event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    let grab = {
        let proxy = event_loop.create_proxy();
        let release = cli.as_ref().map(|c| c.release_hotkey).unwrap_or_default();
        Grab::install(release, move |hotkey| {
            let _ = proxy.send_event(match hotkey {
                Hotkey::Release => AppEvent::GrabReleased,
                Hotkey::Fullscreen => AppEvent::ToggleFullscreen,
            });
        })
    };
    if let Some(listener) = listener {
        let proxy = event_loop.create_proxy();
        listener.serve(move |address| {
            let _ = proxy.send_event(AppEvent::Open(address));
        });
    }
    let (layout_tx, _) = tokio::sync::watch::channel(layout::current());

    let mut app = App {
        proxy: event_loop.create_proxy(),
        options: Options::default(),
        machines: Machines::load(machines::config_in(std::env::var_os("APPDATA"))),
        sessions: Vec::new(),
        next_id: 0,
        on_screen: None,
        grab_for: None,
        stopping: Vec::new(),
        window: None,
        gui: None,
        cursor: None,
        pressed: HashSet::new(),
        kept: HashSet::new(),
        wheel: (0, 0),
        finger: touch::Finger::default(),
        resize_due: None,
        usage: None,
        failed: false,
        fatal: None,
        grab,
        released: false,
        capture_hinted: false,
        layout: layout_tx,
        update: update::State::None,
        install: None,
    };
    match cli {
        Ok(cli) => {
            app.options = Options {
                server_bin: cli.server_bin,
                server_args: cli.server_args,
                ssh_args: cli.ssh_args,
                show_local_pointer: cli.show_local_pointer,
                share_clipboard: !cli.no_clipboard && app.machines.clipboard_shared(),
                release_hotkey: cli.release_hotkey,
            };
            if !app.options.share_clipboard {
                tracing::info!("clipboard sharing is off");
            }
            // Remembered Machines wait as tabs until one is clicked; only
            // one named on the command line connects at once, as on Linux.
            if let Some(host) = cli.host {
                app.connect(&host);
            }
            app.sync_shown();
            app.check_for_updates();
        }
        // No console to print to: the window shows what clap would have,
        // help and version included.
        Err(e) => {
            app.failed = e.use_stderr();
            app.usage = Some(e.render().to_string());
        }
    }

    event_loop.run_app(&mut app)?;
    // The window is gone: each worker sees its input close, says Bye and
    // ends. The hook holds a sender of its own, which would keep one open.
    app.grab.set_input(None);
    for session in &mut app.sessions {
        drop(session.input.take());
        // A password prompt still open gets no answer, so ssh gives up.
        session.asking = None;
    }
    for session in std::mem::take(&mut app.sessions) {
        let _ = session.worker.join();
        session.clip.shutdown();
    }
    for worker in app.stopping.drain(..) {
        let _ = worker.join();
    }
    if let Some(reason) = app.fatal {
        anyhow::bail!(reason);
    }
    // Last: the MSI cannot replace a running exe.
    if let Some(msi) = app.install {
        update::install_and_relaunch(&msi, app.options.share_clipboard)
            .context("cannot install the update")?;
    }
    Ok(if app.failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// How every Machine is reached, from the command line and the config.
#[derive(Default)]
struct Options {
    server_bin: String,
    server_args: Vec<String>,
    ssh_args: Vec<String>,
    show_local_pointer: bool,
    share_clipboard: bool,
    release_hotkey: ReleaseHotkey,
}

/// What reaches the window from other threads.
enum AppEvent {
    /// News from the Session with this id.
    Session(u64, UiEvent),
    /// The release hotkey was pressed: the keyboard is Windows' again.
    GrabReleased,
    /// F11 was pressed under the grab.
    ToggleFullscreen,
    /// A later launch, with the address it named: show that Machine's tab
    /// and come to the front.
    Open(Option<String>),
    /// News of a newer release of vexdesk.
    Update(update::Event),
}

/// A running Session's handles and what the window knows of it.
struct Session {
    /// Tells this Session's events from those of an earlier one with the
    /// same Machine.
    id: u64,
    machine: String,
    /// Closed (taken) to end the Session.
    input: Option<UnboundedSender<ClientMsg>>,
    slot: Slot,
    notified: Arc<AtomicBool>,
    /// The remote's newest cursor shape the window has not taken yet.
    cursor_slot: CursorSlot,
    worker: std::thread::JoinHandle<()>,
    clip: clip::ClipHandle,
    /// Whether its tab is on screen, which the clipboard follows.
    shown: watch::Sender<bool>,
    /// The tab's Cancel for its pastes in progress.
    cancel_paste: UnboundedSender<()>,
    /// Its pastes in progress that last long enough to show, by job id.
    pastes: BTreeMap<u32, Progress>,
    /// The geometry its newest picture taken was encoded under.
    geometry: Option<Geometry>,
    /// Its stats line until the first stats arrive.
    video: String,
    /// Its last second's stats, kept while its tab is in the background.
    stats: Option<Stats>,
    /// Its video already draws the remote cursor, so the window shows none
    /// of its own unless the server sends a usable shape or
    /// `--show-local-pointer` asks for both.
    headless: bool,
    /// The remote's cursor, shown while the pointer is over the picture.
    remote_cursor: Option<RemoteCursor>,
    /// The Session is up, so keys have somewhere to go.
    connected: bool,
    /// A line from the Session for the user (an unknown keyboard layout).
    notice: Option<String>,
    last_resize: Option<(u32, u32, u32)>,
    /// ssh's question waiting in the tab, and what is typed so far.
    asking: Option<(Question, String)>,
}

/// What the pointer looks like over the picture.
#[derive(Clone)]
enum RemoteCursor {
    Shape(CustomCursor),
    /// The video draws the cursor.
    Hidden,
    Arrow,
}

/// The look while the remote has given no usable cursor shape: the arrow,
/// except on a headless screen, whose video already draws the cursor.
fn shapeless(headless: bool, show_local_pointer: bool) -> RemoteCursor {
    if headless && !show_local_pointer {
        RemoteCursor::Hidden
    } else {
        RemoteCursor::Arrow
    }
}

/// Whether a pointer move has to set the look again: it crossed the picture's
/// edge, or it is back from outside the window (`was_over` is `None`), still
/// wearing the look it left with.
fn needs_new_look(was_over: Option<bool>, over: bool) -> bool {
    was_over != Some(over)
}

/// How a Session's worker ended by itself.
enum End {
    /// The connection ended, with the reason if it failed.
    Dropped(Option<String>),
    /// A server this viewer cannot work with, with why.
    Incompatible(String),
    /// The host ended the Session, with the server's words.
    ByHost(String),
    /// The screen asked for is not there.
    ScreenGone,
}

struct App {
    proxy: EventLoopProxy<AppEvent>,
    options: Options,
    machines: Machines,
    /// Every running Session, shown or in the background.
    sessions: Vec<Session>,
    next_id: u64,
    /// The Machine the window last showed: its Session has the pressed keys,
    /// the grab and the clipboard. `sync_shown` brings it up to the model.
    on_screen: Option<String>,
    /// The Session the shortcut hook sends keys to.
    grab_for: Option<u64>,
    /// Workers of stopped Sessions, sending their Bye, waited for at exit.
    stopping: Vec<std::thread::JoinHandle<()>>,
    window: Option<Arc<Window>>,
    gui: Option<Gui>,
    /// The pointer in window pixels, for the mapping to the remote.
    cursor: Option<PhysicalPosition<f64>>,
    /// Keys the shown Session believes are down, released when focus is lost
    /// or another tab is shown.
    pressed: HashSet<u32>,
    /// Buttons pressed off the picture (the tab bar, the paste box), whose
    /// releases are the window's too.
    kept: HashSet<u32>,
    /// Wheel travel short of a whole notch, across and down (see `notches`).
    wheel: (i32, i32),
    /// The finger on a touch screen that is the pointer.
    finger: touch::Finger,
    resize_due: Option<Instant>,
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
    /// The release hotkey's hint has shown, which it does once per window
    /// on the first grab, as on Linux.
    capture_hinted: bool,
    /// The window's Windows keyboard layout, which the Sessions follow.
    layout: watch::Sender<layout::Layout>,
    /// Where an update to vexdesk stands.
    update: update::State,
    /// The checked MSI to install once the app has ended.
    install: Option<std::path::PathBuf>,
}

impl App {
    /// The Session on screen, if it runs.
    fn shown_session(&self) -> Option<&Session> {
        let machine = self.on_screen.as_deref()?;
        self.sessions.iter().find(|s| s.machine == machine)
    }

    fn session_mut(&mut self, id: u64) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    /// Send to the Session on screen.
    fn send(&self, msg: ClientMsg) {
        if let Some(tx) = self.shown_session().and_then(|s| s.input.as_ref()) {
            let _ = tx.send(msg);
        }
    }

    /// Whether keys stay with the window: in the address bar, a menu or the
    /// update question.
    fn typing(&self) -> bool {
        self.confirming() || self.gui.as_ref().is_some_and(Gui::keys_local)
    }

    /// The update question is up, from the click that asks it, which is
    /// before the frame that shows it.
    fn confirming(&self) -> bool {
        self.update.confirming()
    }

    /// A running Session is on screen, so the picture, pointer and keys are
    /// its.
    fn on_session(&self) -> bool {
        self.shown_session().is_some()
    }

    fn redraw_soon(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// The window is fullscreen, however it got there or left.
    fn fullscreen(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|w| w.fullscreen().is_some())
    }

    /// Fullscreen on or off, from the toggle or F11.
    fn toggle_fullscreen(&self) {
        if let Some(w) = &self.window {
            let full = (!self.fullscreen()).then_some(Fullscreen::Borderless(None));
            w.set_fullscreen(full);
        }
    }

    /// Leave fullscreen if the shown tab, `machine`'s, is no longer tried,
    /// as the Linux Viewer does, so the whole screen does not stay on a dead
    /// stream. A drop that is retried leaves it be.
    fn leave_fullscreen_if_given_up(&self, machine: &str) {
        if self.machines.gave_up_on_shown(machine) {
            if let Some(w) = &self.window {
                w.set_fullscreen(None);
            }
        }
    }

    /// The tab bar's height in window pixels.
    fn tab_bar_px(&self) -> f64 {
        self.window.as_ref().map_or(0.0, |w| {
            (f64::from(gui::TAB_BAR) * w.scale_factor()).round()
        })
    }

    /// Where the picture may go, as its top edge and its size, in window
    /// pixels: below the tab bar, or in fullscreen the whole window.
    fn picture_area(&self) -> (f64, (u32, u32)) {
        let Some(w) = &self.window else {
            return (0.0, (0, 0));
        };
        let size = w.inner_size();
        let top = if self.fullscreen() {
            0.0
        } else {
            self.tab_bar_px()
        };
        (top, (size.width, size.height.saturating_sub(top as u32)))
    }

    /// How far down the tab bar covers the window, in window pixels: in
    /// fullscreen only while it is slid in.
    fn tab_bar_bottom(&self) -> f64 {
        if !self.fullscreen() || self.gui.as_ref().is_some_and(Gui::bar_shown) {
            self.tab_bar_px()
        } else {
            0.0
        }
    }

    /// Where the shown picture sits in the window, once one says how the
    /// stream is laid out.
    fn fit(&self) -> Option<view::Fit> {
        let g = self.shown_session()?.geometry?;
        let (top, area) = self.picture_area();
        let mut fit = view::fit(g.view, area)?;
        fit.y += top;
        Some(fit)
    }

    /// The window point as a remote pointer position, or `None` when the
    /// picture is not under it.
    fn to_remote(&self, p: PhysicalPosition<f64>) -> Option<(f64, f64)> {
        // While a tab's menu is open every click is the window's, as one
        // that only closes it must not reach the remote.
        if p.y < self.tab_bar_bottom()
            || self.confirming()
            || self.gui.as_ref().is_some_and(Gui::menu_open)
            || self.gui.as_ref().is_some_and(|g| g.on_paste_box(p.x, p.y))
        {
            return None;
        }
        let g = self.shown_session()?.geometry?;
        let fit = self.fit()?;
        Some(view::to_remote(&fit, g.stream, g.scale_milli, p.x, p.y))
    }

    /// Look for a newer release, if this build knows its own and the
    /// config does not say otherwise.
    fn check_for_updates(&self) {
        let Some(own) = update::own_version(update::STAMP) else {
            return;
        };
        if self.machines.checks_updates() {
            update::spawn_check(own, self.update_reporter());
        }
    }

    fn update_reporter(&self) -> impl Fn(update::Event) + Send + 'static {
        let proxy = self.proxy.clone();
        move |event| {
            let _ = proxy.send_event(AppEvent::Update(event));
        }
    }

    /// The update button: ask first, or, for an exe the MSI did not install,
    /// open the release's page.
    fn offer_update(&mut self) {
        let Some(offer) = self.update.offer() else {
            return;
        };
        if update::this_is_installed() {
            self.update.ask();
            self.grab.set_active(false);
            self.release_keys();
        } else {
            update::open_page(&offer.page());
        }
        self.redraw_soon();
    }

    fn update_event(&mut self, event_loop: &ActiveEventLoop, event: update::Event) {
        match event {
            update::Event::Offer(offer) => self.update = update::State::Offered(offer),
            update::Event::Progress(percent) => self.update.progress(percent),
            update::Event::Failed(reason) => self.update.failed(reason),
            update::Event::Ready(msi) => {
                self.install = Some(msi);
                self.quit(event_loop);
            }
        }
        self.redraw_soon();
    }

    /// Say Bye to every Session and end the app.
    fn quit(&self, event_loop: &ActiveEventLoop) {
        for s in &self.sessions {
            if let Some(tx) = &s.input {
                let _ = tx.send(ClientMsg::Bye);
            }
        }
        event_loop.exit();
    }

    /// Connect to `address`, from the address bar, the command line or a
    /// tab, and show its tab.
    fn connect(&mut self, address: &str) {
        if let Some(machine) = self.machines.connect(address) {
            self.start(machine);
        }
        self.sync_shown();
    }

    /// Start a Session for `machine`, whose tab the model has opened.
    fn start(&mut self, machine: String) {
        let mut target = SshTarget::new(machine.clone());
        target.server_bin = self.options.server_bin.clone();
        let screen = asked_screen(&self.options.server_args, self.machines.screen(&machine))
            .map(str::to_owned);
        target.server_args = server_args(&self.options.server_args, screen.as_deref());
        target.ssh_args = self.options.ssh_args.clone();
        let id = self.next_id;
        self.next_id += 1;
        let proxy = std::sync::Mutex::new(self.proxy.clone());
        let (ui, slot, notified, cursor_slot) = Ui::new(move |event| {
            let proxy = proxy.lock().unwrap_or_else(|e| e.into_inner());
            let _ = proxy.send_event(AppEvent::Session(id, event));
        });
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let (clip_events_tx, clip_events_rx) = tokio::sync::mpsc::unbounded_channel();
        let share = self.options.share_clipboard;
        let clip = if share {
            clip::start(clip_events_tx)
        } else {
            clip::off()
        };
        let (shown, shown_rx) = watch::channel(self.on_screen.as_deref() == Some(&*machine));
        let (cancel_paste, cancel_rx) = tokio::sync::mpsc::unbounded_channel();
        let link = net::ClipLink {
            events: clip_events_rx,
            win: clip.win.clone(),
            shown: shown_rx,
            cancel: cancel_rx,
            share,
        };
        let password = self.machines.password(&machine).map(str::to_owned);
        match net::spawn(
            target,
            password,
            ui,
            input_rx,
            link,
            self.layout.subscribe(),
            screen,
        ) {
            Ok(worker) => self.sessions.push(Session {
                id,
                machine,
                input: Some(input_tx),
                slot,
                notified,
                cursor_slot,
                worker,
                clip,
                shown,
                cancel_paste,
                pastes: BTreeMap::new(),
                geometry: None,
                video: String::new(),
                stats: None,
                headless: false,
                remote_cursor: None,
                connected: false,
                notice: None,
                last_resize: None,
                asking: None,
            }),
            Err(e) => {
                clip.shutdown();
                let reason = format!("Cannot connect to {machine}:\ncannot start: {e}");
                tracing::error!("{reason}");
                self.machines.set_status(&machine, Status::Failed(reason));
                self.leave_fullscreen_if_given_up(&machine);
            }
        }
    }

    /// End `machine`'s Session by the user's hand; its tab stays.
    fn stop(&mut self, machine: &str) {
        if !self.machines.stop(machine) {
            return;
        }
        self.say_bye(machine);
        self.sync_shown();
    }

    /// End `machine`'s running worker, if any, with a Bye.
    fn say_bye(&mut self, machine: &str) {
        if let Some(at) = self.sessions.iter().position(|s| s.machine == machine) {
            let session = self.sessions.remove(at);
            if let Some(tx) = &session.input {
                let _ = tx.send(ClientMsg::Bye);
            }
            self.drop_session(session, true);
        }
    }

    /// Remove `machine`'s tab, which is not running.
    fn forget(&mut self, machine: &str) {
        if self.machines.forget(machine) {
            self.sync_shown();
        }
    }

    /// The Session `id`'s worker has ended by itself: its tab shows why,
    /// and a dropped one is tried again in a while, until the retries are
    /// used up. An incompatible server, or a Session the host ended, is not
    /// tried again.
    fn ended(&mut self, id: u64, end: End) {
        let Some(at) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        let session = self.sessions.remove(at);
        let machine = &session.machine;
        let again = matches!(end, End::ScreenGone);
        match end {
            End::Dropped(reason) => {
                self.failed |= reason.is_some();
                let message = match reason {
                    Some(reason) if session.connected => {
                        format!("The session with {machine} ended:\n{reason}")
                    }
                    Some(reason) => format!("Cannot connect to {machine}:\n{reason}"),
                    None => format!("The session with {machine} ended."),
                };
                tracing::error!(machine, "{message}");
                self.machines.dropped(machine, message, Instant::now());
            }
            // The server's words alone, as in the Linux Viewer.
            End::Incompatible(message) => {
                self.failed = true;
                tracing::error!(machine, error = %message, "incompatible server");
                self.machines.incompatible(machine, message);
            }
            End::ByHost(message) => {
                tracing::info!(machine, %message, "session ended by the host");
                self.machines.ended_by_host(machine);
            }
            End::ScreenGone => self.machines.screen_gone(machine),
        }
        self.leave_fullscreen_if_given_up(machine);
        // A Machine that lost its screen starts again at once.
        let again = again.then(|| machine.clone());
        // The worker has nothing left to do but finish; it is not waited for.
        self.drop_session(session, false);
        if let Some(machine) = again {
            self.start(machine);
        }
        self.sync_shown();
    }

    /// Save the screen `machine` is to show, and start its running Session
    /// again to show it.
    fn choose_screen(&mut self, machine: &str, screen: Option<String>) {
        let asked = |app: &Self| {
            asked_screen(&app.options.server_args, app.machines.screen(machine)).map(str::to_owned)
        };
        let before = asked(self);
        // A `--server-arg` naming a screen leaves nothing to start again for.
        if !self.machines.choose_screen(machine, screen) || asked(self) == before {
            self.sync_shown();
            return;
        }
        self.say_bye(machine);
        self.machines.restart(machine);
        self.start(machine.to_owned());
        self.sync_shown();
    }

    /// Connect again the Machines whose wait is over.
    fn retry_due(&mut self) {
        for machine in self.machines.due(Instant::now()) {
            tracing::info!(machine, "reconnecting");
            self.start(machine);
        }
        // The shown one's new Session takes the grab's input.
        self.sync_shown();
    }

    /// Let go of a Session taken out of `sessions`: its keys, its input, its
    /// clipboard thread and its picture.
    fn drop_session(&mut self, mut session: Session, wait: bool) {
        if self.on_screen.as_deref() == Some(&*session.machine) {
            if let Some(tx) = &session.input {
                for keycode in self.pressed.drain() {
                    let _ = tx.send(ClientMsg::Key {
                        keycode,
                        pressed: false,
                    });
                }
            }
        }
        if self.grab_for == Some(session.id) {
            self.grab.set_input(None);
            self.grab_for = None;
        }
        drop(session.input.take());
        session.clip.shutdown();
        if wait {
            self.stopping.push(session.worker);
        }
        if let Some(gui) = &mut self.gui {
            gui.clear_picture(&session.machine);
        }
    }

    /// Bring the window up to the tab the model shows: the keys, the grab,
    /// the clipboard, the picture, the cursor and the title follow it.
    fn sync_shown(&mut self) {
        let now = self.machines.shown().map(str::to_owned);
        if now != self.on_screen {
            // Keys held down belong to the tab being left.
            self.release_keys();
            self.on_screen = now;
            for s in &self.sessions {
                let shown = self.on_screen.as_deref() == Some(&*s.machine);
                s.shown
                    .send_if_modified(|was| std::mem::replace(was, shown) != shown);
            }
            if let Some(id) = self.shown_session().map(|s| s.id) {
                self.take_frame(id);
            }
        }
        let shown = self.shown_session().map(|s| (s.id, s.input.clone()));
        if self.grab_for != shown.as_ref().map(|s| s.0) {
            self.grab_for = shown.as_ref().map(|s| s.0);
            self.grab.set_input(shown.and_then(|s| s.1));
        }
        self.grab_if_ready();
        self.show_cursor_at(self.cursor);
        self.update_title();
        self.redraw_soon();
    }

    /// Show Session `id`'s newest picture, if one waits.
    fn take_frame(&mut self, id: u64) {
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == id) else {
            return;
        };
        session.notified.store(false, Ordering::Release);
        let next = session
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(p) = next else {
            return;
        };
        if let Some(gui) = &mut self.gui {
            gui.set_picture(&session.machine, &p.bgra);
        }
        // The first picture puts the remote's cursor over it.
        if session.geometry.replace(p.geometry).is_none() {
            self.show_cursor_at(self.cursor);
        }
        self.redraw_soon();
    }

    fn redraw(&mut self) {
        let fit = self.fit();
        let view = self
            .shown_session()
            .and_then(|s| s.geometry)
            .map(|g| g.view);
        let fullscreen = self.fullscreen();
        // The shown Session's stats line, with the size of its picture.
        let stats = self.shown_session().map(|s| match &s.stats {
            Some(stats) => stats.line(s.geometry),
            None => s.video.clone(),
        });
        // The shown Session's newest paste, copied out: it is read while
        // the Session's question is borrowed.
        let paste: Option<Progress> = self
            .shown_session()
            .and_then(|s| s.pastes.values().next_back().cloned());
        let (Some(window), Some(gui)) = (&self.window, &mut self.gui) else {
            return;
        };
        let connecting;
        let shown = self.machines.shown();
        let asking = shown.and_then(|m| {
            let session = self.sessions.iter_mut().find(|s| s.machine == m)?;
            session.asking.as_mut()
        });
        let body = match (&self.usage, shown.and_then(|m| self.machines.status(m))) {
            (Some(usage), _) => Body::Message(usage),
            (None, Some(Status::Connecting | Status::Reconnecting { .. })) if asking.is_some() => {
                let (question, typed) = asking.expect("asking");
                Body::Password {
                    prompt: &question.prompt,
                    retry: question.retry,
                    typed,
                }
            }
            (None, None) => Body::Message("Not connected"),
            (None, Some(Status::Failed(message))) => Body::Message(message),
            (None, Some(Status::Reconnecting { attempt, reason })) => {
                connecting = format!("{reason}\nReconnecting… (attempt {attempt})");
                Body::Message(&connecting)
            }
            (None, Some(Status::Stopped)) => {
                Body::Message("Not connected. Click the tab to connect.")
            }
            (None, Some(Status::Connecting | Status::Connected)) => match fit.zip(view) {
                Some((fit, view)) => Body::Picture(fit, view),
                None => {
                    connecting = format!("Connecting to {}…", shown.unwrap_or_default());
                    Body::Message(&connecting)
                }
            },
        };
        let scene = Scene {
            tabs: self
                .machines
                .tabs()
                .map(|(m, status)| (m, status, self.machines.screen_menu(m)))
                .collect(),
            shown,
            paste: paste.as_ref(),
            stats: stats.as_deref(),
            fullscreen,
            update: &self.update,
            body,
        };
        let was_typing = gui.keys_local();
        let bar_was_shown = gui.bar_shown();
        let on_box = |gui: &Gui| self.cursor.is_some_and(|p| gui.on_paste_box(p.x, p.y));
        let was_on_box = on_box(gui);
        let menu_was_open = gui.menu_open();
        let action = gui.paint(window, scene);
        let typing = gui.keys_local();
        // The tab bar slid in or out, or the paste box came or went, under a
        // pointer that has not moved.
        if gui.bar_shown() != bar_was_shown
            || on_box(gui) != was_on_box
            || gui.menu_open() != menu_was_open
        {
            self.show_cursor_at(self.cursor);
        }
        // Keys for the address bar or an open menu stay out of the remote.
        if typing && !was_typing {
            self.grab.set_active(false);
            self.release_keys();
        }
        match action {
            Some(Action::Connect(address)) => self.connect(&address),
            Some(Action::Stop(machine)) => self.stop(&machine),
            Some(Action::Forget(machine)) => self.forget(&machine),
            Some(Action::Answer) => self.answer(),
            Some(Action::ChooseScreen { machine, screen }) => {
                self.choose_screen(&machine, screen);
            }
            Some(Action::Fullscreen) => self.toggle_fullscreen(),
            Some(Action::Update) => self.offer_update(),
            Some(Action::ConfirmUpdate) => {
                if let Some(offer) = self.update.confirm() {
                    update::spawn_download(offer, self.update_reporter());
                }
                self.redraw_soon();
            }
            Some(Action::CancelUpdate) => {
                self.update.cancel();
                self.redraw_soon();
            }
            Some(Action::Move {
                machine,
                target,
                after,
            }) => {
                self.machines.move_tab(&machine, &target, after);
            }
            Some(Action::CancelPaste(machine)) => {
                if let Some(s) = self.sessions.iter().find(|s| s.machine == machine) {
                    let _ = s.cancel_paste.send(());
                }
            }
            None => {}
        }
        if was_typing && !typing {
            self.grab_if_ready();
        }
    }

    /// Send what was typed in the shown tab to ssh, and keep it for the
    /// Session's next connect.
    fn answer(&mut self) {
        let Some(machine) = self.machines.shown().map(str::to_owned) else {
            return;
        };
        let Some(session) = self.sessions.iter_mut().find(|s| s.machine == machine) else {
            return;
        };
        let Some((question, typed)) = session.asking.take() else {
            return;
        };
        if question.answer.send(typed.clone()).is_ok() {
            self.machines.set_password(&machine, typed);
        }
        self.redraw_soon();
    }

    /// Keep Session `id`'s cursor shape, or the `shapeless` look for one that
    /// cannot be shown.
    fn take_cursor(&mut self, event_loop: &ActiveEventLoop, id: u64, shape: &cursor::CursorShape) {
        let custom = cursor::to_rgba(shape).and_then(|c| {
            CustomCursor::from_rgba(c.pixels, c.width, c.height, c.hot_x, c.hot_y).ok()
        });
        let show_local_pointer = self.options.show_local_pointer;
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.remote_cursor = Some(match custom {
            Some(source) => RemoteCursor::Shape(event_loop.create_custom_cursor(source)),
            None => shapeless(session.headless, show_local_pointer),
        });
        self.show_cursor_at(self.cursor);
    }

    /// The shown remote's cursor over the picture, the arrow anywhere else
    /// (the tab bar, a message).
    fn show_cursor_at(&self, p: Option<PhysicalPosition<f64>>) {
        let Some(w) = &self.window else {
            return;
        };
        let over_picture = p.is_none_or(|p| self.to_remote(p).is_some());
        let look = match self.shown_session().and_then(|s| s.remote_cursor.as_ref()) {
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

    /// Start grabbing the keyboard if the shown Session is up, the user has
    /// not given the keyboard back, the address bar is not in use, and the
    /// window has the focus.
    fn grab_if_ready(&mut self) {
        if self.shown_session().is_some_and(|s| s.connected)
            && !self.released
            && !self.typing()
            && self.window.as_ref().is_some_and(|w| w.has_focus())
        {
            // The keyboard starts going to the Session: its locks first.
            if !self.grab.is_active() {
                if let Some(locks) = keys::locks() {
                    self.send(locks);
                }
            }
            self.grab.set_active(true);
            if !self.capture_hinted {
                self.capture_hinted = true;
                if let Some(key) = self.options.release_hotkey.describe() {
                    self.show_hint(&format!("Shortcuts captured — {key} to release"));
                }
            }
        }
    }

    /// Show `text` at the bottom of the picture for a few seconds.
    fn show_hint(&mut self, text: &str) {
        if let Some(gui) = &mut self.gui {
            gui.show_hint(text);
        }
        self.redraw_soon();
    }

    fn title(&self) -> String {
        let mut title = match self.machines.shown() {
            Some(machine) => format!("VexDesk - {machine}"),
            None => "VexDesk".to_owned(),
        };
        let gone = self
            .machines
            .shown()
            .and_then(|m| self.machines.gone_notice(m));
        let notice = self.shown_session().and_then(|s| s.notice.as_deref());
        for notice in [gone, notice].into_iter().flatten() {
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
        // Part of a notch is no more the next Session's than a key is.
        self.wheel = (0, 0);
        for keycode in std::mem::take(&mut self.pressed) {
            self.send(ClientMsg::Key {
                keycode,
                pressed: false,
            });
        }
    }

    /// Tell the Sessions if the Windows keyboard layout has changed. Windows
    /// switches it on the window's thread, so it is read here.
    fn follow_layout(&self) {
        // Reading what a layout types takes many calls: only after a switch.
        if self.layout.borrow().klid != layout::klid() {
            self.layout.send_replace(layout::current());
        }
    }

    /// Tell every Session's server the size the picture may fill, so a tab
    /// switch finds its picture already fitted.
    fn request_resize(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let (_, (width, height)) = self.picture_area();
        let scale = window.scale_factor();
        let key = (width, height, (scale * 1000.0) as u32);
        if width < 64 || height < 64 {
            return;
        }
        for s in &mut self.sessions {
            if s.last_resize == Some(key) {
                continue;
            }
            s.last_resize = Some(key);
            if let Some(tx) = &s.input {
                let _ = tx.send(ClientMsg::Resize {
                    width,
                    height,
                    scale: scale as f32,
                });
            }
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let icon = icon::window_icon();
        let attributes = Window::default_attributes();
        // On Windows the window icon is only the small one (title bar);
        // the taskbar and Alt+Tab show the big one.
        #[cfg(windows)]
        let attributes = {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes.with_taskbar_icon(icon.clone())
        };
        let attributes = attributes
            .with_title(self.title())
            .with_window_icon(icon)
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

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let (id, event) = match event {
            AppEvent::Session(id, event) => (id, event),
            AppEvent::GrabReleased => {
                self.released = true;
                self.show_hint("Shortcuts released — click the screen to capture again");
                // A focus event queued before this may have turned the hook
                // back on.
                self.grab.set_active(false);
                // Keys now reach this window as ordinary input; they stay
                // local, and the ones already sent are let go.
                self.release_keys();
                return;
            }
            AppEvent::ToggleFullscreen => {
                self.toggle_fullscreen();
                return;
            }
            AppEvent::Update(event) => {
                self.update_event(event_loop, event);
                return;
            }
            AppEvent::Open(address) => {
                if let Some(address) = address {
                    self.connect(&address);
                }
                if let Some(w) = &self.window {
                    w.set_minimized(false);
                    w.focus_window();
                }
                return;
            }
        };
        match event {
            // A background tab's picture waits in its slot until shown.
            UiEvent::Frame => {
                if self.shown_session().is_some_and(|s| s.id == id) {
                    self.take_frame(id);
                }
            }
            UiEvent::Cursor => {
                let shape = self.session_mut(id).and_then(|s| {
                    s.cursor_slot
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                });
                if let Some(shape) = shape {
                    self.take_cursor(event_loop, id, &shape);
                }
            }
            UiEvent::Connected {
                headless,
                video,
                screens,
            } => {
                let show_local_pointer = self.options.show_local_pointer;
                let Some(session) = self.session_mut(id) else {
                    return;
                };
                session.headless = headless;
                // Before any shape arrives, as in the GTK viewer. The first
                // picture puts it over the window.
                session.remote_cursor = Some(shapeless(headless, show_local_pointer));
                session.video = video;
                session.stats = None;
                // Tell the server the window's size, as the GTK viewer does.
                session.last_resize = None;
                // Not before now: while ssh may still ask for a password the
                // user needs Alt+Tab to reach it, and a key sent before the
                // session is up goes nowhere.
                session.connected = true;
                let machine = session.machine.clone();
                self.machines.set_status(&machine, Status::Connected);
                self.machines.set_screens(&machine, screens);
                // The title may hold the line about a screen that is gone.
                self.update_title();
                tracing::info!(headless, machine, "session up");
                self.request_resize();
                self.grab_if_ready();
                self.redraw_soon();
            }
            UiEvent::Stats(stats) => {
                if let Some(session) = self.session_mut(id) {
                    session.stats = Some(stats);
                }
                if self.shown_session().is_some_and(|s| s.id == id) {
                    self.redraw_soon();
                }
            }
            UiEvent::Notice(notice) => {
                if let Some(line) = &notice {
                    tracing::warn!("{line}");
                }
                if let Some(session) = self.session_mut(id) {
                    session.notice = notice;
                }
                self.update_title();
            }
            UiEvent::Ask(question) => {
                if let Some(session) = self.session_mut(id) {
                    session.asking = Some((question, String::new()));
                }
                self.redraw_soon();
            }
            UiEvent::Transfer { id: job, progress } => {
                let Some(session) = self.session_mut(id) else {
                    return;
                };
                if let State::Failed(e) = &progress.state {
                    tracing::warn!(error = %e, "a paste failed");
                }
                if progress.is_final() {
                    session.pastes.remove(&job);
                } else {
                    session.pastes.insert(job, progress);
                }
                self.redraw_soon();
            }
            UiEvent::Closed(reason) => self.ended(id, End::Dropped(reason)),
            UiEvent::Incompatible(reason) => self.ended(id, End::Incompatible(reason)),
            UiEvent::EndedByHost(message) => self.ended(id, End::ByHost(message)),
            UiEvent::ScreenGone => self.ended(id, End::ScreenGone),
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
            WindowEvent::CloseRequested => self.quit(event_loop),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.resize_due = Some(Instant::now() + RESIZE_SETTLE);
                self.redraw_soon();
            }
            WindowEvent::Focused(true) => {
                tracing::debug!(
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
                if self.finger.drop_finger() {
                    self.pointer_button(MouseButton::Left, false);
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.pointer_moved(position),
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            WindowEvent::MouseInput { state, button, .. } => {
                self.pointer_button(button, state == ElementState::Pressed);
            }
            // The finger is the mouse's left button, wherever it is. egui
            // reads touches for the tab bar and the paste box itself.
            WindowEvent::Touch(touch) => {
                if let Some(act) = self.finger.on(touch.id, touch.phase) {
                    self.pointer_moved(touch.location);
                    match act {
                        touch::Act::Press => self.pointer_button(MouseButton::Left, true),
                        touch::Act::Move => {}
                        touch::Act::Release => self.pointer_button(MouseButton::Left, false),
                    }
                }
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
                // F11 is the fullscreen toggle and never the remote's. Under
                // the grab the hook takes it instead.
                if event.physical_key == PhysicalKey::Code(KeyCode::F11) {
                    if event.state == ElementState::Pressed && !event.repeat && !is_synthetic {
                        self.toggle_fullscreen();
                    }
                    return;
                }
                // Before the Session is up, keys are typed in the tab (a
                // password), not sent or logged.
                if !self.shown_session().is_some_and(|s| s.connected) {
                    return;
                }
                // Presses winit invents when focus returns are not the
                // user's. A held key's repeats are sent on, because the server
                // leaves repeating to the client (`client-repeat`).
                tracing::debug!(
                    key = ?event.physical_key,
                    state = ?event.state,
                    is_synthetic,
                    repeat = event.repeat,
                    released = self.released,
                    "window key"
                );
                if is_synthetic || self.released || self.typing() || !self.on_session() {
                    return;
                }
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                let Some(keycode) = keys::evdev_key(code) else {
                    return;
                };
                let pressed = event.state == ElementState::Pressed;
                // Caps Lock reaches the window though the grab has sent it.
                if pressed && self.grab.take_echo(keycode) {
                    return;
                }
                let changed = if pressed {
                    // A repeat is a press of a key already down.
                    self.pressed.insert(keycode) || (event.repeat && grab::repeats(keycode))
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
        if self
            .machines
            .next_retry()
            .is_some_and(|at| Instant::now() >= at)
        {
            self.retry_due();
        }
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
            .chain(self.machines.next_retry())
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
    fn pointer_moved(&mut self, position: PhysicalPosition<f64>) {
        let was_over = self.cursor.map(|p| self.to_remote(p).is_some());
        self.cursor = Some(position);
        let remote = self.to_remote(position);
        if let Some((x, y)) = remote {
            self.send(ClientMsg::PointerMotion { x, y });
        }
        if needs_new_look(was_over, remote.is_some()) {
            self.show_cursor_at(Some(position));
        }
    }

    /// A press or release of `button` where the pointer is.
    fn pointer_button(&mut self, button: MouseButton, pressed: bool) {
        let remote = self.cursor.and_then(|p| self.to_remote(p));
        if !self.on_session() {
            return;
        }
        let code = keys::evdev_button(button);
        if !forward_button(&mut self.kept, code, pressed, remote.is_some()) {
            return;
        }
        if pressed && self.released {
            self.released = false;
            self.grab_if_ready();
        }
        let Some(button) = code else {
            return;
        };
        // The pointer may not have moved since the window opened.
        if let Some((x, y)) = remote {
            self.send(ClientMsg::PointerMotion { x, y });
        }
        self.send(ClientMsg::PointerButton { button, pressed });
    }

    fn scroll(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        let (dx, dy, discrete) = travel(&mut self.wheel, delta);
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
                discrete: step,
                stop,
            });
        }
    }
}

/// The pixels right and down, and any whole wheel notches, that `delta`
/// scrolls. winit counts content moving right and down (a wheel tilted left,
/// or rolled up) as positive; the protocol, like GTK, the opposite. A
/// precision touchpad and a high-resolution wheel send parts of a notch,
/// which Windows does not tell from a wheel, so only whole notches are sent,
/// keeping the rest in `rest`.
fn travel(rest: &mut (i32, i32), delta: MouseScrollDelta) -> (f64, f64, Option<(i32, i32)>) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => {
            let x = -notches(&mut rest.0, x);
            let y = -notches(&mut rest.1, y);
            (f64::from(x) * LINE_PX, f64::from(y) * LINE_PX, Some((x, y)))
        }
        MouseScrollDelta::PixelDelta(p) => (-p.x, -p.y, None),
    }
}

/// The screen to name to the server: the saved one, unless a `--server-arg`
/// already says which screen to serve.
fn asked_screen<'a>(base: &[String], saved: Option<&'a str>) -> Option<&'a str> {
    let said = remote_words(base)
        .iter()
        .any(|a| a == "--headless" || a == "--output" || a.starts_with("--output="));
    saved.filter(|name| !said && net::is_screen_name(name))
}

/// The words gliff-server gets for `args`: ssh joins them with spaces, and
/// the remote shell splits the line again, taking out quotes and backslashes.
fn remote_words(args: &[String]) -> Vec<String> {
    let line = args.join(" ");
    let mut chars = line.chars();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            // A backslash before a newline takes both out.
            (None, '\\') => word.extend(chars.next().filter(|&c| c != '\n')),
            // Inside double quotes a backslash escapes only these.
            (Some('"'), '\\') => match chars.next() {
                Some('\n') => {}
                Some(next @ ('"' | '\\' | '$' | '`')) => word.push(next),
                next => word.extend([Some('\\'), next].into_iter().flatten()),
            },
            (None, c) if c.is_whitespace() => words.push(std::mem::take(&mut word)),
            (_, c) => word.push(c),
        }
    }
    words.push(word);
    words.retain(|w| !w.is_empty());
    words
}

/// gliff-server's arguments: the command line's, and `--output` for `screen`.
fn server_args(base: &[String], screen: Option<&str>) -> Vec<String> {
    let mut args = base.to_vec();
    if let Some(name) = screen {
        args.extend(["--output".to_owned(), name.to_owned()]);
    }
    args
}

/// The whole notches in `lines` more of wheel travel, keeping the rest in
/// `rest`, in the 120ths of a notch Windows counts in. Turning back drops
/// what the other way had left.
fn notches(rest: &mut i32, lines: f32) -> i32 {
    const NOTCH: i32 = 120;
    let travel = (lines * NOTCH as f32).round() as i32;
    if travel.signum() * rest.signum() < 0 {
        *rest = 0;
    }
    *rest += travel;
    let steps = *rest / NOTCH;
    *rest %= NOTCH;
    steps
}

/// Whether a press or release of `button` goes to the remote. Presses off
/// the picture (the tab bar, the paste box) are the window's, and so are
/// their releases; any other release goes, so no button stays down.
fn forward_button(
    kept: &mut HashSet<u32>,
    button: Option<u32>,
    pressed: bool,
    on_picture: bool,
) -> bool {
    if pressed {
        // A press that goes also drops a kept one whose release was missed.
        if let Some(b) = button {
            if on_picture {
                kept.remove(&b);
            } else {
                kept.insert(b);
            }
        }
        on_picture
    } else {
        !button.is_some_and(|b| kept.remove(&b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolling_right_and_down_is_positive_for_the_remote() {
        // winit counts content moving right and down as positive: the wheel
        // tilted left, or rolled up.
        let line = |x, y| travel(&mut (0, 0), MouseScrollDelta::LineDelta(x, y));
        assert_eq!(line(-1.0, -1.0), (LINE_PX, LINE_PX, Some((1, 1))));
        assert_eq!(line(1.0, 1.0), (-LINE_PX, -LINE_PX, Some((-1, -1))));
        let pixels = MouseScrollDelta::PixelDelta((-3.0, -5.0).into());
        assert_eq!(travel(&mut (0, 0), pixels), (3.0, 5.0, None));
    }

    #[test]
    fn the_local_pointer_is_kept_only_when_asked_for() {
        let cli = |args: &[&str]| Cli::try_parse_from(args).unwrap();
        assert!(!cli(&["vexdesk", "host"]).show_local_pointer);
        assert!(cli(&["vexdesk", "--show-local-pointer", "host"]).show_local_pointer);
    }

    #[test]
    fn only_a_headless_screen_hides_the_local_pointer_unless_asked_to_keep_it() {
        assert!(matches!(shapeless(true, false), RemoteCursor::Hidden));
        assert!(matches!(shapeless(true, true), RemoteCursor::Arrow));
        assert!(matches!(shapeless(false, false), RemoteCursor::Arrow));
        assert!(matches!(shapeless(false, true), RemoteCursor::Arrow));
    }

    #[test]
    fn the_look_is_set_again_on_reentry_and_edge_crossings() {
        // Back from outside, onto the tab bar or the picture.
        assert!(needs_new_look(None, false));
        assert!(needs_new_look(None, true));
        // Crossing the picture's edge.
        assert!(needs_new_look(Some(true), false));
        assert!(needs_new_look(Some(false), true));
        // Moving on one side of it.
        assert!(!needs_new_look(Some(true), true));
        assert!(!needs_new_look(Some(false), false));
    }

    #[test]
    fn a_button_pressed_off_the_picture_keeps_its_release() {
        let mut kept = HashSet::new();
        const LEFT: Option<u32> = Some(0x110);
        // Pressed on the paste box, released anywhere: neither goes.
        assert!(!forward_button(&mut kept, LEFT, true, false));
        assert!(!forward_button(&mut kept, LEFT, false, true));
        // Pressed on the picture: both go, even if released off it.
        assert!(forward_button(&mut kept, LEFT, true, true));
        assert!(forward_button(&mut kept, LEFT, false, false));
        // A release with no press seen still goes, so none stays down.
        assert!(forward_button(&mut kept, LEFT, false, true));
        // A kept press whose release was missed (the Session ended) does
        // not take the release of the next press that goes.
        assert!(!forward_button(&mut kept, LEFT, true, false));
        assert!(forward_button(&mut kept, LEFT, true, true));
        assert!(forward_button(&mut kept, LEFT, false, true));
    }

    #[test]
    fn a_saved_screen_is_named_on_the_servers_command_line() {
        let base = ["--low-bandwidth".to_owned()];
        let args = |base: &[String], saved| server_args(base, asked_screen(base, saved));
        assert_eq!(args(&base, None), ["--low-bandwidth"]);
        assert_eq!(
            args(&base, Some("DP-2")),
            ["--low-bandwidth", "--output", "DP-2"]
        );
        // The command line's own choice of screen wins.
        for said in [
            vec!["--headless"],
            vec!["--output=DP-1"],
            vec!["--output", "DP-1"],
            vec!["--output DP-1"],
            vec!["\"--output=DP-1\""],
            vec!["--out\\put=DP-1"],
            vec!["--out''put", "DP-1"],
            vec!["--out\\\nput=DP-1"],
            vec!["\"--out\\\nput=DP-1\""],
        ] {
            let said: Vec<String> = said.into_iter().map(str::to_owned).collect();
            assert_eq!(args(&said, Some("DP-2")), said);
        }
        // Words that only mention it are not that choice.
        let quoted = ["--instance='a --headless b'".to_owned()];
        assert_eq!(args(&quoted, Some("DP-2")).len(), 3);
        // A hand edit that is no screen name stays off ssh's command line.
        assert_eq!(args(&[], Some("DP-2; reboot")), Vec::<String>::new());
    }

    #[test]
    fn parts_of_a_notch_add_up_to_one_step() {
        let mut rest = 0;
        // A touchpad: eight messages of a quarter notch are two steps.
        let steps: Vec<i32> = (0..8).map(|_| notches(&mut rest, 0.25)).collect();
        assert_eq!(steps, [0, 0, 0, 1, 0, 0, 0, 1]);
        // Forty small parts, which a float sum would leave short of 1.0.
        let steps: i32 = (0..40).map(|_| notches(&mut rest, -3.0 / 120.0)).sum();
        assert_eq!(steps, -1);
        // An ordinary wheel: a step per notch, and two in one message.
        assert_eq!(notches(&mut rest, 1.0), 1);
        assert_eq!(notches(&mut rest, -2.0), -2);
        // Turning back drops what the other way had gathered.
        assert_eq!(notches(&mut rest, 0.75), 0);
        assert_eq!(notches(&mut rest, -0.5), 0);
        assert_eq!(notches(&mut rest, -0.5), -1);
    }
}
