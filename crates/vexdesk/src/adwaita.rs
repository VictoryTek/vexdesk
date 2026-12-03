//! The Linux Viewer's look in egui: libadwaita's light and dark colours, its
//! button and entry shapes, and the few icons it uses, drawn with the painter
//! so no icon font is bundled.

use egui::{Color32, CornerRadius, Pos2, Stroke, Theme, Vec2, Visuals};

/// libadwaita's named colours, for one of light and dark.
pub struct Palette {
    /// `window_bg_color`: the body behind the address bar and prompts.
    pub window: Color32,
    /// `headerbar_bg_color`: the tab bar.
    pub header: Color32,
    /// `headerbar_shade_color`: the line under the tab bar.
    pub shade: Color32,
    /// `window_fg_color`: text, and `currentColor` for tints.
    pub fg: Color32,
    /// `popover_bg_color`: tooltips.
    pub popover: Color32,
    pub accent_bg: Color32,
    pub accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub error: Color32,
}

impl Palette {
    pub fn of(dark: bool) -> Self {
        let hex = |rgb: u32| Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
        let accent_bg = hex(0x3584e4);
        if dark {
            Self {
                window: hex(0x222226),
                header: hex(0x2e2e32),
                shade: Color32::from_rgba_unmultiplied(0, 0, 6, 92),
                fg: Color32::WHITE,
                popover: hex(0x36363a),
                accent_bg,
                accent: hex(0x81d0ff),
                success: hex(0x78e9ab),
                warning: hex(0xffc252),
                error: hex(0xff938c),
            }
        } else {
            Self {
                window: hex(0xfafafb),
                header: hex(0xffffff),
                shade: Color32::from_rgba_unmultiplied(0, 0, 6, 31),
                fg: Color32::from_rgba_unmultiplied(0, 0, 6, 204),
                popover: hex(0xffffff),
                accent_bg,
                accent: hex(0x0461be),
                success: hex(0x1b8553),
                warning: hex(0x9c6e03),
                error: hex(0xc30000),
            }
        }
    }
}

/// `alpha(c, a)` in GTK CSS: `c` with its opacity scaled by `a`.
pub fn alpha(c: Color32, a: f32) -> Color32 {
    c.gamma_multiply(a)
}

/// Body text, in points: Adwaita's 11 pt.
const BODY: f32 = 14.0;

/// Give `ctx` the Adwaita look for both themes; egui-winit picks one from
/// the Windows setting.
pub fn install(ctx: &egui::Context) {
    for theme in [Theme::Light, Theme::Dark] {
        ctx.set_visuals_of(theme, visuals(&Palette::of(theme == Theme::Dark), theme));
    }
    ctx.all_styles_mut(|style| {
        for (name, font) in style.text_styles.iter_mut() {
            if matches!(name, egui::TextStyle::Body | egui::TextStyle::Button) {
                font.size = BODY;
            }
        }
        // Adwaita's buttons and entries: 34 px high with their text.
        style.spacing.button_padding = egui::vec2(10.0, 8.0);
    });
}

fn visuals(p: &Palette, theme: Theme) -> Visuals {
    let mut v = match theme {
        Theme::Dark => Visuals::dark(),
        Theme::Light => Visuals::light(),
    };
    let radius = CornerRadius::same(6);
    let fg = Stroke::new(1.0, p.fg);
    // Buttons and entries are a tint of the text colour, with no outline.
    for (w, tint) in [
        (&mut v.widgets.noninteractive, 0.0),
        (&mut v.widgets.inactive, 0.1),
        (&mut v.widgets.hovered, 0.15),
        (&mut v.widgets.active, 0.3),
        (&mut v.widgets.open, 0.3),
    ] {
        w.weak_bg_fill = alpha(p.fg, tint);
        w.bg_fill = alpha(p.fg, tint);
        w.bg_stroke = Stroke::NONE;
        w.fg_stroke = fg;
        w.corner_radius = radius;
        w.expansion = 0.0;
    }
    // Panel separator lines are the header's shade.
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.shade);
    v.widgets.noninteractive.bg_fill = p.window;
    v.widgets.noninteractive.weak_bg_fill = p.window;
    v.text_edit_bg_color = Some(alpha(p.fg, 0.1));
    v.weak_text_color = Some(alpha(p.fg, 0.55));
    // A focused entry gets Adwaita's focus ring.
    v.selection.stroke = Stroke::new(2.0, alpha(p.accent_bg, 0.5));
    v.selection.bg_fill = alpha(p.accent_bg, 0.3);
    v.text_cursor.stroke = fg;
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.error;
    v.panel_fill = p.window;
    v.window_fill = p.popover;
    v.window_stroke = Stroke::new(1.0, p.shade);
    v.extreme_bg_color = p.window;
    v.faint_bg_color = alpha(p.fg, 0.03);
    v
}

