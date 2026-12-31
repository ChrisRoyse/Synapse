//! Screen capture through X11.
//!
//! A window is read from its own off-screen copy (the Composite extension), so it
//! comes out whole even when other windows cover it, and nothing on screen moves.

use std::{
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::{Duration, Instant},
};

use synapse_core::{Point, Rect};
use x11rb::{
    connection::{Connection as _, RequestConnection as _},
    protocol::{
        composite::{self, ConnectionExt as _, Redirect},
        xproto::{ConnectionExt as _, Drawable, ImageFormat, ImageOrder, MapState, Window},
    },
    rust_connection::RustConnection,
};

use crate::{
    CaptureConfig, CaptureError, CaptureTarget, CaptureThreadPriority, CapturedBgraBitmap,
    CapturedFrame, CapturedFrameBuffer, CapturedWindowBgraBitmap, DpiAwarenessStatus, DxgiFormat,
    controller::{CaptureThreadContext, push_frame},
};

const WINDOW_BACKEND: &str = "x11_composite_window_bgra";

struct Display {
    x: RustConnection,
    root: Window,
    composite: bool,
}

static DISPLAY: Mutex<Option<Arc<Display>>> = Mutex::new(None);

fn unavailable(detail: impl std::fmt::Display) -> CaptureError {
    CaptureError::GraphicsApiUnsupported {
        detail: format!(
            "screen capture on Linux needs an X11 display: {detail}. Browser tabs can still be captured with browser_capture"
        ),
    }
}

fn window_gone(window: Window, detail: impl std::fmt::Display) -> CaptureError {
    CaptureError::TargetLost {
        detail: format!("window {window:#x} cannot be captured: {detail}"),
    }
}

fn display() -> Result<Arc<Display>, CaptureError> {
    let mut shared = DISPLAY.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(display) = shared.as_ref()
        && display
            .x
            .get_input_focus()
            .is_ok_and(|cookie| cookie.reply().is_ok())
    {
        return Ok(Arc::clone(display));
    }
    let (x, screen) = x11rb::connect(None).map_err(unavailable)?;
    let root = x.setup().roots[screen].root;
    let composite = x
        .extension_information(composite::X11_EXTENSION_NAME)
        .map_err(unavailable)?
        .is_some()
        && x.composite_query_version(0, 4)
            .map_err(unavailable)?
            .reply()
            .is_ok();
    let display = Arc::new(Display { x, root, composite });
    *shared = Some(Arc::clone(&display));
    Ok(display)
}

fn window_id(hwnd: i64) -> Result<Window, CaptureError> {
    // Ids above the X11 range stand for browsers without a desktop window.
    Window::try_from(hwnd)
        .ok()
        .filter(|window| (2..1 << 29).contains(window))
        .ok_or_else(|| CaptureError::TargetInvalid {
            detail: format!(
                "{hwnd:#x} has no desktop window to capture; use browser_capture for its tabs"
            ),
        })
}

impl Display {
    fn extent(&self, window: Window) -> Result<(i32, i32), CaptureError> {
        let size = self
            .x
            .get_geometry(window)
            .map_err(unavailable)?
            .reply()
            .map_err(|error| window_gone(window, error))?;
        Ok((i32::from(size.width), i32::from(size.height)))
    }

