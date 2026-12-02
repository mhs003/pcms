//! `take_screenshot` / `click` / `move_mouse` / `scroll` (spec §5.10–§5.13,
//! §5.16).
//!
//! Coordinate mapping is pure and already ported in `crate::screen`; the
//! live desktop geometry comes from `desktop_geometry()` below.
//!
//! DECISIONS (spec §13 item 14 — Linux multi-monitor geometry is unpinned):
//! on Linux the geometry is the **primary** display size (`enigo`'s
//! `main_display()`, RandR mode 0), matching Python's `pyautogui.size()`.
//! The screenshot tools capture the whole screen, so on a Linux
//! multi-monitor host geometry and capture can disagree and clicks may be
//! mis-mapped — the same caveat the Python original carries. `left`/`top`
//! are therefore always 0 on Linux; on Windows the virtual-desktop origin
//! (which may be negative) comes from `GetSystemMetrics`.
//!
//! Scroll sign (checked against the vendored enigo 0.6.1 source): enigo's
//! `scroll(length)` means "positive scrolls DOWN" on Linux/X11 (it presses
//! the ScrollDown button) but "positive scrolls UP" on Windows (it sends a
//! positive `WHEEL_DELTA`, and enigo already multiplies by 120 there).
//! The spec wants positive = up on both, so Linux negates the amount and
//! Windows passes it as-is (no extra ×120 — enigo does that internally).

