//! The window's drawing: egui on wgpu, inside the app's own winit loop (ADR
//! 0001), with the remote picture as a wgpu texture.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use egui::{Color32, Pos2, Rect, ViewportId};
use egui_wgpu::winit::Painter;
use egui_wgpu::{RendererOptions, SurfaceConfig, WgpuConfiguration, WgpuSetup};
use gliff_sw::BgraFrame;
use gliff_transport::clipboard::progress::{describe, Progress};
use winit::event::WindowEvent;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::Window;

use crate::adwaita::{self, alpha, Mark, Palette};
use crate::machines::{ScreenMenu, Status};
use crate::update;
use crate::view::{self, Fit};

/// The tab bar's height, in logical pixels. The picture goes below it.
pub const TAB_BAR: f32 = 32.0;
/// In fullscreen the pointer this close to the top brings the tab bar in,
/// in logical pixels, as on Linux.
const EDGE: f32 = 2.0;
/// And this far below the bar takes it away.
const LEAVE_MARGIN: f32 = 8.0;
/// The tab bar's slide, in seconds: GTK's revealer.
const SLIDE: f32 = 0.25;
/// How long a capture hint shows, as on Linux.
const HINT_FOR: Duration = Duration::from_millis(2500);
/// The end of that, over which it fades out.
const HINT_FADE: Duration = Duration::from_millis(400);

/// What the window shows: the tab bar, with the address bar, over the body.
pub struct Scene<'a> {
    /// Each tab's Machine, its state and its screen menu.
    pub tabs: Vec<(&'a str, &'a Status, ScreenMenu)>,
    /// The tab on screen, if any.
    pub shown: Option<&'a str>,
    /// The shown Machine's newest paste in progress, over its picture.
    pub paste: Option<&'a Progress>,
    /// The shown Machine's stats line, over its picture while stats are on.
    pub stats: Option<&'a str>,
    /// The window is fullscreen: the tab bar hides and slides in over the
    /// picture at the top edge.
    pub fullscreen: bool,
    /// Where an update to vexdesk stands.
    pub update: &'a update::State,
    pub body: Body<'a>,
}

pub enum Body<'a> {
    /// The shown Machine's picture, filling this part of the window (window
    /// pixels), and the size of the remote's view.
    Picture(Fit, (u32, u32)),
    /// A line for the user: connecting, or why the connection failed.
    Message(&'a str),
    /// ssh's question (a password), with what is typed so far.
    Password {
        prompt: &'a str,
        /// The last answer was wrong.
        retry: bool,
        typed: &'a mut String,
    },
}

/// What the user asked for in this frame.
pub enum Action {
    /// Connect to this address, or show (and retry) its tab.
    Connect(String),
    /// End this Machine's Session, keeping its tab.
    Stop(String),
    /// Remove this Machine's tab, which is not running.
    Forget(String),
    /// Send what is typed to the shown tab's ssh.
    Answer,
    /// Stop this Machine's pastes in progress.
    CancelPaste(String),
    /// Move the `machine` tab to just before `target`'s, or after it.
    Move {
        machine: String,
        target: String,
        after: bool,
    },
    /// Fullscreen on or off.
    Fullscreen,
    /// The update button.
    Update,
    /// Yes, or no, to the question the update button asks.
    ConfirmUpdate,
    CancelUpdate,
    /// Mirror this screen of `machine`, or its default with `None`.
    ChooseScreen {
        machine: String,
        screen: Option<String>,
    },
}

/// egui's context, its winit input state and its wgpu painter, for the one
/// window.
pub struct Gui {
    ctx: egui::Context,
    state: egui_winit::State,
    painter: Painter,
    /// Each Machine's latest picture, so a tab switch shows it at once.
    video: HashMap<String, Video>,
    /// What is typed in the address bar.
    address: String,
    /// The address bar had the keyboard focus in the last frame.
    typing: bool,
    /// The modifier keys held now.
    modifiers: ModifiersState,
    /// The stats toggle is on.
    show_stats: bool,
    /// The tab bar is in place: always out of fullscreen, and in it while
    /// slid in.
    bar_shown: bool,
    /// The note at the bottom of the picture, while it shows.
    hint: Option<Hint>,
    /// The paste box over the picture in the last frame, whose clicks are
    /// the window's.
    paste_box: Option<Rect>,
    /// A tab's screen menu, or the update question, was open in the last
    /// frame.
    menu_open: bool,
    /// When egui asked to be drawn again, if it did.
    pub repaint_at: Option<Instant>,
}

/// A note for the user at the bottom of the picture, and when it was given.
struct Hint {
    text: String,
    since: Instant,
}

/// Show `text` from `now` in place of any older hint, whose time then no
/// longer counts.
fn show_hint(slot: &mut Option<Hint>, text: &str, now: Instant) {
    *slot = Some(Hint {
        text: text.to_owned(),
        since: now,
    });
}

/// The hint showing at `now`, and how long it has left. One whose time is up
/// is gone.
fn hint_at(slot: &mut Option<Hint>, now: Instant) -> Option<(&str, Duration)> {
    let since = slot.as_ref()?.since;
    match (since + HINT_FOR).checked_duration_since(now) {
        Some(left) if !left.is_zero() => Some((&slot.as_ref()?.text, left)),
        _ => {
            *slot = None;
            None
        }
    }
}

/// How opaque a hint with `left` to go is: whole, then fading out over its
/// last moments.
fn hint_opacity(left: Duration) -> f32 {
    (left.as_secs_f32() / HINT_FADE.as_secs_f32()).min(1.0)
}

/// The texture the remote picture is uploaded into.
struct Video {
    texture: wgpu::Texture,
    /// `texture` sampled smoothly, and nearest for a whole-number zoom.
    smooth: egui::TextureId,
    sharp: egui::TextureId,
}