    /// Reads pixels as BGRA with full opacity.
    fn pixels(&self, drawable: Drawable, region: Rect) -> Result<Vec<u8>, CaptureError> {
        let invalid = || CaptureError::TargetInvalid {
            detail: format!("capture region {region:?} is outside what X11 can address"),
        };
        let image = self
            .x
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                i16::try_from(region.x).map_err(|_| invalid())?,
                i16::try_from(region.y).map_err(|_| invalid())?,
                u16::try_from(region.w).map_err(|_| invalid())?,
                u16::try_from(region.h).map_err(|_| invalid())?,
                !0,
            )
            .map_err(unavailable)?
            .reply()
            .map_err(|error| CaptureError::TargetLost {
                detail: format!("reading {region:?} failed: {error}"),
            })?;
        let setup = self.x.setup();
        let wide = setup
            .pixmap_formats
            .iter()
            .any(|format| format.depth == image.depth && format.bits_per_pixel == 32);
        if !wide || image.depth < 24 || setup.image_byte_order != ImageOrder::LSB_FIRST {
            return Err(unavailable(format!(
                "the display uses {}-bit colour, which is not supported",
                image.depth
            )));
        }
        let mut bytes = image.data;
        for pixel in bytes.chunks_exact_mut(4) {
            pixel[3] = u8::MAX;
        }
        Ok(bytes)
    }

    fn window(&self, window: Window, region: Rect) -> Result<Vec<u8>, CaptureError> {
        let shown = self
            .x
            .get_window_attributes(window)
            .map_err(unavailable)?
            .reply()
            .map_err(|error| window_gone(window, error))?
            .map_state
            == MapState::VIEWABLE;
        if !shown {
            return Err(CaptureError::TargetInvalid {
                detail: format!(
                    "window {window:#x} is minimized or on another workspace, so Linux keeps no picture of it"
                ),
            });
        }
        if !self.composite {
            // Reading the window directly gives blanks where others cover it.
            return Err(unavailable("the display has no Composite extension"));
        }
        let failed = |error: String| window_gone(window, error);
        // Harmless when a compositor already keeps the copy; ends with the connection.
        self.x
            .composite_redirect_window(window, Redirect::AUTOMATIC)
            .map_err(unavailable)?
            .check()
            .map_err(|error| failed(error.to_string()))?;
        let copy = self
            .x
            .generate_id()
            .map_err(|error| failed(error.to_string()))?;
        self.x
            .composite_name_window_pixmap(window, copy)
            .map_err(unavailable)?
            .check()
            .map_err(|error| failed(error.to_string()))?;
        let pixels = self.pixels(copy, region);
        if let Ok(freed) = self.x.free_pixmap(copy) {
            freed.ignore_error();
        }
        pixels
    }
}

fn bitmap(region: Rect, bytes: Vec<u8>) -> CapturedBgraBitmap {
    CapturedBgraBitmap {
        region,
        width: u32::try_from(region.w).unwrap_or_default(),
        height: u32::try_from(region.h).unwrap_or_default(),
        bytes,
    }
}

fn check_inside(region: Rect, (width, height): (i32, i32)) -> Result<(), CaptureError> {
    let inside = region.w > 0
        && region.h > 0
        && region.x >= 0
        && region.y >= 0
        && region.x.saturating_add(region.w) <= width
        && region.y.saturating_add(region.h) <= height;
    if inside {
        return Ok(());
    }
    Err(CaptureError::TargetInvalid {
        detail: format!("region {region:?} is not inside the {width}x{height} capture area"),
    })
}

pub fn screen_region_to_bgra_bitmap(region: Rect) -> Result<CapturedBgraBitmap, CaptureError> {
    let display = display()?;
    check_inside(region, display.extent(display.root)?)?;
    Ok(bitmap(region, display.pixels(display.root, region)?))
}

pub fn window_region_to_bgra_bitmap(
    hwnd: i64,
    region: Rect,
    _timeout_ms: u64,
) -> Result<CapturedWindowBgraBitmap, CaptureError> {
    let started = Instant::now();
    let window = window_id(hwnd)?;
    let display = display()?;
    check_inside(region, display.extent(window)?)?;
    let bytes = display.window(window, region)?;
    Ok(CapturedWindowBgraBitmap {
        bitmap: bitmap(region, bytes),
        capture_backend: WINDOW_BACKEND,
        capture_attempts: 1,
        capture_retry_count: 0,
        capture_elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        capture_retry_backoff_ms: 0,
    })
}

pub fn window_full_frame_to_bgra_bitmap(
    hwnd: i64,
    timeout_ms: u64,
) -> Result<CapturedWindowBgraBitmap, CaptureError> {
    window_region_to_bgra_bitmap(hwnd, window_capture_region(hwnd)?, timeout_ms)
}

pub fn window_region_to_bgra_bitmap_printwindow(
    hwnd: i64,
    region: Rect,
) -> Result<CapturedWindowBgraBitmap, CaptureError> {
    window_region_to_bgra_bitmap(hwnd, region, 0)
}

pub fn window_capture_region(hwnd: i64) -> Result<Rect, CaptureError> {
    let (w, h) = display()?.extent(window_id(hwnd)?)?;
    Ok(Rect { x: 0, y: 0, w, h })
}

/// An X11 window id names the window without its frame, so both areas are the same.
pub fn client_region_to_window_region(hwnd: i64, region: Rect) -> Result<Rect, CaptureError> {
    check_inside(region, display()?.extent(window_id(hwnd)?)?)?;
    Ok(region)
}

