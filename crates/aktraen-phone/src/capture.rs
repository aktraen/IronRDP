//! Screen capture from the fbdev framebuffer (`/dev/graphics/fb0`, bochs-drm on both Android builds).

use core::num::{NonZeroU16, NonZeroUsize};
use core::time::Duration;
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;

use anyhow::{Context as _, bail, ensure};
use bytes::Bytes;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates, ServerError,
    ServerErrorExt as _, ServerResult,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

pub const FB_DEVICE: &str = "/dev/graphics/fb0";
pub const FRAME_INTERVAL: Duration = Duration::from_millis(50);

const FBIOGET_VSCREENINFO: libc::Ioctl = 0x4600;
const FBIOGET_FSCREENINFO: libc::Ioctl = 0x4602;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub width: u16,
    pub height: u16,
    pub stride: usize,
    pub yoffset: usize,
    pub format: PixelFormat,
}

impl Geometry {
    pub fn frame_len(&self) -> usize {
        self.stride * usize::from(self.height)
    }
}

/// The pixel format of a 32 bpp framebuffer, from its red/green/blue bit offsets.
pub fn pixel_format(bpp: u32, red: u32, green: u32, blue: u32) -> anyhow::Result<PixelFormat> {
    ensure!(bpp == 32, "{bpp} bpp framebuffer");
    match (red, green, blue) {
        (16, 8, 0) => Ok(PixelFormat::BgrX32),
        (0, 8, 16) => Ok(PixelFormat::RgbX32),
        (8, 16, 24) => Ok(PixelFormat::XRgb32),
        (24, 16, 8) => Ok(PixelFormat::XBgr32),
        _ => bail!("unsupported channel offsets R{red} G{green} B{blue}"),
    }
}

fn ioctl_buf(file: &File, request: libc::Ioctl, buf: &mut [u8]) -> anyhow::Result<()> {
    // SAFETY: `buf` is a live buffer at least as large as the kernel structure the request fills.
    let ret = unsafe { libc::ioctl(file.as_raw_fd(), request, buf.as_mut_ptr()) };
    if ret < 0 {
        return Err(std::io::Error::last_os_error()).context("framebuffer ioctl");
    }
    Ok(())
}

fn u32_at(buf: &[u8], offset: usize) -> u32 {
    buf.get(offset..offset + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_ne_bytes)
        .unwrap_or_default()
}

pub struct Framebuffer {
    file: File,
    geometry: Geometry,
}