impl Gui {
    /// Pick a graphics adapter for `window` and set egui up on it.
    pub fn new(window: &Arc<Window>) -> Result<Self> {
        let ctx = egui::Context::default();
        // Ctrl+plus and Ctrl+minus belong to the remote.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        adwaita::install(&ctx);
        let mut config = WgpuConfiguration {
            // Each remote frame on screen as soon as it can be, not queued.
            surface: SurfaceConfig::LOW_LATENCY,
            ..WgpuConfiguration::default()
        };
        if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
            // Showing a picture needs no discrete GPU woken up.
            setup.power_preference =
                wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower);
        }
        // wgpu's setup is async; a bare runtime runs it to the end here.
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        let transparent = false;
        let mut painter = rt.block_on(Painter::new(
            ctx.clone(),
            config,
            transparent,
            RendererOptions::default(),
        ));
        rt.block_on(painter.set_window(ViewportId::ROOT, Some(window.clone())))
            .context("no graphics adapter can draw into the window")?;
        let state = egui_winit::State::new(
            ctx.clone(),
            ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            window.theme(),
            painter.max_texture_side(),
        );
        Ok(Self {
            ctx,
            state,
            painter,
            video: HashMap::new(),
            address: String::new(),
            typing: false,
            modifiers: ModifiersState::empty(),
            show_stats: false,
            bar_shown: false,
            hint: None,
            paste_box: None,
            menu_open: false,
            repaint_at: None,
        })
    }

    /// Show `text` at the bottom of the picture for a few seconds, in place
    /// of any hint showing.
    pub fn show_hint(&mut self, text: &str) {
        show_hint(&mut self.hint, text, Instant::now());
    }

    /// Let egui see a window event (size, scale, theme, focus, pointer).
    /// True when the window should be drawn again.
    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent) -> bool {
        if let WindowEvent::Resized(size) = event {
            if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            {
                self.painter.on_window_resized(ViewportId::ROOT, w, h);
            }
        }
        if let WindowEvent::ModifiersChanged(mods) = event {
            self.modifiers = mods.state();
        }
        // With no text on the clipboard egui-winit pastes a picture, and
        // reading the remote's delayed picture would fetch it with the window
        // stuck: a paste key then pastes nothing.
        if let WindowEvent::KeyboardInput { event: key, .. } = event {
            if key.state.is_pressed()
                && self.state.clipboard_shortcuts()
                && is_paste_key(&key.logical_key, key.physical_key, self.modifiers)
                && !clipboard_has_text()
            {
                return false;
            }
        }
        self.state.on_window_event(window, event).repaint
    }

    /// Upload `machine`'s decoded picture for the next draw.
    pub fn set_picture(&mut self, machine: &str, frame: &BgraFrame) {
        let Some(rs) = self.painter.render_state() else {
            return;
        };
        let (w, h) = (frame.width, frame.height);
        let len = w as usize * h as usize * 4;
        if w == 0 || h == 0 || frame.pixels.len() < len {
            return;
        }
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let old = self.video.get(machine);
        if old.is_none_or(|v| v.texture.size() != size) {
            // BGRA in gamma space, as egui expects of a native texture.
            let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("vexdesk picture"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut renderer = rs.renderer.write();
            // One id for each way of sampling; `paint` picks by the zoom.
            let old = self.video.remove(machine);
            let mut register = |filter, old: Option<egui::TextureId>| match old {
                Some(id) => {
                    renderer.update_egui_texture_from_wgpu_texture(&rs.device, &view, filter, id);
                    id
                }
                None => renderer.register_native_texture(&rs.device, &view, filter),
            };
            let video = Video {
                smooth: register(wgpu::FilterMode::Linear, old.as_ref().map(|v| v.smooth)),
                sharp: register(wgpu::FilterMode::Nearest, old.as_ref().map(|v| v.sharp)),
                texture,
            };
            self.video.insert(machine.to_owned(), video);
        }
        let Some(video) = self.video.get(machine) else {
            return;
        };
        rs.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &video.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.pixels[..len],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            size,
        );
    }

    /// Whether the fullscreen tab bar is slid in over the picture, so the
    /// pointer there is the window's. Out of fullscreen it means nothing.
    pub fn bar_shown(&self) -> bool {
        self.bar_shown
    }

    /// Whether the window point (`x`, `y`, in window pixels) is on the
    /// paste box, so it is not the remote's.
    pub fn on_paste_box(&self, x: f64, y: f64) -> bool {
        let ppp = f64::from(self.ctx.pixels_per_point());
        self.paste_box
            .is_some_and(|r| r.contains(Pos2::new((x / ppp) as f32, (y / ppp) as f32)))
    }

    /// Whether keys are the window's and not the remote's: typed in the
    /// address bar, or while a tab's menu or the update question is open
    /// (Escape closes it).
    pub fn keys_local(&self) -> bool {
        self.typing || self.menu_open
    }

    /// Whether a tab's screen menu or the update question is open, so the
    /// pointer is the window's.
    pub fn menu_open(&self) -> bool {
        self.menu_open
    }

    /// Drop `machine`'s picture, when the session that sent it is over.
    pub fn clear_picture(&mut self, machine: &str) {
        if let (Some(video), Some(rs)) = (self.video.remove(machine), self.painter.render_state()) {
            let mut renderer = rs.renderer.write();
            renderer.free_texture(&video.smooth);
            renderer.free_texture(&video.sharp);
        }
    }

    /// Draw `scene`, and say what the user clicked or typed. Of egui's
    /// platform output only a text field's copy is applied: the cursor is the
    /// remote's, and off the text fields so are the clipboard keys.
    pub fn paint(&mut self, window: &Arc<Window>, mut scene: Scene) -> Option<Action> {
        // Ctrl+V with no text field to take it must not read the clipboard:
        // that could fetch the remote's own offer.
        self.state
            .set_clipboard_shortcuts(self.typing || matches!(scene.body, Body::Password { .. }));
        let input = self.state.take_egui_input(window);
        let video = scene.shown.and_then(|m| self.video.get(m));
        let address = &mut self.address;
        let stats_on = &mut self.show_stats;
        let full = scene.fullscreen;
        // As on Linux, in use means focused.
        let in_use = self.typing || self.menu_open;
        let mut menu_open = false;
        let shown = &mut self.bar_shown;
        let hint = hint_at(&mut self.hint, Instant::now());
        let mut paste_box = None;
        let mut action = None;
        let mut out = self.ctx.run_ui(input, |ui| {
            let header = Palette::of(ui.visuals().dark_mode).header;
            let frame = egui::Frame::NONE
                .fill(header)
                .inner_margin(egui::Margin::symmetric(6, 0));
            // Out of fullscreen it is in place, so on entering it stays while
            // the address bar is in use, keeping the field's focus, or while
            // the pointer is on it; else it slides away.
            *shown = !full || {
                let pointer_y = ui.input(|i| i.pointer.hover_pos()).map(|p| p.y);
                bar_shown(*shown, pointer_y, in_use)
            };
            let slide =
                ui.ctx()
                    .animate_bool_with_time(egui::Id::unique("tab bar slide"), *shown, SLIDE);
            if !full {
                egui::Panel::top("tabs")
                    .exact_size(TAB_BAR)
                    .frame(frame)
                    .show(ui, |ui| {
                        bar_contents(ui, &scene, address, stats_on, &mut menu_open, &mut action)
                    });
            }
            let stats = scene.stats.filter(|line| *stats_on && !line.is_empty());
            // Where the hint goes: over the picture, or the message in its
            // place, as on Linux.
            let hint_area = match &mut scene.body {
                Body::Picture(fit, view) => {
                    let frame = egui::Frame::NONE.fill(Color32::BLACK);
                    let panel = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        if let Some(video) = video {
                            let fit = view::snap(fit);
                            let stream = (video.texture.width(), video.texture.height());
                            let id = if view::sharp(&fit, stream, *view) {
                                video.sharp
                            } else {
                                video.smooth
                            };
                            let ppp = f64::from(ui.ctx().pixels_per_point());
                            let rect = Rect::from_min_size(
                                Pos2::new((fit.x / ppp) as f32, (fit.y / ppp) as f32),
                                egui::vec2((fit.w / ppp) as f32, (fit.h / ppp) as f32),
                            );
                            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                            ui.painter().image(id, rect, uv, Color32::WHITE);
                        }
                        if let Some(line) = stats {
                            stats_overlay(ui, line);
                        }
                    });
                    Some(panel.response.rect)
                }
                Body::Message(text) => {
                    // As on Linux: dim white over the black where the picture goes.
                    let frame = egui::Frame::NONE
                        .fill(Color32::BLACK)
                        .inner_margin(egui::Margin::same(24));
                    let panel = egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        let size = ui.style().text_styles[&egui::TextStyle::Body].size * 1.15;
                        let text = egui::RichText::new(*text)
                            .size(size)
                            .color(Color32::from_white_alpha(179));
                        ui.centered_and_justified(|ui| ui.label(text));
                    });
                    Some(panel.response.rect)
                }
                Body::Password {
                    prompt,
                    retry,
                    typed,
                } => {
                    let machine = scene.shown.unwrap_or_default();
                    let frame = egui::Frame::NONE.fill(Color32::BLACK);
                    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        // Not under the update question, where its field would
                        // take the keys and Enter send half a password.
                        if !matches!(scene.update, update::State::Confirming(_)) {
                            password_prompt(ui, machine, prompt, *retry, typed, &mut action);
                        }
                    });
                    None
                }
            };
            if let (Some(area), Some((text, left))) = (hint_area, hint) {
                hint_toast(ui, area, text, left);
            }
            if let (Some(area), Some(p), Some(machine)) = (hint_area, scene.paste, scene.shown) {
                let (rect, cancel) = paste_overlay(ui, area, p);
                paste_box = Some(rect);
                if cancel {
                    action = Some(Action::CancelPaste(machine.to_owned()));
                }
            }
            if full && slide > 0.0 {
                overlay_bar(ui, slide, frame, |ui| {
                    bar_contents(ui, &scene, address, stats_on, &mut menu_open, &mut action)
                });
            }
            if let update::State::Confirming(offer) = scene.update {
                menu_open = true;
                update_prompt(ui, offer.version, &mut action);
            }
        });
        self.typing = self.ctx.memory(|m| m.has_focus(address_id()));
        self.paste_box = paste_box;
        self.menu_open = menu_open;
        for command in std::mem::take(&mut out.platform_output.commands) {
            if let egui::OutputCommand::CopyText(text) = command {
                self.state.set_clipboard_text(text);
            }
        }
        let primitives = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        self.painter.paint_and_update_textures(
            ViewportId::ROOT,
            out.pixels_per_point,
            [0.0, 0.0, 0.0, 1.0],
            &primitives,
            &mut out.textures_delta,
            Vec::new(), // no screenshots
            window,
        );
        let delay = out
            .viewport_output
            .get(&ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        self.repaint_at = None;
        if delay.is_zero() {
            window.request_redraw();
        } else {
            self.repaint_at = Instant::now().checked_add(delay);
        }
        action
    }
}