use crate::redact::Redactor;
use crate::screen::{check_point_possibly_inside, image_size, scale_for, to_desktop, Desktop};
use crate::server::AppState;
use crate::tools::{
    arg_f64, arg_i64, arg_opt_str, arg_str, err_dict, io_error_string, ok_dict,
    spawn_blocking_deadline, validate_clicks, validate_move_duration, validate_screenshot_delay,
    validate_scroll_amount, ToolOutcome, ToolResult,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// Live desktop geometry. Fails with a sanitised error when no display
/// size is obtainable (never invent geometry).
pub(crate) fn desktop_geometry(state: &AppState) -> Result<Desktop, String> {
    desktop_geometry_with(&state.redactor)
}

/// Same, for blocking contexts that only hold a redactor (e.g. the
/// screenshot capture step, which runs on `spawn_blocking`).
fn desktop_geometry_with(redactor: &Redactor) -> Result<Desktop, String> {
    #[cfg(not(windows))]
    {
        use enigo::{Enigo, Mouse, Settings};
        let enigo = Enigo::new(&Settings::default()).map_err(|e| {
            redactor.safe_error("OSError", &format!("cannot connect to display: {e}"))
        })?;
        let (width, height) = enigo
            .main_display()
            .map_err(|e| redactor.safe_error("OSError", &format!("{e}")))?;
        if width <= 0 || height <= 0 {
            return Err(redactor.safe_error("OSError", "display reports a zero size"));
        }
        Ok(Desktop::new(0, 0, width as i64, height as i64))
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        // SAFETY: GetSystemMetrics is a pure Win32 query.
        let (left, top, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if width <= 0 || height <= 0 {
            return Err(redactor.safe_error("OSError", "desktop reports a zero size"));
        }
        Ok(Desktop::new(
            left as i64,
            top as i64,
            width as i64,
            height as i64,
        ))
    }
}

/// Map image pixel `(x, y)` to desktop pixels using the live desktop and
/// the configured limits. The bounds-check error is exactly Python's
/// `ValueError: (<x>, <y>) is outside the <W>x<H> screenshot`.
fn to_desktop_live(state: &AppState, x: i64, y: i64) -> Result<(i64, i64), String> {
    // Fail fast on points outside any possible screenshot, before
    // connecting to a display (so validation also works headless).
    check_point_possibly_inside(x, y, state.config.screen_max_edge)
        .map_err(|m| state.redactor.safe_error("ValueError", &m))?;
    let desktop = desktop_geometry(state)?;
    let scale = scale_for(
        desktop,
        state.config.screen_max_edge,
        state.config.screen_max_pixels,
    );
    to_desktop(x, y, desktop, scale).map_err(|m| state.redactor.safe_error("ValueError", &m))
}

/// Build an enigo instance for an input action. Fails with a sanitised
/// error when there is no display to talk to.
fn new_enigo_for(redactor: &Redactor) -> Result<enigo::Enigo, String> {
    use enigo::{Enigo, Settings};
    Enigo::new(&Settings::default())
        .map_err(|e| redactor.safe_error("OSError", &format!("cannot connect to display: {e}")))
}

pub async fn take_screenshot(args: &Value, state: &AppState) -> ToolResult {
    let delay = arg_f64(args, "delay", 0.0);
    if let Err(msg) = validate_screenshot_delay(delay) {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let save_path = arg_opt_str(args, "save_path").map(|s| s.to_string());
    // Self-protection for an explicit save path (the default temp path
    // is exempt).
    if let Some(path) = &save_path {
        if let Err(msg) = crate::safety::check_path(
            state,
            std::path::Path::new(path),
            crate::safety::PathAccess::Write,
        ) {
            return err_dict(state.redactor.sanitize(&msg));
        }
    }
    // Delay first (validated to 0..=10 s above; never clamped).
    if delay > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }
    let save_path = save_path.unwrap_or_else(|| {
        let ts = chrono::Utc::now().format("%Y%m%d_%H%M%S");
        std::env::temp_dir()
            .join(format!("screenshot_{ts}.png"))
            .to_string_lossy()
            .into_owned()
    });
    let redactor: Arc<Redactor> = state.redactor.clone();
    let max_edge = state.config.screen_max_edge;
    let max_pixels = state.config.screen_max_pixels;
    let out = spawn_blocking_deadline("take_screenshot", move || {
        capture_and_resize(&save_path, max_edge, max_pixels, &redactor)
    })
    .await?;
    out
}

/// Capture + resize on a blocking thread. Returns the screenshot outcome
/// or a `{"error": ...}` dict result.
fn capture_and_resize(
    save_path: &str,
    max_edge: i64,
    max_pixels: i64,
    redactor: &Redactor,
) -> ToolResult {
    #[cfg(windows)]
    {
        if let Err(msg) = capture_windows(save_path, redactor) {
            return err_dict(msg);
        }
    }
    #[cfg(not(windows))]
    {
        // Linux fallback chain, in order, first success wins. Each
        // command is exec'd directly as argv (internal commands bypass
        // the [safety.shell] user gate) with a 10 s timeout. A command
        // that times out is treated as a failed attempt and the chain
        // moves on (Python would raise TimeoutExpired out of the tool;
        // treating it as "tool not usable" is the safer equivalent and
        // is unobservable when the tools are simply absent).
        let mut taken = false;
        for argv in screenshot_argv_chain(save_path) {
            match crate::tools::shell::run_argv_blocking(
                &argv,
                Duration::from_secs(10),
                None,
                crate::config::DEFAULT_MAX_SHELL_OUTPUT_BYTES,
                redactor,
            ) {
                crate::tools::shell::ShellRun::Done(dict) => {
                    if dict.get("exit_code").and_then(|v| v.as_i64()) == Some(0) {
                        taken = true;
                        break;
                    }
                }
                crate::tools::shell::ShellRun::SpawnFailed(_) => {}
            }
        }
        if !taken {
            return err_dict(
                "No screenshot tool found. On Linux install scrot: sudo apt install scrot"
                    .to_string(),
            );
        }
    }

    // Resize: open the full-resolution image, resize with LANCZOS to the
    // image size, encode as JPEG quality 80. The resize happens even at
    // scale 1.0 (the image is still re-encoded as JPEG).
    let desktop = match desktop_geometry_with(redactor) {
        Ok(d) => d,
        Err(msg) => return err_dict(msg),
    };
    let scale = scale_for(desktop, max_edge, max_pixels);
    let (width, height) = image_size(desktop, scale);
    let full = match image::open(save_path) {
        Ok(img) => img,
        Err(e) => return err_dict(image_error_string(redactor, &e, save_path)),
    };
    let captured = (full.width() as i64, full.height() as i64);
    let rgb = full.to_rgb8();
    let view = image::imageops::resize(
        &rgb,
        width as u32,
        height as u32,
        image::imageops::FilterType::Lanczos3,
    );
    let mut jpeg: Vec<u8> = Vec::new();
    {
        use image::ImageEncoder;
        let mut cursor = std::io::Cursor::new(&mut jpeg);
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 80);
        if let Err(e) = encoder.write_image(
            view.as_raw(),
            width as u32,
            height as u32,
            image::ColorType::Rgb8.into(),
        ) {
            return err_dict(image_error_string(redactor, &e, save_path));
        }
    }
    let scale4 = crate::screen::round_half_even(scale * 10000.0) / 10000.0;
    let mut info = serde_json::json!({
        "success": true,
        "width": width,
        "height": height,
        "coordinates": "click, move_mouse and scroll take x, y in this image's pixels",
        "scale": scale4,
        "desktop": {
            "left": desktop.left,
            "top": desktop.top,
            "width": desktop.width,
            "height": desktop.height,
        },
        "path": save_path,
    });
    if captured != (desktop.width, desktop.height) {
        let warning = format!(
            "captured {}x{} but the desktop is {}x{}, so clicks may land off target",
            captured.0, captured.1, desktop.width, desktop.height
        );
        tracing::warn!("take_screenshot size mismatch: {warning}");
        info["warning"] = serde_json::json!(warning);
    }
    Ok(ToolOutcome::Screenshot {
        jpeg_b64: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &jpeg),
        info,
    })
}