fn corner(hwnd: i64) -> Result<Point, CaptureError> {
    let window = window_id(hwnd)?;
    let display = display()?;
    let corner = display
        .x
        .translate_coordinates(window, display.root, 0, 0)
        .map_err(unavailable)?
        .reply()
        .map_err(|error| window_gone(window, error))?;
    Ok(Point {
        x: i32::from(corner.dst_x),
        y: i32::from(corner.dst_y),
    })
}

pub fn screen_to_window_impl(point: Point, hwnd: i64) -> Result<Point, CaptureError> {
    let corner = corner(hwnd)?;
    Ok(Point {
        x: point.x - corner.x,
        y: point.y - corner.y,
    })
}

pub fn window_to_screen_impl(point: Point, hwnd: i64) -> Result<Point, CaptureError> {
    let corner = corner(hwnd)?;
    Ok(Point {
        x: point.x + corner.x,
        y: point.y + corner.y,
    })
}

pub fn validate_hwnd_impl(hwnd: i64) -> Result<(), CaptureError> {
    // A browser without a desktop window is open as long as its process runs; its tabs
    // work even where there is no display at all.
    if let Some(pid) = hwnd.checked_sub(1 << 31).filter(|pid| *pid > 0) {
        return if std::path::Path::new(&format!("/proc/{pid}")).exists() {
            Ok(())
        } else {
            Err(CaptureError::TargetLost {
                detail: format!("{hwnd:#x}: process {pid} has ended"),
            })
        };
    }
    display()?.extent(window_id(hwnd)?).map(|_| ())
}

/// X11 joins all monitors into one screen, captured as a whole.
pub fn validate_monitor_impl(monitor_index: u32) -> Result<(), CaptureError> {
    if monitor_index == 0 {
        return Ok(());
    }
    Err(CaptureError::TargetInvalid {
        detail: format!(
            "monitor {monitor_index}: Linux capture has one screen, number 0, holding all monitors"
        ),
    })
}

/// Sends a frame whenever the picture has changed.
pub fn run_graphics_capture(
    config: CaptureConfig,
    ctx: CaptureThreadContext,
) -> Result<(), CaptureError> {
    let pause = Duration::from_millis(config.min_update_interval_ms.max(16));
    let mut last = Vec::new();
    let mut frame_seq = 0;
    while !ctx.stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let shot = match config.target {
            CaptureTarget::Window { hwnd } => window_full_frame_to_bgra_bitmap(hwnd, 0)?.bitmap,
            CaptureTarget::Primary | CaptureTarget::Monitor { .. } => {
                let display = display()?;
                let (w, h) = display.extent(display.root)?;
                screen_region_to_bgra_bitmap(Rect { x: 0, y: 0, w, h })?
            }
        };
        if !config.dirty_region_only || shot.bytes != last {
            last.clone_from(&shot.bytes);
            frame_seq += 1;
            push_frame(
                &ctx,
                CapturedFrame {
                    pixels: CapturedFrameBuffer {
                        row_stride_bytes: usize::try_from(shot.width).unwrap_or_default() * 4,
                        bytes: shot.bytes,
                        bytes_per_pixel: 4,
                    },
                    width: shot.width,
                    height: shot.height,
                    format: DxgiFormat::Bgra8,
                    captured_at: started,
                    frame_seq,
                    dirty_region: None,
                },
            )?;
        }
        std::thread::sleep(pause.saturating_sub(started.elapsed()));
    }
    Ok(())
}

/// There is one way to capture on Linux; asking for the other gives the same frames.
pub fn run_dxgi_capture(
    config: CaptureConfig,
    ctx: CaptureThreadContext,
) -> Result<(), CaptureError> {
    run_graphics_capture(config, ctx)
}

#[expect(clippy::unnecessary_wraps, reason = "matches the Windows signature")]
pub const fn init_process_dpi_awareness_impl() -> Result<DpiAwarenessStatus, CaptureError> {
    Ok(DpiAwarenessStatus::Unsupported)
}

pub const fn is_per_monitor_v2_dpi_aware_impl() -> bool {
    false
}

pub const fn current_thread_priority_impl() -> CaptureThreadPriority {
    CaptureThreadPriority::Unsupported
}

#[expect(clippy::unnecessary_wraps, reason = "matches the Windows signature")]
pub const fn set_capture_thread_priority() -> Result<(), CaptureError> {
    Ok(())
}