/// Whether a key pressed with `mods` is one egui-winit takes for paste
/// (Ctrl+V on any layout, Shift+Insert, or the Paste key).
fn is_paste_key(logical: &Key, physical: PhysicalKey, mods: ModifiersState) -> bool {
    let v = matches!(logical, Key::Character(c) if c.eq_ignore_ascii_case("v"))
        || physical == PhysicalKey::Code(KeyCode::KeyV);
    matches!(logical, Key::Named(NamedKey::Paste))
        || (mods == ModifiersState::CONTROL && v)
        || (mods.shift_key() && matches!(logical, Key::Named(NamedKey::Insert)))
}

/// Whether the clipboard has text, without asking its owner to render it.
#[cfg(windows)]
fn clipboard_has_text() -> bool {
    use windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable;
    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: format queries take no pointers.
    unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 }
}

/// Elsewhere egui's clipboard is its own and holds only text.
#[cfg(not(windows))]
fn clipboard_has_text() -> bool {
    true
}

/// In fullscreen, the tab bar sliding down over the picture, `slide` of the
/// way in.
fn overlay_bar(ui: &egui::Ui, slide: f32, frame: egui::Frame, add: impl FnOnce(&mut egui::Ui)) {
    let width = ui.ctx().content_rect().width();
    let focused = ui.memory(|m| m.has_focus(address_id()));
    let sizing = egui::Area::new(egui::Id::unique("fullscreen tabs"))
        .order(egui::Order::Foreground)
        .constrain(false)
        .fade_in(false)
        .fixed_pos(Pos2::new(0.0, (slide - 1.0) * TAB_BAR))
        .show(ui.ctx(), |ui| {
            frame.show(ui, |ui| {
                ui.set_width(width - frame.inner_margin.sum().x);
                ui.set_height(TAB_BAR);
                add(ui);
            });
            ui.is_sizing_pass()
        })
        .inner;
    // Its first showing is an invisible sizing pass, whose disabled widgets
    // drop the keyboard focus: the address bar gets it back.
    if sizing && focused {
        ui.memory_mut(|m| m.request_focus(address_id()));
    }
}

/// The tab bar's contents: the toggles at the right end, as on Linux, and
/// the tabs in the rest.
fn bar_contents(
    ui: &mut egui::Ui,
    scene: &Scene,
    address: &mut String,
    stats_on: &mut bool,
    menu_open: &mut bool,
    action: &mut Option<Action>,
) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if toggle(
            ui,
            scene.fullscreen,
            "Fullscreen (F11)",
            adwaita::paint_fullscreen,
        ) {
            *action = Some(Action::Fullscreen);
        }
        if toggle(ui, *stats_on, "Show stats", adwaita::paint_monitor) {
            *stats_on = !*stats_on;
        }
        update_button(ui, scene.update, action);
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            tab_bar(ui, scene, address, menu_open, action)
        });
    });
}