/// The glyph in a tab's slot after its name.
#[derive(Debug, PartialEq)]
pub enum Mark {
    /// Filled, success green.
    Connected,
    /// A hollow ring.
    NotConnected,
    Stop,
    Forget,
}

impl Mark {
    /// The slot shows the state, and turns into its button only under the
    /// pointer, so a click on it always lands on what it shows.
    pub fn of(connected: bool, running: bool, hovered: bool) -> Self {
        match (hovered, running, connected) {
            (true, true, _) => Mark::Stop,
            (true, false, _) => Mark::Forget,
            (false, _, true) => Mark::Connected,
            (false, _, false) => Mark::NotConnected,
        }
    }

    /// Draw this mark centered at `c`, in `color` (the slot's text colour).
    pub fn paint(&self, painter: &egui::Painter, c: Pos2, color: Color32, p: &Palette) {
        match self {
            // Linux's 6 px dot and its 1.5 px border, as one disc.
            Mark::Connected => {
                painter.circle_filled(c, 4.5, p.success);
            }
            Mark::NotConnected => {
                painter.circle_stroke(c, 3.75, Stroke::new(1.5, alpha(color, 0.6)));
            }
            Mark::Stop => {
                let r = egui::Rect::from_center_size(c, Vec2::splat(8.0));
                painter.rect_filled(r, CornerRadius::same(1), color);
            }
            Mark::Forget => {
                let d = 3.5;
                let s = Stroke::new(1.5, color);
                painter.line_segment([c + egui::vec2(-d, -d), c + egui::vec2(d, d)], s);
                painter.line_segment([c + egui::vec2(-d, d), c + egui::vec2(d, -d)], s);
            }
        }
    }
}

/// `list-add-symbolic`, centered at `c`.
pub fn paint_plus(painter: &egui::Painter, c: Pos2, color: Color32) {
    let d = 6.0;
    let s = Stroke::new(2.0, color);
    painter.line_segment([c + egui::vec2(-d, 0.0), c + egui::vec2(d, 0.0)], s);
    painter.line_segment([c + egui::vec2(0.0, -d), c + egui::vec2(0.0, d)], s);
}

/// `window-close-symbolic`, an X centered at `c`.
pub fn paint_close(painter: &egui::Painter, c: Pos2, color: Color32) {
    let d = 4.0;
    let s = Stroke::new(2.0, color);
    painter.line_segment([c + egui::vec2(-d, -d), c + egui::vec2(d, d)], s);
    painter.line_segment([c + egui::vec2(-d, d), c + egui::vec2(d, -d)], s);
}

/// `go-next-symbolic`, a right arrow centered at `c`.
pub fn paint_next(painter: &egui::Painter, c: Pos2, color: Color32) {
    let d = 5.5;
    let s = Stroke::new(2.0, color);
    painter.line_segment([c + egui::vec2(-d, 0.0), c + egui::vec2(d, 0.0)], s);
    painter.line_segment([c + egui::vec2(d - 4.5, -4.5), c + egui::vec2(d, 0.0)], s);
    painter.line_segment([c + egui::vec2(d - 4.5, 4.5), c + egui::vec2(d, 0.0)], s);
}

/// `utilities-system-monitor-symbolic`, a screen with a pulse on it,
/// centered at `c`.
pub fn paint_monitor(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.5, color);
    let screen = egui::Rect::from_center_size(c, Vec2::new(14.0, 12.0));
    painter.rect_stroke(screen, CornerRadius::same(2), s, egui::StrokeKind::Middle);
    let pulse = [
        (-5.0, 1.0),
        (-2.0, 1.0),
        (-0.5, -2.5),
        (1.5, 3.0),
        (3.0, 1.0),
        (5.0, 1.0),
    ]
    .map(|(x, y)| c + egui::vec2(x, y));
    painter.add(egui::Shape::line(pulse.to_vec(), s));
}

/// `view-fullscreen-symbolic`, four corners pointing out, centered at `c`.
pub fn paint_fullscreen(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.5, color);
    let (d, arm) = (6.0, 4.0);
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let corner = c + egui::vec2(x * d, y * d);
        let points = vec![
            corner - egui::vec2(x * arm, 0.0),
            corner,
            corner - egui::vec2(0.0, y * arm),
        ];
        painter.add(egui::Shape::line(points, s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_shows_state_then_button_under_pointer() {
        assert_eq!(Mark::of(true, true, false), Mark::Connected);
        // Connecting, reconnecting, stopped, failed.
        assert_eq!(Mark::of(false, true, false), Mark::NotConnected);
        assert_eq!(Mark::of(false, false, false), Mark::NotConnected);
        assert_eq!(Mark::of(true, true, true), Mark::Stop);
        assert_eq!(Mark::of(false, true, true), Mark::Stop);
        assert_eq!(Mark::of(false, false, true), Mark::Forget);
    }
}
