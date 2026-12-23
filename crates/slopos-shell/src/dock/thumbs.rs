//! Window thumbnails for the previews, taken on a worker thread so the Dock
//! never waits on the X server for a big window.
//!
//! A window is read through the Composite extension: it is redirected
//! (automatic mode, so it stays painted on screen and no compositor is
//! needed), its off-screen pixmap is named, read once, and the redirect is
//! undone. A window that is covered by another one is therefore read whole,
//! not as whatever lies on top of it. A window that is not mapped (minimised)
//! has no pixmap, and its preview shows its title only.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};
use x11rb::rust_connection::RustConnection;

/// Windows with more pixels than this are not read: the raw copy would cost
/// more memory than a small machine can spare for a preview.
pub const MAX_SOURCE_PIXELS: u64 = 8_000_000;

/// A thumbnail: RGBA, row after row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Averages the source pixels that fall in each destination pixel (a box
/// filter). `data` is 32-bit little-endian BGRX, `stride` bytes per row.
/// Returns `None` for sizes that make no sense or data that is too short.
pub fn scale_bgrx(
    source: (u32, u32),
    stride: usize,
    data: &[u8],
    target: (u32, u32),
) -> Option<Vec<u8>> {
    let ((sw, sh), (tw, th)) = (source, target);
    if sw == 0 || sh == 0 || tw == 0 || th == 0 || tw > sw || th > sh {
        return None;
    }
    if stride < sw as usize * 4 || data.len() < stride * (sh as usize - 1) + sw as usize * 4 {
        return None;
    }
    let mut out = vec![0u8; tw as usize * th as usize * 4];
    for ty in 0..th {
        let y0 = (u64::from(ty) * u64::from(sh) / u64::from(th)) as usize;
        let y1 = ((u64::from(ty + 1) * u64::from(sh) / u64::from(th)) as usize).max(y0 + 1);
        for tx in 0..tw {
            let x0 = (u64::from(tx) * u64::from(sw) / u64::from(tw)) as usize;
            let x1 = ((u64::from(tx + 1) * u64::from(sw) / u64::from(tw)) as usize).max(x0 + 1);
            let (mut b, mut g, mut r) = (0u64, 0u64, 0u64);
            for y in y0..y1 {
                let row = &data[y * stride..];
                for x in x0..x1 {
                    b += u64::from(row[x * 4]);
                    g += u64::from(row[x * 4 + 1]);
                    r += u64::from(row[x * 4 + 2]);
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u64;
            let at = (ty as usize * tw as usize + tx as usize) * 4;
            out[at] = (r / count) as u8;
            out[at + 1] = (g / count) as u8;
            out[at + 2] = (b / count) as u8;
            out[at + 3] = 0xff;
        }
    }
    Some(out)
}

/// The size a `window` thumbnail is read at: the window's proportions inside
/// `bounds`, and never larger than the window itself.
pub fn thumb_size(window: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let (w, h) = crate::dock::preview::fit(window, bounds);
    (w.min(window.0.max(1)), h.min(window.1.max(1)))
}

fn read_window(conn: &RustConnection, window: u32, bounds: (u32, u32)) -> Result<Thumb, String> {
    let geometry = conn
        .get_geometry(window)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let source = (u32::from(geometry.width), u32::from(geometry.height));
    if u64::from(source.0) * u64::from(source.1) > MAX_SOURCE_PIXELS {
        return Err("the window is too large to preview".into());
    }
    if source.0 == 0 || source.1 == 0 {
        return Err("the window has no size".into());
    }
    conn.composite_redirect_window(window, Redirect::AUTOMATIC)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        let pixmap = conn.generate_id().map_err(|e| e.to_string())?;
        conn.composite_name_window_pixmap(window, pixmap)
            .map_err(|e| e.to_string())?;
        let image = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                pixmap,
                0,
                0,
                geometry.width,
                geometry.height,
                !0,
            )
            .map_err(|e| e.to_string())?
            .reply();
        let _ = conn.free_pixmap(pixmap);
        let image = image.map_err(|e| e.to_string())?;
        let setup = conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == image.depth)
            .ok_or("no pixmap format for the window's depth")?;
        if format.bits_per_pixel != 32 {
            return Err(format!(
                "{} bit pixels are not supported",
                format.bits_per_pixel
            ));
        }
        let stride = image.data.len() / source.1 as usize;
        let size = thumb_size(source, bounds);
        let rgba = scale_bgrx(source, stride, &image.data, size)
            .ok_or("the window picture could not be scaled")?;
        Ok(Thumb {
            width: size.0,
            height: size.1,
            rgba,
        })
    })();
    let _ = conn.composite_unredirect_window(window, Redirect::AUTOMATIC);
    let _ = conn.flush();
    result
}

/// What the Dock holds: ask for windows, collect finished thumbnails.
pub struct Requests {
    sender: Sender<Request>,
    results: Receiver<(u32, Option<Thumb>)>,
}