/// The offer of a newer release, left of the toggles. Like them it takes
/// clicks alone, so keys stay with the remote.
fn update_button(ui: &mut egui::Ui, state: &update::State, action: &mut Option<Action>) {
    let Some(offer) = state.offer() else {
        return;
    };
    let (label, hint) = match state {
        update::State::Downloading(_, percent) => (format!("Downloading {percent} %"), None),
        update::State::Failed(_, reason) => ("Update failed".to_owned(), Some(reason.as_str())),
        _ => (format!("Update to {}", offer.version), None),
    };
    let button = egui::Button::new(label).sense(egui::Sense::CLICK);
    let enabled = !matches!(state, update::State::Downloading(..));
    let mut response = ui.add_enabled(enabled, button);
    if let Some(hint) = hint {
        response = response.on_hover_text(hint);
    }
    if response.clicked_by(egui::PointerButton::Primary) {
        *action = Some(Action::Update);
    }
}

/// The question before an update, which closes the app.
fn update_prompt(ui: &mut egui::Ui, version: update::Version, action: &mut Option<Action>) {
    let mut open = true;
    let mut answer = None;
    egui::Window::new(format!("Update VexDesk to {version}?"))
        .id(egui::Id::unique("update prompt"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .movable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ui.ctx(), |ui| {
            ui.label("VexDesk closes to install it.");
            ui.label("Your tabs reconnect afterwards.");
            ui.label("ssh may ask for passwords again.");
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Update").clicked() {
                        answer = Some(Action::ConfirmUpdate);
                    }
                    if ui.button("Cancel").clicked() {
                        answer = Some(Action::CancelUpdate);
                    }
                });
            });
        });
    if !open || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        answer = Some(Action::CancelUpdate);
    }
    if answer.is_some() {
        *action = answer;
    }
}

/// A tab per Machine, then the + or, in its place, the address bar.
fn tab_bar(
    ui: &mut egui::Ui,
    scene: &Scene,
    address: &mut String,
    menu_open: &mut bool,
    action: &mut Option<Action>,
) {
    // More tabs than fit scroll sideways, with the wheel or by dragging the
    // bar; a drag on a tab moves the tab.
    egui::ScrollArea::horizontal().show(ui, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for &(machine, status, ref menu) in &scene.tabs {
                let shown = scene.shown == Some(machine);
                let tab = machine_tab(ui, machine, status, shown, action);
                screen_menu(&tab, machine, menu, action);
                *menu_open |= tab.context_menu_opened();
            }
            let tabs = !scene.tabs.is_empty();
            let focused = ui.memory(|m| m.has_focus(address_id()));
            if address_bar_open(tabs, focused, address) {
                address_bar(ui, tabs, false, address, action);
            } else if add_button(ui, !remote_has_keys(scene)) {
                address_bar(ui, tabs, true, address, action);
            }
        })
    });
}

/// A Machine's tab, as on Linux: one pill with the name, then a slot that
/// shows whether it is connected and, under the pointer, turns into Stop for
/// a running Session or Forget for the rest.
fn machine_tab(
    ui: &mut egui::Ui,
    machine: &str,
    status: &Status,
    shown: bool,
    action: &mut Option<Action>,
) -> egui::Response {
    let p = Palette::of(ui.visuals().dark_mode);
    let running = status.running();
    let hint = match status {
        Status::Connecting => "Connecting",
        Status::Connected => "Connected",
        Status::Reconnecting { .. } => "Reconnecting",
        Status::Failed(_) => "Click to try again",
        Status::Stopped => "Click to connect",
    };
    // A Machine with no Session has a dimmed name (Adwaita's dim-label).
    let text = if running { p.fg } else { alpha(p.fg, 0.55) };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(machine.to_owned(), font, text);
    const SLOT: f32 = 22.0;
    let label = galley.size();
    let size = egui::vec2(
        12.0 + label.x + 2.0 + SLOT + 4.0,
        (label.y + 10.0).max(SLOT),
    );
    let (rect, tab) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    // Drag to reorder, as on Linux: dropped on a tab's left half, it goes
    // before it, else after. A click that is not a drag still selects.
    tab.dnd_set_drag_payload(machine.to_owned());
    // From the pointer itself: `hover_pos` is none while another tab drags,
    // and the interact position outlives a touch release.
    let drop_after = || {
        ui.ctx()
            .pointer_interact_pos()
            .is_some_and(|at| at.x > rect.center().x)
    };
    let slot_rect = Rect::from_center_size(
        Pos2::new(rect.right() - 4.0 - SLOT / 2.0, rect.center().y),
        egui::Vec2::splat(SLOT),
    );
    // Added after the tab, so it is on top and takes its own clicks. Neither
    // takes keyboard focus: keys on the picture go to egui too.
    let slot = ui
        .interact(slot_rect, tab.id.with("slot"), egui::Sense::CLICK)
        .on_hover_text(if running {
            "End the session, keep the tab"
        } else {
            "Remove the tab"
        });
    let mark = Mark::of(matches!(status, Status::Connected), running, slot.hovered());
    if slot.clicked() {
        let act: fn(String) -> Action = if running {
            Action::Stop
        } else {
            Action::Forget
        };
        *action = Some(act(machine.to_owned()));
    }
    let tint = if shown {
        0.14
    } else if ui.rect_contains_pointer(rect) {
        0.07
    } else {
        0.0
    };
    let painter = ui.painter();
    if tint > 0.0 {
        painter.rect_filled(rect, egui::CornerRadius::same(8), alpha(p.fg, tint));
    }
    // egui's built-in font has no bold: the name is drawn twice, a physical
    // pixel apart.
    let at = Pos2::new(rect.left() + 12.0, rect.center().y - label.y / 2.0);
    let px = 1.0 / ui.ctx().pixels_per_point();
    painter.galley(at, galley.clone(), text);
    painter.galley(at + egui::vec2(px, 0.0), galley, text);
    // The slot's icon is at 55 % until the pointer is on it.
    let icon = if slot.hovered() {
        p.fg
    } else {
        alpha(p.fg, 0.55)
    };
    mark.paint(painter, slot_rect.center(), icon, &p);
    if let Some(dragged) = tab.dnd_hover_payload::<String>() {
        if *dragged != machine {
            // A line in the gap the tab will land in.
            let x = if drop_after() {
                rect.right() + 3.0
            } else {
                rect.left() - 3.0
            };
            painter.vline(x, rect.y_range(), egui::Stroke::new(2.0, p.accent));
        }
    }
    if let Some(dragged) = tab.dnd_release_payload::<String>() {
        *action = Some(Action::Move {
            machine: (*dragged).clone(),
            target: machine.to_owned(),
            after: drop_after(),
        });
    }
    let tab = tab.on_hover_text(hint);
    if tab.clicked() {
        *action = Some(Action::Connect(machine.to_owned()));
    }
    tab
}