/// Linux capture commands as direct argv (never a shell string), so a
/// save path containing spaces or quotes stays one argument.
#[cfg(any(not(windows), test))]
fn screenshot_argv_chain(save_path: &str) -> Vec<Vec<String>> {
    vec![
        vec!["scrot".to_string(), save_path.to_string()],
        vec![
            "gnome-screenshot".to_string(),
            "-f".to_string(),
            save_path.to_string(),
        ],
        vec![
            "import".to_string(),
            "-window".to_string(),
            "root".to_string(),
            save_path.to_string(),
        ],
    ]
}

/// Hard cap on captured pixels (multi-monitor desktops included):
/// bounds the Windows capture buffers regardless of reported geometry.
#[cfg(any(windows, test))]
pub(crate) const MAX_CAPTURE_PIXELS: i64 = 100_000_000;

/// Checked capture-buffer size: `width * height * bytes_per_pixel`
/// with i64 overflow checks and the pixel cap. `None` for
/// non-positive dimensions, over-cap geometry, or overflow.
#[cfg(any(windows, test))]
pub(crate) fn checked_capture_bytes(
    width: i64,
    height: i64,
    bytes_per_pixel: i64,
) -> Option<usize> {
    if width <= 0 || height <= 0 || bytes_per_pixel <= 0 {
        return None;
    }
    let pixels = width.checked_mul(height)?;
    if pixels > MAX_CAPTURE_PIXELS {
        return None;
    }
    usize::try_from(pixels.checked_mul(bytes_per_pixel)?).ok()
}

fn image_error_string(redactor: &Redactor, e: &image::ImageError, path: &str) -> String {
    match e {
        image::ImageError::IoError(io) => io_error_string(redactor, io, Some(path)),
        _ => redactor.safe_error("ImageError", &e.to_string()),
    }
}

/// Windows capture: grab the whole virtual desktop with GDI (BitBlt) and
/// save it as PNG to `save_path` (format inferred from the `.png`
/// extension, as Python's `ImageGrab.save` does). Untestable on Linux;
/// written against the `windows` 0.61 API — see the wave-2 report.
#[cfg(windows)]
fn capture_windows(save_path: &str, redactor: &Redactor) -> Result<(), String> {
    use std::path::Path;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        HBITMAP, SRCCOPY,
    };
    let desktop = desktop_geometry_with(redactor)?;
    let (Some(rgba_len), Some(rgb_len)) = (
        checked_capture_bytes(desktop.width, desktop.height, 4),
        checked_capture_bytes(desktop.width, desktop.height, 3),
    ) else {
        return Err(redactor.safe_error("OSError", "desktop geometry is too large to capture"));
    };
    let (w, h) = (desktop.width as i32, desktop.height as i32);
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return Err(redactor.safe_error("OSError", "GetDC failed"));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.0.is_null() {
            ReleaseDC(None, screen_dc);
            return Err(redactor.safe_error("OSError", "CreateCompatibleDC failed"));
        }
        let bmp: HBITMAP = CreateCompatibleBitmap(screen_dc, w, h);
        if bmp.0.is_null() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(redactor.safe_error("OSError", "CreateCompatibleBitmap failed"));
        }
        let old = SelectObject(mem_dc, bmp.into());
        let ok = BitBlt(
            mem_dc,
            0,
            0,
            w,
            h,
            Some(screen_dc),
            desktop.left as i32,
            desktop.top as i32,
            SRCCOPY,
        );
        if ok.is_err() {
            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return Err(redactor.safe_error("OSError", "BitBlt failed"));
        }
        // Top-down 32-bit DIB so rows come back in display order.
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; rgba_len];
        let lines = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut std::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        if lines == 0 {
            return Err(redactor.safe_error("OSError", "GetDIBits failed"));
        }
        // BGRA → RGB.
        let mut rgb = Vec::with_capacity(rgb_len);
        for px in pixels.as_chunks::<4>().0 {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        let img: image::RgbImage = image::ImageBuffer::from_raw(w as u32, h as u32, rgb)
            .ok_or_else(|| {
                redactor.safe_error("OSError", "captured image buffer has the wrong size")
            })?;
        img.save(Path::new(save_path))
            .map_err(|e| image_error_string(redactor, &e, save_path))?;
    }
    Ok(())
}

