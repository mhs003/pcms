//! Screen space: pure coordinate math ported exactly from `_screen.py`.
//!
//! No display access here. CRITICAL rounding note: Python `round()` is
//! round-half-to-even (banker's rounding); Rust `f64::round` is
//! half-away-from-zero, so `image_size` must use [`round_half_even`], not
//! `f64::round`.

/// Round-half-to-even (banker's rounding), matching Python `round()`.
pub fn round_half_even(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let floor = x.floor();
    let diff = x - floor;
    if diff < 0.5 {
        floor
    } else if diff > 0.5 {
        floor + 1.0
    } else if floor % 2.0 == 0.0 {
        floor
    } else {
        floor + 1.0
    }
}

/// The whole virtual desktop, every monitor, in mouse coordinates.
/// `left`/`top` are zero or negative (a monitor left of / above the primary
/// one has negative coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Desktop {
    pub left: i64,
    pub top: i64,
    pub width: i64,
    pub height: i64,
}

impl Desktop {
    pub fn new(left: i64, top: i64, width: i64, height: i64) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }
}

/// Image pixels per desktop pixel, at most 1. A limit of 0 is ignored
/// (negative limits behave like 0 — the `> 0` guards skip them).
/// A zero-width/zero-height desktop divides by zero, as in Python
/// (unhandled there too); callers must not pass one.
pub fn scale_for(desktop: Desktop, max_edge: i64, max_pixels: i64) -> f64 {
    let mut scale = 1.0f64;
    if max_edge > 0 {
        scale = scale.min(max_edge as f64 / desktop.width.max(desktop.height) as f64);
    }
    if max_pixels > 0 {
        scale =
            scale.min((max_pixels as f64 / (desktop.width as f64 * desktop.height as f64)).sqrt());
    }
    scale
}

/// `(max(1, round(width * scale)), max(1, round(height * scale)))` with
/// Python round-half-to-even.
pub fn image_size(desktop: Desktop, scale: f64) -> (i64, i64) {
    (
        (round_half_even(desktop.width as f64 * scale) as i64).max(1),
        (round_half_even(desktop.height as f64 * scale) as i64).max(1),
    )
}

/// Map image pixel `(x, y)` to the centre of the desktop area it shows.
/// Bounds check first, against the current image size; error message is
/// exact: `(<x>, <y>) is outside the <W>x<H> screenshot`.
pub fn to_desktop(x: i64, y: i64, desktop: Desktop, scale: f64) -> Result<(i64, i64), String> {
    let (width, height) = image_size(desktop, scale);
    if !(0 <= x && x < width && 0 <= y && y < height) {
        return Err(format!(
            "({x}, {y}) is outside the {width}x{height} screenshot"
        ));
    }
    let dx = (desktop.width - 1).min(((x as f64 + 0.5) / scale) as i64);
    let dy = (desktop.height - 1).min(((y as f64 + 0.5) / scale) as i64);
    Ok((desktop.left + dx, desktop.top + dy))
}