/// A right click on a Machine's tab: which of its screens to mirror.
fn screen_menu(
    tab: &egui::Response,
    machine: &str,
    menu: &ScreenMenu,
    action: &mut Option<Action>,
) {
    tab.context_menu(|ui| {
        ui.label("Screen");
        for row in &menu.rows {
            if ui.selectable_label(row.chosen, &row.label).clicked() {
                *action = Some(Action::ChooseScreen {
                    machine: machine.to_owned(),
                    screen: row.screen.clone(),
                });
                ui.close();
            }
        }
        if !menu.listed {
            ui.weak("Connect to list the screens");
        }
    });
}

/// Whether the shown tab's Session is up, so its keys go to the remote. The
/// window hands them to egui as well.
fn remote_has_keys(scene: &Scene) -> bool {
    scene
        .tabs
        .iter()
        .any(|&(m, status, _)| scene.shown == Some(m) && matches!(status, Status::Connected))
}

/// The + as a flat button. As on Linux, Tab reaches it and Enter or Space
/// presses it, but only while no Session has the keys; then it takes clicks
/// alone. True when it was pressed.
fn add_button(ui: &mut egui::Ui, keyboard: bool) -> bool {
    let p = Palette::of(ui.visuals().dark_mode);
    let sense = if keyboard {
        egui::Sense::click()
    } else {
        egui::Sense::CLICK
    };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(26.0), sense);
    let response = response.on_hover_text("Connect to a Machine");
    if !keyboard {
        // egui keeps focus on a widget while it exists, and a focused widget
        // turns Enter into a click.
        response.surrender_focus();
    }
    let tint = if response.is_pointer_button_down_on() {
        0.14
    } else if response.hovered() {
        0.07
    } else {
        0.0
    };
    if tint > 0.0 {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), alpha(p.fg, tint));
    }
    if response.has_focus() {
        let ring = ui.visuals().selection.stroke;
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::same(6),
            ring,
            egui::StrokeKind::Inside,
        );
    }
    adwaita::paint_plus(ui.painter(), rect.center(), p.fg);
    if keyboard {
        response.clicked()
    } else {
        response.clicked_by(egui::PointerButton::Primary)
    }
}

/// A toggle in the tab bar (stats, fullscreen), a flat button with a drawn
/// icon as on Linux, shaded while `on`. It takes clicks alone, so keys stay
/// with the remote. True when clicked.
fn toggle(
    ui: &mut egui::Ui,
    on: bool,
    hint: &str,
    icon: fn(&egui::Painter, Pos2, Color32),
) -> bool {
    let p = Palette::of(ui.visuals().dark_mode);
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(26.0), egui::Sense::CLICK);
    let response = response.on_hover_text(hint);
    let tint = if on || response.is_pointer_button_down_on() {
        0.14
    } else if response.hovered() {
        0.07
    } else {
        0.0
    };
    if tint > 0.0 {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), alpha(p.fg, tint));
    }
    icon(ui.painter(), rect.center(), p.fg);
    response.clicked_by(egui::PointerButton::Primary)
}

/// The stats line in the picture's top-left corner: white monospace on a
/// dark rounded box, as on Linux.
fn stats_overlay(ui: &egui::Ui, line: &str) {
    let size = ui.style().text_styles[&egui::TextStyle::Body].size;
    let galley = ui.painter().layout_no_wrap(
        line.to_owned(),
        egui::FontId::monospace(size),
        Color32::WHITE,
    );
    let at = ui.max_rect().min + egui::vec2(6.0, 6.0);
    let rect = Rect::from_min_size(at, galley.size() + egui::vec2(12.0, 12.0));
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(6),
        Color32::from_black_alpha(153),
    );
    painter.galley(at + egui::vec2(6.0, 6.0), galley, Color32::WHITE);
}

/// A hint with `left` to go, as on Linux: white text on a dark pill at the
/// bottom center of `area`, over the picture.
fn hint_toast(ui: &egui::Ui, area: Rect, text: &str, left: Duration) {
    // Drawn again for each step of the fade, else when it begins.
    if left > HINT_FADE {
        ui.ctx().request_repaint_after(left - HINT_FADE);
    } else {
        ui.ctx().request_repaint();
    }
    let opacity = hint_opacity(left);
    let size = ui.style().text_styles[&egui::TextStyle::Body].size;
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(size),
        Color32::WHITE.gamma_multiply(opacity),
    );
    let pad = egui::vec2(14.0, 6.0);
    let rect = Rect::from_center_size(
        Pos2::new(
            area.center().x,
            area.bottom() - 24.0 - galley.size().y / 2.0 - pad.y,
        ),
        galley.size() + pad * 2.0,
    );
    // Above the body's panel, below the fullscreen tab bar.
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Middle,
        egui::Id::unique("hint"),
    ));
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(u8::MAX),
        Color32::from_black_alpha(179).gamma_multiply(opacity),
    );
    painter.galley(rect.min + pad, galley, Color32::WHITE);
}