pub async fn click(args: &Value, state: &AppState) -> ToolResult {
    let x = arg_i64(args, "x", 0);
    let y = arg_i64(args, "y", 0);
    let button = arg_str(args, "button", "left").to_string();
    let clicks = arg_i64(args, "clicks", 1);
    if let Err(msg) = validate_clicks(clicks) {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let (dx, dy) = match to_desktop_live(state, x, y) {
        Ok(p) => p,
        Err(msg) => return err_dict(msg),
    };
    let guard = state.ui_lock.clone().lock_owned().await;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let button_for_click = button.clone();
    let out = spawn_blocking_deadline("click", move || {
        let _guard = guard;
        click_at(dx, dy, &button_for_click, clicks, &redactor)
    })
    .await?;
    match out {
        Ok(()) => ok_dict(serde_json::json!({
            "success": true, "x": x, "y": y,
            "desktop_x": dx, "desktop_y": dy,
            "button": button, "clicks": clicks,
        })),
        Err(msg) => err_dict(msg),
    }
}

/// Move to `(dx, dy)` and click `clicks` times. enigo's `click` moves
/// first in pyautogui, so the explicit move matches Python's
/// `pyautogui.click(x=dx, y=dy, ...)`.
fn click_at(
    dx: i64,
    dy: i64,
    button: &str,
    clicks: i64,
    redactor: &Redactor,
) -> Result<(), String> {
    use enigo::{Button, Coordinate, Direction, Mouse};
    let btn = match button {
        "left" => Button::Left,
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => {
            return Err(redactor.safe_error(
                "ValueError",
                &format!(
                    "button argument must be one of 'left', 'middle', 'right', not '{button}'"
                ),
            ));
        }
    };
    let mut enigo = new_enigo_for(redactor)?;
    enigo
        .move_mouse(dx as i32, dy as i32, Coordinate::Abs)
        .map_err(|e| redactor.safe_error("OSError", &e.to_string()))?;
    for _ in 0..clicks.max(0) {
        enigo
            .button(btn, Direction::Click)
            .map_err(|e| redactor.safe_error("OSError", &e.to_string()))?;
    }
    Ok(())
}

pub async fn move_mouse(args: &Value, state: &AppState) -> ToolResult {
    let x = arg_i64(args, "x", 0);
    let y = arg_i64(args, "y", 0);
    let duration = arg_f64(args, "duration", 0.0);
    if let Err(msg) = validate_move_duration(duration) {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let (dx, dy) = match to_desktop_live(state, x, y) {
        Ok(p) => p,
        Err(msg) => return err_dict(msg),
    };
    let guard = state.ui_lock.clone().lock_owned().await;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = spawn_blocking_deadline("move_mouse", move || {
        let _guard = guard;
        use enigo::{Coordinate, Mouse};
        let mut enigo = match new_enigo_for(&redactor) {
            Ok(e) => e,
            Err(msg) => return Err(msg),
        };
        if duration > 0.0 {
            // Linear animation over `duration` seconds, 10 ms steps.
            let (sx, sy) = enigo.location().unwrap_or((dx as i32, dy as i32));
            let steps = ((duration * 100.0) as i64).max(1);
            for i in 1..=steps {
                let t = i as f64 / steps as f64;
                let px = (sx as f64 + (dx as f64 - sx as f64) * t) as i32;
                let py = (sy as f64 + (dy as f64 - sy as f64) * t) as i32;
                if let Err(e) = enigo.move_mouse(px, py, Coordinate::Abs) {
                    return Err(redactor.safe_error("OSError", &e.to_string()));
                }
                if i < steps {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // Land exactly on the target (rounding may leave us 1 px off).
            if let Err(e) = enigo.move_mouse(dx as i32, dy as i32, Coordinate::Abs) {
                return Err(redactor.safe_error("OSError", &e.to_string()));
            }
        } else if let Err(e) = enigo.move_mouse(dx as i32, dy as i32, Coordinate::Abs) {
            return Err(redactor.safe_error("OSError", &e.to_string()));
        }
        Ok(())
    })
    .await?;
    match out {
        Ok(()) => ok_dict(serde_json::json!({
            "success": true, "x": x, "y": y,
            "desktop_x": dx, "desktop_y": dy,
        })),
        Err(msg) => err_dict(msg),
    }
}

pub async fn scroll(args: &Value, state: &AppState) -> ToolResult {
    let amount = arg_i64(args, "amount", 0);
    if let Err(msg) = validate_scroll_amount(amount) {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let x = args.get("x").and_then(|v| v.as_i64());
    let y = args.get("y").and_then(|v| v.as_i64());
    // Coordinate mapping happens outside the lock (spec §5.11). (Python
    // maps inside the lock for scroll; the difference is unobservable.)
    let target = match (x, y) {
        (Some(x), Some(y)) => Some(match to_desktop_live(state, x, y) {
            Ok(p) => p,
            Err(msg) => return err_dict(msg),
        }),
        _ => None,
    };
    let guard = state.ui_lock.clone().lock_owned().await;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = spawn_blocking_deadline("scroll", move || {
        let _guard = guard;
        use enigo::{Axis, Coordinate, Mouse};
        let mut enigo = match new_enigo_for(&redactor) {
            Ok(e) => e,
            Err(msg) => return Err(msg),
        };
        if let Some((dx, dy)) = target {
            if let Err(e) = enigo.move_mouse(dx as i32, dy as i32, Coordinate::Abs) {
                return Err(redactor.safe_error("OSError", &e.to_string()));
            }
        }
        // enigo's sign convention differs by platform (see module docs):
        // Linux positive = down, Windows positive = up. Spec: positive = up.
        #[cfg(windows)]
        let length = amount as i32;
        #[cfg(not(windows))]
        let length = -(amount as i32);
        if let Err(e) = enigo.scroll(length, Axis::Vertical) {
            return Err(redactor.safe_error("OSError", &e.to_string()));
        }
        Ok(())
    })
    .await?;
    match out {
        Ok(()) => ok_dict(serde_json::json!({"success": true, "amount": amount})),
        Err(msg) => err_dict(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_argv_keeps_quoted_path_as_one_arg() {
        let path = "/tmp/my shots/it's a \"shot\".png";
        for argv in screenshot_argv_chain(path) {
            assert_eq!(argv.last().map(|s| s.as_str()), Some(path));
            assert!(!argv.iter().any(|a| a.contains("sh -c")));
        }
        assert_eq!(screenshot_argv_chain(path).len(), 3);
    }

    #[test]
    fn checked_capture_bytes_bounds() {
        assert_eq!(checked_capture_bytes(1920, 1080, 4), Some(1920 * 1080 * 4));
        assert_eq!(checked_capture_bytes(0, 1080, 4), None);
        assert_eq!(checked_capture_bytes(-1, 1080, 4), None);
        assert_eq!(checked_capture_bytes(1920, -1080, 4), None);
        // Over the pixel cap.
        assert_eq!(checked_capture_bytes(20_000, 20_000, 4), None);
        // i64 overflow geometry.
        assert_eq!(checked_capture_bytes(i64::MAX, i64::MAX, 4), None);
        assert_eq!(checked_capture_bytes(i64::MAX, 2, 4), None);
    }
}