struct Request {
    windows: Vec<u32>,
    bounds: (u32, u32),
}

/// What the worker thread holds.
pub struct Worker {
    requests: Receiver<Request>,
    results: Sender<(u32, Option<Thumb>)>,
}

pub fn channel() -> (Requests, Worker) {
    let (sender, requests) = mpsc::channel();
    let (results_sender, results) = mpsc::channel();
    (
        Requests { sender, results },
        Worker {
            requests,
            results: results_sender,
        },
    )
}

impl Requests {
    /// Asks for thumbnails of `windows` (each fitted in `bounds`, in device
    /// pixels). Results arrive through [`Requests::collect`].
    pub fn ask(&self, windows: Vec<u32>, bounds: (u32, u32)) {
        let _ = self.sender.send(Request { windows, bounds });
    }

    pub fn collect(&self) -> Vec<(u32, Option<Thumb>)> {
        self.results.try_iter().collect()
    }
}

impl Worker {
    /// Runs on its own thread until the Dock goes away. `wake` tells the Dock
    /// there is something to collect. A request that arrives while an older
    /// one is still queued replaces it, so a fast pointer never builds a queue.
    pub fn spawn(self, wake: impl Fn() + Send + 'static) -> Result<(), String> {
        let (conn, _) = x11rb::connect(None).map_err(|e| e.to_string())?;
        thread::Builder::new()
            .name("dock-thumbs".into())
            .spawn(move || {
                while let Ok(mut request) = self.requests.recv() {
                    while let Ok(newer) = self.requests.try_recv() {
                        request = newer;
                    }
                    for window in request.windows {
                        let thumb = match read_window(&conn, window, request.bounds) {
                            Ok(thumb) => Some(thumb),
                            Err(error) => {
                                log::debug!("no preview for window {window}: {error}");
                                None
                            }
                        };
                        if self.results.send((window, thumb)).is_err() {
                            return;
                        }
                        wake();
                    }
                }
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bgrx(width: u32, height: u32, pixel: [u8; 3]) -> Vec<u8> {
        (0..width * height)
            .flat_map(|_| [pixel[2], pixel[1], pixel[0], 0])
            .collect()
    }

    #[test]
    fn a_solid_window_scales_to_the_same_colour_as_rgba() {
        let data = bgrx(8, 8, [10, 20, 30]);
        let out = scale_bgrx((8, 8), 32, &data, (2, 2)).unwrap();
        assert_eq!(out.len(), 16);
        for pixel in out.chunks(4) {
            assert_eq!(pixel, [10, 20, 30, 255]);
        }
    }

    #[test]
    fn halves_of_different_colours_stay_separate_and_average_inside_a_cell() {
        // Left half red, right half blue, 4x1 -> 2x1.
        let mut data = Vec::new();
        for x in 0..4 {
            data.extend_from_slice(if x < 2 {
                &[0, 0, 255, 0]
            } else {
                &[255, 0, 0, 0]
            });
        }
        let out = scale_bgrx((4, 1), 16, &data, (2, 1)).unwrap();
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
        assert_eq!(&out[4..8], &[0, 0, 255, 255]);
        // 4x1 -> 1x1 averages red and blue.
        let one = scale_bgrx((4, 1), 16, &data, (1, 1)).unwrap();
        assert_eq!(&one[0..4], &[127, 0, 127, 255]);
    }

    #[test]
    fn row_padding_is_skipped() {
        // 2x1 pixels with 4 bytes of padding per row.
        let data = vec![0, 0, 255, 0, 0, 0, 255, 0, 9, 9, 9, 9];
        let out = scale_bgrx((2, 1), 12, &data, (1, 1)).unwrap();
        assert_eq!(&out[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn nonsense_sizes_and_short_data_are_refused_not_panicked_on() {
        let data = bgrx(4, 4, [1, 2, 3]);
        assert!(scale_bgrx((0, 4), 16, &data, (1, 1)).is_none());
        assert!(scale_bgrx((4, 4), 16, &data, (0, 1)).is_none());
        assert!(scale_bgrx((4, 4), 16, &data, (8, 8)).is_none(), "upscaling");
        assert!(
            scale_bgrx((4, 4), 8, &data, (2, 2)).is_none(),
            "stride too small"
        );
        assert!(
            scale_bgrx((4, 4), 16, &data[..20], (2, 2)).is_none(),
            "short"
        );
        assert!(scale_bgrx((u32::MAX, u32::MAX), 16, &data, (1, 1)).is_none());
    }

    #[test]
    fn a_small_window_is_not_enlarged() {
        assert_eq!(thumb_size((100, 50), (176, 110)), (100, 50));
        assert_eq!(thumb_size((1920, 1080), (176, 110)), (176, 99));
        assert_eq!(thumb_size((0, 0), (176, 110)), (1, 1));
    }
}