/// Reject image points that cannot be inside any screenshot, without
/// touching a display: negative coordinates are always outside, and when
/// `max_edge > 0` neither image dimension can exceed `max_edge`, so a
/// coordinate `>= max_edge` is always outside too. A non-positive
/// `max_edge` means "no limit" (matching [`scale_for`]), so only the
/// negative check applies then. Points that pass here are still checked
/// exactly against the live image size by [`to_desktop`]; this only lets
/// callers fail fast, headless, with the same outside-screenshot message.
pub fn check_point_possibly_inside(x: i64, y: i64, max_edge: i64) -> Result<(), String> {
    if x < 0 || y < 0 || (max_edge > 0 && (x >= max_edge || y >= max_edge)) {
        return Err(if max_edge > 0 {
            format!("({x}, {y}) is outside the {max_edge}x{max_edge} screenshot")
        } else {
            format!("({x}, {y}) is outside the screenshot")
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_EDGE: i64 = 1568;
    const MAX_PIXELS: i64 = 1_150_000;

    #[test]
    fn round_half_even_matches_python() {
        assert_eq!(round_half_even(2.5), 2.0);
        assert_eq!(round_half_even(3.5), 4.0);
        assert_eq!(round_half_even(629.5), 630.0);
        assert_eq!(round_half_even(1429.8), 1430.0);
        assert_eq!(round_half_even(804.2), 804.0);
        assert_eq!(round_half_even(-2.5), -2.0);
    }

    #[test]
    fn wide_multi_monitor_limited_by_long_edge() {
        let desktop = Desktop::new(-4804, -1191, 6724, 2700);
        let scale = scale_for(desktop, MAX_EDGE, MAX_PIXELS);
        assert!((scale - 1568.0 / 6724.0).abs() < 1e-12);
        assert_eq!(image_size(desktop, scale), (1568, 630));
    }

    #[test]
    fn four_k_limited_by_pixel_count() {
        let desktop = Desktop::new(0, 0, 3840, 2160);
        let scale = scale_for(desktop, MAX_EDGE, MAX_PIXELS);
        let (w, h) = image_size(desktop, scale);
        assert!(w.max(h) <= MAX_EDGE);
        assert!(w * h <= (MAX_PIXELS as f64 * 1.001) as i64);
        assert_eq!((w, h), (1430, 804));
    }

    #[test]
    fn small_desktop_not_enlarged() {
        let desktop = Desktop::new(0, 0, 1024, 768);
        assert_eq!(scale_for(desktop, MAX_EDGE, MAX_PIXELS), 1.0);
        assert_eq!(to_desktop(100, 200, desktop, 1.0), Ok((100, 200)));
    }

    #[test]
    fn zero_limits_mean_desktop_pixels() {
        let desktop = Desktop::new(-1920, 0, 5760, 2160);
        assert_eq!(scale_for(desktop, 0, 0), 1.0);
        assert_eq!(to_desktop(0, 0, desktop, 1.0), Ok((-1920, 0)));
    }

    #[test]
    fn image_corners_land_inside_desktop() {
        let desktop = Desktop::new(-4804, -1191, 6724, 2700);
        let scale = scale_for(desktop, MAX_EDGE, MAX_PIXELS);
        let (w, h) = image_size(desktop, scale);
        let (left, top) = to_desktop(0, 0, desktop, scale).unwrap();
        let (right, bottom) = to_desktop(w - 1, h - 1, desktop, scale).unwrap();
        assert!(desktop.left <= left && left < desktop.left + 5);
        assert!(desktop.top <= top && top < desktop.top + 5);
        assert!(desktop.left + desktop.width - 5 < right && right < desktop.left + desktop.width);
        assert!(desktop.top + desktop.height - 5 < bottom && bottom < desktop.top + desktop.height);
    }

    #[test]
    fn primary_monitor_origin_maps_back() {
        let desktop = Desktop::new(-4804, -1191, 6724, 2700);
        let scale = scale_for(desktop, MAX_EDGE, MAX_PIXELS);
        let x = round_half_even(4804.0 * scale) as i64;
        let y = round_half_even(1191.0 * scale) as i64;
        let (dx, dy) = to_desktop(x, y, desktop, scale).unwrap();
        assert!((dx as f64).abs() <= 1.0 / scale && (dy as f64).abs() <= 1.0 / scale);
    }

    #[test]
    fn points_outside_image_rejected() {
        let desktop = Desktop::new(-4804, -1191, 6724, 2700);
        let scale = scale_for(desktop, MAX_EDGE, MAX_PIXELS);
        for (x, y) in [(-1, 0), (0, -1), (1568, 0), (0, 630)] {
            assert_eq!(
                to_desktop(x, y, desktop, scale),
                Err(format!("({x}, {y}) is outside the 1568x630 screenshot"))
            );
        }
    }

    #[test]
    fn precheck_rejects_points_outside_any_screenshot() {
        for (x, y) in [(-1, 0), (0, -1), (1568, 0), (0, 1568), (100000, 0)] {
            assert_eq!(
                check_point_possibly_inside(x, y, MAX_EDGE),
                Err(format!("({x}, {y}) is outside the 1568x1568 screenshot"))
            );
        }
        // Boundary and interior points pass; the exact live check decides.
        assert_eq!(check_point_possibly_inside(0, 0, MAX_EDGE), Ok(()));
        assert_eq!(check_point_possibly_inside(1567, 1567, MAX_EDGE), Ok(()));
    }

    #[test]
    fn precheck_without_max_edge_only_rejects_negatives() {
        for max_edge in [0, -1] {
            assert_eq!(
                check_point_possibly_inside(100000, 100000, max_edge),
                Ok(())
            );
            assert_eq!(
                check_point_possibly_inside(-1, 0, max_edge),
                Err("(-1, 0) is outside the screenshot".to_string())
            );
        }
    }
}