/// A paste that takes a while, as the Linux Viewer's transfer bar: a dark
/// rounded box across the bottom of `area`, with the label over the bar and
/// a cancel icon at the right. Gives the box and whether cancel was clicked.
fn paste_overlay(ui: &egui::Ui, area: Rect, p: &Progress) -> (Rect, bool) {
    // GTK's sizes: the box's padding and spacing, an icon button, the bar.
    const PAD: egui::Vec2 = egui::vec2(8.0, 6.0);
    const BUTTON: f32 = 34.0;
    const BAR: f32 = 8.0;
    let width = (area.width() - 12.0).max(0.0);
    let text_width = (width - PAD.x * 2.0 - 8.0 - BUTTON).max(0.0);
    let size = ui.style().text_styles[&egui::TextStyle::Body].size;
    let mut job = egui::text::LayoutJob::simple_singleline(
        format!("Pasting {}: {}", p.label, describe(p)),
        egui::FontId::proportional(size),
        Color32::WHITE,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_width);
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let column = galley.size().y + 2.0 + BAR;
    let height = column.max(BUTTON) + PAD.y * 2.0;
    let rect = Rect::from_min_size(
        Pos2::new(area.left() + 6.0, area.bottom() - 6.0 - height),
        egui::vec2(width, height),
    );
    // Above the body's panel, below the fullscreen tab bar.
    let layer = egui::LayerId::new(egui::Order::Middle, egui::Id::unique("paste"));
    let ui = egui::Ui::new(
        ui.ctx().clone(),
        egui::Id::unique("paste"),
        egui::UiBuilder::new().layer_id(layer).max_rect(rect),
    );
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(6),
        Color32::from_black_alpha(179),
    );
    let top = rect.center().y - column / 2.0;
    let text_at = Pos2::new(rect.left() + PAD.x, top);
    let trough = Rect::from_min_size(
        Pos2::new(text_at.x, top + galley.size().y + 2.0),
        egui::vec2(text_width, BAR),
    );
    painter.galley(text_at, galley, Color32::WHITE);
    let round = egui::CornerRadius::same(u8::MAX);
    painter.rect_filled(trough, round, alpha(Color32::WHITE, 0.15));
    let accent = Palette::of(ui.visuals().dark_mode).accent_bg;
    let (from, to) = match p.percent() {
        Some(percent) => (0.0, percent as f32 / 100.0),
        // No total: a block goes back and forth to show the paste is alive.
        None => {
            ui.ctx().request_repaint();
            let from = pulse_at(ui.input(|i| i.time));
            (from, from + PULSE_BLOCK)
        }
    };
    if to > from {
        let fill = Rect::from_x_y_ranges(
            trough.left() + trough.width() * from..=trough.left() + trough.width() * to,
            trough.y_range(),
        );
        painter.rect_filled(fill, round, accent);
    }
    let button_rect = Rect::from_center_size(
        Pos2::new(rect.right() - PAD.x - BUTTON / 2.0, rect.center().y),
        egui::Vec2::splat(BUTTON),
    );
    let button = ui
        .interact(
            button_rect,
            ui.scope_id().with("cancel"),
            egui::Sense::CLICK,
        )
        .on_hover_text("Cancel");
    let tint = if button.is_pointer_button_down_on() {
        0.3
    } else if button.hovered() {
        0.15
    } else {
        0.1
    };
    let painter = ui.painter();
    painter.rect_filled(
        button_rect,
        egui::CornerRadius::same(6),
        alpha(Color32::WHITE, tint),
    );
    adwaita::paint_close(painter, button_rect.center(), Color32::WHITE);
    (rect, button.clicked_by(egui::PointerButton::Primary))
}

/// The share of the bar the moving block takes with no total, as GTK's.
const PULSE_BLOCK: f32 = 0.2;

/// Where the moving block starts, as a share of the bar, `t` seconds in: it
/// crosses the bar each second and comes back.
fn pulse_at(t: f64) -> f32 {
    let phase = t.rem_euclid(2.0) as f32;
    let there = if phase < 1.0 { phase } else { 2.0 - phase };
    there * (1.0 - PULSE_BLOCK)
}

/// The password dialog's title, as the Linux askpass helper's.
const DIALOG_TITLE: &str = "Enter your Secure Shell passphrase:";

/// ssh's question in a dialog over the tab body, with the failure above it
/// when it asks again. Enter or OK answers; Escape, Cancel or the close
/// button stops the connect.
fn password_prompt(
    ui: &mut egui::Ui,
    machine: &str,
    prompt: &str,
    retry: bool,
    typed: &mut String,
    action: &mut Option<Action>,
) {
    // As on Linux, where ssh's askpass helper pops up a small dialog over
    // the black tab: ssh's prompt, a Password field, Cancel and OK.
    let mut open = true;
    let mut answer = false;
    let mut cancel = false;
    // Wide enough for the whole title and the close button after it: egui's
    // default width cuts the title short. A minimum, not a default, so the
    // dialog widens again after the window was squeezed.
    let font = egui::TextStyle::Heading.resolve(ui.style());
    let title = ui
        .fonts_mut(|f| f.layout_no_wrap(DIALOG_TITLE.into(), font, Color32::WHITE))
        .size()
        .x;
    egui::Window::new(DIALOG_TITLE)
        .id(egui::Id::unique(DIALOG_TITLE))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .movable(false)
        .min_width((title + 72.0).min(ui.max_rect().width()))
        .constrain_to(ui.max_rect())
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ui.ctx(), |ui| {
            if retry {
                ui.colored_label(ui.visuals().error_fg_color, "Wrong password. Try again.");
            }
            ui.label(prompt.trim());
            ui.horizontal(|ui| {
                ui.label("Password:");
                // egui copies nothing out of a password, but Cut still deletes.
                ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Cut)));
                let field = ui.add(
                    egui::TextEdit::singleline(typed)
                        .password(true)
                        .desired_width(200.0),
                );
                if field.lost_focus() {
                    answer |= ui.input(|i| i.key_pressed(egui::Key::Enter));
                    cancel |= ui.input(|i| i.key_pressed(egui::Key::Escape));
                }
                if ui.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
            });
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    answer |= ui.button("OK").clicked();
                    cancel |= ui.button("Cancel").clicked();
                });
            });
        });
    if answer {
        *action = Some(Action::Answer);
    } else if cancel || !open {
        // Cancelling ends the connect, as the Stop on its tab does.
        *action = Some(Action::Stop(machine.to_owned()));
    }
}

/// Whether the fullscreen tab bar is slid in, from whether it was, the
/// pointer's height (none off the window) and whether the address bar has
/// the focus. As on Linux the top edge brings it in, and the pointer well
/// below it or off the window takes it away, but not from the focused field.
fn bar_shown(was: bool, pointer_y: Option<f32>, in_use: bool) -> bool {
    match pointer_y {
        Some(y) if y <= EDGE => true,
        _ if !was || in_use => was,
        Some(y) => y <= TAB_BAR + LEAVE_MARGIN,
        None => false,
    }
}

/// The address bar's text field, whose focus says whether it is in use.
fn address_id() -> egui::Id {
    egui::Id::unique("address bar")
}

/// Whether the address bar shows in place of the +. As on Linux it is all
/// there is with no tabs; otherwise it shows while in use: focused, or
/// holding an address (a click on Connect takes the focus first).
fn address_bar_open(tabs: bool, focused: bool, typed: &str) -> bool {
    !tabs || focused || !typed.trim().is_empty()
}

