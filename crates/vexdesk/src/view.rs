//! Where the remote picture sits in the window, and the two maps that
//! follow from it: window pixels to the remote's pointer space, and the
//! rectangle the picture is drawn into.

/// The rectangle of the window the picture fills, in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// The largest centred rectangle with the aspect of `view` that fits in a
/// window of `area` pixels. `None` when either has no area.
pub fn fit(view: (u32, u32), area: (u32, u32)) -> Option<Fit> {
    if view.0 == 0 || view.1 == 0 || area.0 == 0 || area.1 == 0 {
        return None;
    }
    let (vw, vh) = (f64::from(view.0), f64::from(view.1));
    let (aw, ah) = (f64::from(area.0), f64::from(area.1));
    let factor = (aw / vw).min(ah / vh);
    let (w, h) = (vw * factor, vh * factor);
    Some(Fit {
        x: (aw - w) / 2.0,
        y: (ah - h) / 2.0,
        w,
        h,
    })
}

/// Map a window point to the remote's logical pointer space: the picture is
/// the whole stream stretched into `fit`, and the server expects stream
/// pixels divided by the effective scale. A point outside the picture is
/// clamped to its edge.
pub fn to_remote(fit: &Fit, stream: (u32, u32), scale_milli: u32, x: f64, y: f64) -> (f64, f64) {
    let fx = ((x - fit.x) / fit.w).clamp(0.0, 1.0);
    let fy = ((y - fit.y) / fit.h).clamp(0.0, 1.0);
    let scale = (f64::from(scale_milli) / 1000.0).max(0.01);
    (
        fx * f64::from(stream.0) / scale,
        fy * f64::from(stream.1) / scale,
    )
}

/// `fit` moved to whole window pixels, so a picture shown at its own size
/// lands one picture pixel on one window pixel and is not blurred.
pub fn snap(fit: &Fit) -> Fit {
    let (x, y) = (fit.x.round(), fit.y.round());
    Fit {
        x,
        y,
        w: (fit.x + fit.w).round() - x,
        h: (fit.y + fit.h).round() - y,
    }
}

/// Whether `fit`, already snapped, shows each picture pixel as a square of
/// whole window pixels, two or more a side: sampled nearest, text then stays
/// crisp. Any other size needs smooth sampling, and so does a `stream` the
/// server made smaller than its `view`: the Linux viewer counts its zoom
/// from the view too.
pub fn sharp(fit: &Fit, stream: (u32, u32), view: (u32, u32)) -> bool {
    let (vw, vh) = (f64::from(view.0), f64::from(view.1));
    let zoom = (fit.w / vw).round();
    stream == view && zoom >= 2.0 && fit.w == zoom * vw && fit.h == zoom * vh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_window_leaves_bars_at_the_sides() {
        let f = fit((1920, 1080), (2000, 1080)).unwrap();
        assert_eq!((f.x, f.y, f.w, f.h), (40.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn a_tall_window_leaves_bars_above_and_below() {
        let f = fit((1920, 1080), (960, 700)).unwrap();
        assert_eq!((f.w, f.h), (960.0, 540.0));
        assert_eq!((f.x, f.y), (0.0, 80.0));
    }

    #[test]
    fn an_empty_size_has_no_fit() {
        assert!(fit((0, 1080), (100, 100)).is_none());
        assert!(fit((1920, 1080), (0, 100)).is_none());
    }

    #[test]
    fn the_corners_of_the_picture_are_the_corners_of_the_remote() {
        let f = fit((1920, 1080), (960, 540)).unwrap();
        assert_eq!(to_remote(&f, (1920, 1080), 1000, 0.0, 0.0), (0.0, 0.0));
        assert_eq!(
            to_remote(&f, (1920, 1080), 1000, 960.0, 540.0),
            (1920.0, 1080.0)
        );
        assert_eq!(
            to_remote(&f, (1920, 1080), 1000, 480.0, 270.0),
            (960.0, 540.0)
        );
    }

    #[test]
    fn the_remote_scale_divides_the_pointer_space() {
        let f = fit((3840, 2160), (1920, 1080)).unwrap();
        assert_eq!(
            to_remote(&f, (3840, 2160), 2000, 1920.0, 1080.0),
            (1920.0, 1080.0)
        );
    }

    #[test]
    fn a_point_in_a_bar_is_clamped_to_the_edge() {
        let f = fit((100, 100), (200, 100)).unwrap();
        assert_eq!(to_remote(&f, (100, 100), 1000, 0.0, 50.0), (0.0, 50.0));
        assert_eq!(to_remote(&f, (100, 100), 1000, 199.0, 50.0), (100.0, 50.0));
    }

    #[test]
    fn a_fit_is_snapped_to_whole_pixels() {
        // A 1920x1080 picture in a 1921x1080 window sits half a pixel in.
        let f = fit((1920, 1080), (1921, 1080)).unwrap();
        assert_eq!(f.x, 0.5);
        let s = snap(&f);
        assert_eq!((s.x, s.y, s.w, s.h), (1.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn a_scaled_fit_keeps_its_far_edge_on_a_whole_pixel() {
        let s = snap(&Fit {
            x: 10.4,
            y: 0.6,
            w: 99.3,
            h: 50.2,
        });
        // The edges go to the nearest pixel: 10..110 and 1..51.
        assert_eq!((s.x, s.y, s.w, s.h), (10.0, 1.0, 100.0, 50.0));
    }

    #[test]
    fn only_a_whole_number_zoom_is_sharp() {
        let at = |area| {
            let fit = snap(&fit((1920, 1080), area).unwrap());
            sharp(&fit, (1920, 1080), (1920, 1080))
        };
        assert!(at((3840, 2160)));
        assert!(at((5760, 3240)));
        // Bars at the sides, half a pixel in, leave the zoom exact.
        assert!(at((3841, 2160)));
        // Its own size needs no help.
        assert!(!at((1920, 1080)));
        assert!(!at((2880, 1620)));
        assert!(!at((3839, 2160)));
        assert!(!at((960, 540)));
    }

    #[test]
    fn both_sides_have_to_be_the_same_whole_number_of_pictures() {
        let of = |w, h| {
            sharp(
                &Fit {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h,
                },
                (1920, 1080),
                (1920, 1080),
            )
        };
        assert!(!of(3840.0, 2159.0));
        assert!(!of(3841.0, 2160.0));
        assert!(!of(5760.0, 2160.0));
    }

    #[test]
    fn a_stream_the_server_made_smaller_stays_smooth() {
        let window = snap(&fit((3840, 2160), (3840, 2160)).unwrap());
        assert!(!sharp(&window, (1920, 1080), (3840, 2160)));
    }
}
