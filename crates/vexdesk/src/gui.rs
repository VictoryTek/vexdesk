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
use crate::machines::Status;
use crate::view::{self, Fit};

/// The tab bar's height, in logical pixels. The picture goes below it.
pub const TAB_BAR: f32 = 32.0;

/// What the window shows: the tab bar, with the address bar, over the body.
pub struct Scene<'a> {
    /// Each tab's Machine, its state, and the paste it shows, if any.
    pub tabs: Vec<(&'a str, &'a Status, Option<&'a Progress>)>,
    /// The tab on screen, if any.
    pub shown: Option<&'a str>,
    /// The shown Machine's stats line, over its picture while stats are on.
    pub stats: Option<&'a str>,
    pub body: Body<'a>,
}

pub enum Body<'a> {
    /// The shown Machine's picture, filling this part of the window (window
    /// pixels).
    Picture(Fit),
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
    /// When egui asked to be drawn again, if it did.
    pub repaint_at: Option<Instant>,
}

/// The texture the remote picture is uploaded into.
struct Video {
    texture: wgpu::Texture,
    id: egui::TextureId,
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
            repaint_at: None,
        })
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
            let filter = wgpu::FilterMode::Linear;
            let id = match self.video.remove(machine) {
                Some(old) => {
                    renderer
                        .update_egui_texture_from_wgpu_texture(&rs.device, &view, filter, old.id);
                    old.id
                }
                None => renderer.register_native_texture(&rs.device, &view, filter),
            };
            self.video.insert(machine.to_owned(), Video { texture, id });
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

    /// Whether the address bar has the keyboard focus, so keys are typed
    /// there and not sent to the remote.
    pub fn typing(&self) -> bool {
        self.typing
    }

    /// Drop `machine`'s picture, when the session that sent it is over.
    pub fn clear_picture(&mut self, machine: &str) {
        if let (Some(video), Some(rs)) = (self.video.remove(machine), self.painter.render_state()) {
            rs.renderer.write().free_texture(&video.id);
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
        let video = scene.shown.and_then(|m| self.video.get(m)).map(|v| v.id);
        let address = &mut self.address;
        let stats_on = &mut self.show_stats;
        let mut action = None;
        let mut out = self.ctx.run_ui(input, |ui| {
            let header = Palette::of(ui.visuals().dark_mode).header;
            egui::Panel::top("tabs")
                .exact_size(TAB_BAR)
                .frame(
                    egui::Frame::NONE
                        .fill(header)
                        .inner_margin(egui::Margin::symmetric(6, 0)),
                )
                .show(ui, |ui| {
                    // The stats toggle at the right end, as on Linux; the
                    // tabs take the rest.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        stats_toggle(ui, stats_on);
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            tab_bar(ui, &scene, address, &mut action)
                        });
                    });
                });
            let stats = scene.stats.filter(|line| *stats_on && !line.is_empty());
            match &mut scene.body {
                Body::Picture(fit) => {
                    let frame = egui::Frame::NONE.fill(Color32::BLACK);
                    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        if let Some(id) = video {
                            let fit = view::snap(fit);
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
                }
                Body::Message(text) => {
                    // As on Linux: dim white over the black where the picture goes.
                    let frame = egui::Frame::NONE
                        .fill(Color32::BLACK)
                        .inner_margin(egui::Margin::same(24));
                    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        let size = ui.style().text_styles[&egui::TextStyle::Body].size * 1.15;
                        let text = egui::RichText::new(*text)
                            .size(size)
                            .color(Color32::from_white_alpha(179));
                        ui.centered_and_justified(|ui| ui.label(text));
                    });
                }
                Body::Password {
                    prompt,
                    retry,
                    typed,
                } => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        password_prompt(ui, prompt, *retry, typed, &mut action);
                    });
                }
            }
        });
        self.typing = self.ctx.memory(|m| m.has_focus(address_id()));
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

/// A tab per Machine, then the + or, in its place, the address bar.
fn tab_bar(ui: &mut egui::Ui, scene: &Scene, address: &mut String, action: &mut Option<Action>) {
    // More tabs than fit scroll sideways, with the wheel or by dragging the
    // bar; a drag on a tab moves the tab.
    egui::ScrollArea::horizontal().show(ui, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for &(machine, status, paste) in &scene.tabs {
                machine_tab(ui, machine, status, scene.shown == Some(machine), action);
                if let Some(p) = paste {
                    paste_progress(ui, machine, p, action);
                }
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
) {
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
    if tab.on_hover_text(hint).clicked() {
        *action = Some(Action::Connect(machine.to_owned()));
    }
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

/// The stats toggle, a flat button as on Linux, shaded while on. It takes
/// clicks alone, so keys stay with the remote.
fn stats_toggle(ui: &mut egui::Ui, on: &mut bool) {
    let p = Palette::of(ui.visuals().dark_mode);
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(26.0), egui::Sense::CLICK);
    let response = response.on_hover_text("Show stats");
    if response.clicked_by(egui::PointerButton::Primary) {
        *on = !*on;
    }
    let tint = if *on || response.is_pointer_button_down_on() {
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
    adwaita::paint_monitor(ui.painter(), rect.center(), p.fg);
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

/// A paste that takes a while: a bar, and Cancel to stop it.
fn paste_progress(ui: &mut egui::Ui, machine: &str, p: &Progress, action: &mut Option<Action>) {
    let hint = format!("Pasting {}: {}", p.label, describe(p));
    let bar = match p.percent() {
        Some(percent) => egui::ProgressBar::new(percent as f32 / 100.0).show_percentage(),
        // No total: the bar moves to show the paste is alive.
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    ui.scope(|ui| {
        // The bar writes its percentage in the selection stroke's colour,
        // which is now the faint focus ring.
        ui.visuals_mut().override_text_color = Some(ui.visuals().text_color());
        ui.add(bar.desired_width(80.0)).on_hover_text(hint);
    });
    if ui
        .small_button("Cancel")
        .on_hover_text("Stop the paste")
        .clicked()
    {
        *action = Some(Action::CancelPaste(machine.to_owned()));
    }
}

/// ssh's question, with the failure above it when it asks again. Enter or
/// Connect answers.
fn password_prompt(
    ui: &mut egui::Ui,
    prompt: &str,
    retry: bool,
    typed: &mut String,
    action: &mut Option<Action>,
) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 3.0).max(0.0));
        if retry {
            ui.colored_label(ui.visuals().error_fg_color, "Wrong password. Try again.");
            ui.add_space(8.0);
        }
        ui.label(prompt.trim());
        ui.add_space(8.0);
        let mut answer = false;
        ui.horizontal(|ui| {
            let width = 320.0_f32.min(ui.available_width() - 90.0).max(120.0);
            ui.add_space(((ui.available_width() - width - 90.0) / 2.0).max(0.0));
            // egui copies nothing out of a password, but Cut still deletes.
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Cut)));
            let field = ui.add(
                egui::TextEdit::singleline(typed)
                    .password(true)
                    .desired_width(width),
            );
            if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                answer = true;
            }
            if ui.memory(|m| m.focused().is_none()) {
                field.request_focus();
            }
            if ui.button("Connect").clicked() {
                answer = true;
            }
        });
        if answer {
            *action = Some(Action::Answer);
        }
    });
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
    fn only_a_connected_shown_tab_has_the_keys() {
        let up = Status::Connected;
        let down = Status::Connecting;
        let scene = |shown| Scene {
            tabs: vec![("a", &up, None), ("b", &down, None)],
            shown,
            stats: None,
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