impl Framebuffer {
    pub fn open() -> anyhow::Result<Self> {
        let file = File::open(FB_DEVICE).with_context(|| format!("open {FB_DEVICE}"))?;
        let mut var = [0u8; 160];
        let mut fix = [0u8; 80];
        ioctl_buf(&file, FBIOGET_VSCREENINFO, &mut var)?;
        ioctl_buf(&file, FBIOGET_FSCREENINFO, &mut fix)?;
        let width = u16::try_from(u32_at(&var, 0)).context("width")?;
        let height = u16::try_from(u32_at(&var, 4)).context("height")?;
        let yoffset = usize::try_from(u32_at(&var, 20)).context("yoffset")?;
        let format = pixel_format(u32_at(&var, 24), u32_at(&var, 32), u32_at(&var, 44), u32_at(&var, 56))?;
        let stride = usize::try_from(u32_at(&fix, 48)).context("stride")?;
        ensure!(width > 0 && height > 0, "empty framebuffer");
        ensure!(stride >= usize::from(width) * 4, "stride {stride} below width {width}");
        Ok(Self {
            file,
            geometry: Geometry {
                width,
                height,
                stride,
                yoffset,
                format,
            },
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub fn read_frame(&self) -> anyhow::Result<Vec<u8>> {
        let g = self.geometry;
        let mut frame = vec![0u8; g.frame_len()];
        let offset = u64::try_from(g.yoffset * g.stride).context("offset")?;
        self.file
            .read_exact_at(&mut frame, offset)
            .context("read framebuffer")?;
        Ok(frame)
    }
}

/// The smallest rectangle `(x, y, width, height)` in pixels that holds every difference, if any.
pub fn dirty_rect(prev: &[u8], next: &[u8], width: u16, height: u16, stride: usize) -> Option<(u16, u16, u16, u16)> {
    let row_len = usize::from(width) * 4;
    let mut top = None;
    let mut bottom = 0;
    let mut left = usize::from(width);
    let mut right = 0;
    for y in 0..usize::from(height) {
        let range = y * stride..y * stride + row_len;
        let (Some(a), Some(b)) = (prev.get(range.clone()), next.get(range)) else {
            break;
        };
        if a == b {
            continue;
        }
        top.get_or_insert(y);
        bottom = y;
        let first = a
            .chunks_exact(4)
            .zip(b.chunks_exact(4))
            .position(|(p, q)| p != q)
            .unwrap_or(0);
        let last = a
            .chunks_exact(4)
            .zip(b.chunks_exact(4))
            .rposition(|(p, q)| p != q)
            .unwrap_or(0);
        left = left.min(first);
        right = right.max(last);
    }
    let top = top?;
    Some((
        u16::try_from(left).ok()?,
        u16::try_from(top).ok()?,
        u16::try_from(right - left + 1).ok()?,
        u16::try_from(bottom - top + 1).ok()?,
    ))
}

fn bitmap(frame: &Bytes, g: Geometry, rect: (u16, u16, u16, u16)) -> Option<BitmapUpdate> {
    let (x, y, w, h) = rect;
    let start = usize::from(y) * g.stride + usize::from(x) * 4;
    let end = start + (usize::from(h) - 1) * g.stride + usize::from(w) * 4;
    Some(BitmapUpdate {
        x,
        y,
        width: NonZeroU16::new(w)?,
        height: NonZeroU16::new(h)?,
        format: g.format,
        data: frame.slice(start..end),
        stride: NonZeroUsize::new(g.stride)?,
    })
}

/// The server's display: every connection gets its own capture thread, which sends the first frame whole
/// and then only the changed rectangle.
pub struct FbDisplay {
    pub geometry: Geometry,
}

struct FbUpdates {
    receiver: mpsc::Receiver<DisplayUpdate>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for FbUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        Ok(self.receiver.recv().await)
    }
}

fn capture_loop(sender: &mpsc::Sender<DisplayUpdate>) -> anyhow::Result<()> {
    let fb = Framebuffer::open()?;
    let g = fb.geometry;
    let mut prev: Option<Bytes> = None;
    loop {
        let started = std::time::Instant::now();
        let frame = Bytes::from(fb.read_frame()?);
        let rect = match &prev {
            None => Some((0, 0, g.width, g.height)),
            Some(prev) => dirty_rect(prev, &frame, g.width, g.height, g.stride),
        };
        if let Some(update) = rect.and_then(|rect| bitmap(&frame, g, rect)) {
            if sender.blocking_send(DisplayUpdate::Bitmap(update)).is_err() {
                debug!("capture stopped: connection closed");
                return Ok(());
            }
            prev = Some(frame);
        } else if sender.is_closed() {
            return Ok(());
        }
        if let Some(rest) = FRAME_INTERVAL.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for FbDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: self.geometry.width,
            height: self.geometry.height,
        }
    }

    async fn updates(&mut self) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let (sender, receiver) = mpsc::channel(2);
        std::thread::Builder::new()
            .name("capture".to_owned())
            .spawn(move || {
                if let Err(error) = capture_loop(&sender) {
                    warn!(%error, "capture stopped");
                }
            })
            .map_err(|e| ServerError::io("spawn capture thread", e))?;
        Ok(Box::new(FbUpdates { receiver }))
    }
}

/// What `selftest` reports for CAPTURE: the framebuffer reads and is not uniformly black.
pub fn check() -> anyhow::Result<Geometry> {
    let fb = Framebuffer::open()?;
    let frame = fb.read_frame()?;
    let g = fb.geometry;
    let lit = (0..usize::from(g.height))
        .filter_map(|y| frame.get(y * g.stride..y * g.stride + usize::from(g.width) * 4))
        .any(|row| {
            row.chunks_exact(4)
                .any(|px| px.get(..3).is_some_and(|c| c.iter().any(|b| *b > 16)))
        });
    ensure!(lit, "framebuffer is black");
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_rect_bounds_the_changes() {
        let (w, h, stride) = (8u16, 6u16, 40usize);
        let prev = vec![0u8; stride * usize::from(h)];
        assert_eq!(dirty_rect(&prev, &prev, w, h, stride), None);
        let mut next = prev.clone();
        next[2 * stride + 3 * 4] = 1;
        next[4 * stride + 5 * 4 + 2] = 1;
        next[5 * stride + 33] = 9;
        assert_eq!(dirty_rect(&prev, &next, w, h, stride), Some((3, 2, 3, 3)));
    }

    #[test]
    fn pixel_formats() {
        assert_eq!(pixel_format(32, 16, 8, 0).unwrap(), PixelFormat::BgrX32);
        assert_eq!(pixel_format(32, 0, 8, 16).unwrap(), PixelFormat::RgbX32);
        assert!(pixel_format(16, 11, 5, 0).is_err());
    }
}