/// The address bar: Enter or Connect connects to what was typed, or shows
/// its tab when one is open. Escape empties it. `opened` is the frame the +
/// was pressed, which hands it the focus.
fn address_bar(
    ui: &mut egui::Ui,
    tabs: bool,
    opened: bool,
    address: &mut String,
    action: &mut Option<Action>,
) {
    // Narrower in a narrow window, so Connect fits beside it.
    let width = (ui.clip_rect().width() - 50.0).clamp(60.0, 240.0);
    let field = ui.add(
        egui::TextEdit::singleline(address)
            .id(address_id())
            .hint_text("user@host")
            .desired_width(width)
            // Its full width from the start, so the scroll below sees it.
            .min_size(egui::vec2(width, 0.0)),
    );
    let mut connect = false;
    let mut keep_focus = false;
    if field.lost_focus() {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            address.clear();
        } else if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            connect = true;
            // As on Linux, Enter with nothing typed leaves the field as it is.
            keep_focus = address.trim().is_empty();
        }
    }
    // With no tabs nothing else takes the keys, so the field keeps them.
    if opened || keep_focus || (!tabs && ui.memory(|m| m.focused().is_none())) {
        field.request_focus();
    }
    let button = connect_button(ui);
    if opened {
        ui.scroll_to_rect(field.rect.union(button.rect), None);
    }
    if button.clicked_by(egui::PointerButton::Primary) {
        connect = true;
    }
    if connect && !address.trim().is_empty() {
        *action = Some(Action::Connect(std::mem::take(address).trim().to_owned()));
        field.surrender_focus();
    }
}

/// The address bar's Connect, a flat arrow button as on Linux. It takes
/// clicks alone, so the keyboard stays in the field.
fn connect_button(ui: &mut egui::Ui) -> egui::Response {
    let p = Palette::of(ui.visuals().dark_mode);
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(26.0), egui::Sense::CLICK);
    let response = response.on_hover_text("Connect");
    let tint = if response.is_pointer_button_down_on() {
        0.14
    } else if response.hovered() {
        0.07
    } else {
        0.0
    };
    if tint > 0.0 {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), alpha(p.fg, tint));
    }
    adwaita::paint_next(ui.painter(), rect.center(), p.fg);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(c: &str) -> Key {
        Key::Character(c.into())
    }

    #[test]
    fn a_newer_hint_wins_over_the_older_ones_timer() {
        let t0 = Instant::now();
        let mut hint = None;
        show_hint(&mut hint, "first", t0);
        assert_eq!(hint_at(&mut hint, t0), Some(("first", HINT_FOR)));
        let later = t0 + HINT_FOR - HINT_FADE / 2;
        show_hint(&mut hint, "second", later);
        assert_eq!(hint_at(&mut hint, later), Some(("second", HINT_FOR)));
        // The first one's fade and end do not touch the second.
        let (text, left) = hint_at(&mut hint, t0 + HINT_FOR).expect("shown");
        assert_eq!((text, hint_opacity(left)), ("second", 1.0));
        let (_, left) = hint_at(&mut hint, later + HINT_FOR - HINT_FADE / 2).expect("fading");
        assert!(hint_opacity(left) > 0.0 && hint_opacity(left) < 1.0);
        assert_eq!(hint_at(&mut hint, later + HINT_FOR), None);
        assert!(hint.is_none());
    }

    #[test]
    fn only_a_connected_shown_tab_has_the_keys() {
        let up = Status::Connected;
        let down = Status::Connecting;
        let menu = || ScreenMenu {
            rows: Vec::new(),
            listed: false,
        };
        let scene = |shown| Scene {
            tabs: vec![("a", &up, menu()), ("b", &down, menu())],
            shown,
            paste: None,
            stats: None,
            fullscreen: false,
            update: &update::State::None,
            body: Body::Message(""),
        };
        assert!(remote_has_keys(&scene(Some("a"))));
        assert!(!remote_has_keys(&scene(Some("b"))));
        assert!(!remote_has_keys(&scene(None)));
    }

    /// Run frames of a bare tab bar's + with `keyboard` set, pressing each
    /// key in turn, and say whether the last frame pressed the +.
    fn press_plus(frames: &[(bool, egui::Key)]) -> bool {
        let ctx = egui::Context::default();
        let mut pressed = false;
        for &(keyboard, key) in frames {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| pressed = add_button(ui, keyboard));
            out.textures_delta.clear();
        }
        pressed
    }

    #[test]
    fn tab_and_enter_press_the_plus_only_without_a_session_on_the_keys() {
        use egui::Key::{Enter, Tab, F1};
        assert!(press_plus(&[(true, F1), (true, Tab), (true, Enter)]));
        assert!(!press_plus(&[(false, F1), (false, Tab), (false, Enter)]));
        // Focused before the Session came up: Enter now goes to the remote.
        assert!(!press_plus(&[(true, F1), (true, Tab), (false, Enter)]));
        assert!(!press_plus(&[
            (true, F1),
            (true, Tab),
            (false, F1),
            (false, Enter)
        ]));
    }

    /// Run the password dialog for `ana@box` over frames of key presses,
    /// typing `text` first, and give the last action it asked for and
    /// where the dialog is.
    fn run_dialog(body: Rect, text: &str, keys: &[egui::Key]) -> (Option<Action>, Rect, f32) {
        let ctx = egui::Context::default();
        let mut typed = String::new();
        let mut action = None;
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let frames = std::iter::once(vec![])
            .chain(std::iter::once(vec![egui::Event::Text(text.into())]))
            .chain(keys.iter().map(|&k| vec![key(k)]));
        for events in frames {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                    password_prompt(ui, "ana@box", "Password:", false, &mut typed, &mut action);
                });
            });
            out.textures_delta.clear();
        }
        assert_eq!(typed, text);
        let dialog = ctx.memory(|m| m.area_rect(egui::Id::unique(DIALOG_TITLE)));
        (action, dialog.expect("the dialog is up"), title_width(&ctx))
    }

    /// The title's width in the title bar's font.
    fn title_width(ctx: &egui::Context) -> f32 {
        let font = egui::TextStyle::Heading.resolve(&ctx.global_style());
        ctx.fonts_mut(|f| f.layout_no_wrap(DIALOG_TITLE.into(), font, Color32::WHITE))
            .size()
            .x
    }

    #[test]
    fn the_password_dialog_widens_again_with_the_window() {
        let ctx = egui::Context::default();
        let mut typed = String::new();
        let mut action = None;
        for width in [800.0, 300.0, 800.0, 800.0] {
            let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 600.0));
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                password_prompt(ui, "ana@box", "Password:", false, &mut typed, &mut action);
            });
            out.textures_delta.clear();
        }
        let dialog = ctx.memory(|m| m.area_rect(egui::Id::unique(DIALOG_TITLE)));
        let title = title_width(&ctx);
        assert!(
            dialog.unwrap().width() >= title + 60.0,
            "{dialog:?} {title}"
        );
    }

    fn press_in_dialog(text: &str, keys: &[egui::Key]) -> Option<Action> {
        let body = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0));
        run_dialog(body, text, keys).0
    }

    #[test]
    fn the_password_dialog_fits_its_contents_centred_on_the_tab_body() {
        let body = Rect::from_min_max(Pos2::new(0.0, 32.0), Pos2::new(800.0, 600.0));
        let (_, dialog, title) = run_dialog(body, "", &[]);
        // A small box: a title, the prompt, the field and the buttons.
        assert!(dialog.height() < 160.0, "{dialog:?}");
        // The whole title shows, with the close button after it.
        // Its margins and the close button take 60 more (measured by eye).
        assert!(dialog.width() >= title + 60.0, "{dialog:?} {title}");
        assert!(
            (dialog.center().y - body.center().y).abs() < 1.0,
            "{dialog:?}"
        );
        assert!(
            (dialog.center().x - body.center().x).abs() < 1.0,
            "{dialog:?}"
        );
    }

    #[test]
    fn the_password_dialog_answers_on_enter_and_stops_on_escape() {
        assert!(matches!(
            press_in_dialog("secret", &[egui::Key::Enter]),
            Some(Action::Answer)
        ));
        assert!(matches!(
            press_in_dialog("x", &[egui::Key::Escape]),
            Some(Action::Stop(m)) if m == "ana@box"
        ));
        assert!(press_in_dialog("x", &[]).is_none());
    }

    /// Draw the paste box over `area` for two frames, the second with a
    /// click at `at`, and give the box and whether it said cancel.
    fn click_paste_box(area: Rect, at: Pos2) -> (Rect, bool) {
        let ctx = egui::Context::default();
        let p = Progress {
            label: "3 files".into(),
            done: 10,
            total: None,
            rate: 0.0,
            state: gliff_transport::clipboard::progress::State::Running,
        };
        let mut result = (Rect::NOTHING, false);
        let click = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(at)],
            vec![click(true), click(false)],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| result = paste_overlay(ui, area, &p));
            out.textures_delta.clear();
        }
        result
    }

    #[test]
    fn with_no_total_the_block_goes_back_and_forth_in_the_bar() {
        assert_eq!(pulse_at(0.0), 0.0);
        assert_eq!(pulse_at(1.0), 1.0 - PULSE_BLOCK);
        assert!((pulse_at(0.5) - pulse_at(1.5)).abs() < 1e-6);
        assert_eq!(pulse_at(2.0), 0.0);
    }

    #[test]
    fn the_paste_box_sits_at_the_bottom_and_its_button_cancels() {
        let area = Rect::from_min_max(Pos2::new(0.0, 32.0), Pos2::new(800.0, 600.0));
        let (rect, cancel) = click_paste_box(area, Pos2::new(400.0, 300.0));
        assert!(!cancel);
        // Across the picture, 6 px in from its edges, as on Linux.
        assert_eq!(
            (rect.left(), rect.right(), rect.bottom()),
            (6.0, 794.0, 594.0)
        );
        // The cancel button is at its right end.
        let button = Pos2::new(rect.right() - 8.0 - 17.0, rect.center().y);
        assert!(click_paste_box(area, button).1);
    }

    #[test]
    fn the_address_bar_is_open_with_no_tabs_or_while_in_use() {
        // No tabs: always, even unfocused and empty.
        assert!(address_bar_open(false, false, ""));
        // With tabs: folded into the + until used.
        assert!(!address_bar_open(true, false, ""));
        assert!(!address_bar_open(true, false, "  "));
        assert!(address_bar_open(true, true, ""));
        assert!(address_bar_open(true, false, "me@box"));
    }

    #[test]
    fn the_fullscreen_tab_bar_slides_in_at_the_top_edge() {
        // Hidden: only the top edge brings it in.
        assert!(bar_shown(false, Some(0.0), false));
        assert!(bar_shown(false, Some(2.0), false));
        assert!(!bar_shown(false, Some(10.0), false));
        assert!(!bar_shown(false, None, false));
        // Shown: it stays while the pointer is on it or just below it.
        assert!(bar_shown(true, Some(20.0), false));
        assert!(bar_shown(true, Some(TAB_BAR + 8.0), false));
        assert!(!bar_shown(true, Some(TAB_BAR + 9.0), false));
        // Leaving the window takes it away.
        assert!(!bar_shown(true, None, false));
        // Not while the address bar is in use.
        assert!(bar_shown(true, Some(500.0), true));
        assert!(bar_shown(true, None, true));
        assert!(!bar_shown(false, Some(500.0), true));
    }

    #[test]
    fn the_address_bar_keeps_its_focus_when_the_bar_first_slides_over() {
        let ctx = egui::Context::default();
        let mut typed = String::from("me@");
        let field = |ui: &mut egui::Ui, typed: &mut String| {
            ui.add(egui::TextEdit::singleline(typed).id(address_id()));
        };
        // Out of fullscreen, focused in the panel.
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                field(ui, &mut typed);
                ui.memory_mut(|m| m.request_focus(address_id()));
            });
            out.textures_delta.clear();
        }
        // Fullscreen: the overlay's first frames.
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                overlay_bar(ui, 1.0, egui::Frame::NONE, |ui| field(ui, &mut typed));
            });
            out.textures_delta.clear();
            assert!(ctx.memory(|m| m.has_focus(address_id())));
        }
    }

    #[test]
    fn paste_keys() {
        let v = PhysicalKey::Code(KeyCode::KeyV);
        let other = PhysicalKey::Code(KeyCode::KeyK);
        assert!(is_paste_key(&ch("v"), v, ModifiersState::CONTROL));
        // A non-Latin layout: the key where V is.
        assert!(is_paste_key(&ch("м"), v, ModifiersState::CONTROL));
        assert!(is_paste_key(
            &Key::Named(NamedKey::Insert),
            other,
            ModifiersState::SHIFT
        ));
        assert!(is_paste_key(
            &Key::Named(NamedKey::Paste),
            other,
            ModifiersState::empty()
        ));
        assert!(!is_paste_key(&ch("v"), v, ModifiersState::empty()));
        assert!(!is_paste_key(&ch("c"), other, ModifiersState::CONTROL));
        assert!(!is_paste_key(
            &Key::Named(NamedKey::Insert),
            other,
            ModifiersState::CONTROL
        ));
    }
}
