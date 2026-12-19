use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use image::{
    Rgb, RgbImage, RgbaImage,
    imageops::{self, FilterType},
};
use windows::Win32::Foundation::RECT;

use crate::config::FitMode;

pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);
pub const POLL_INTERVAL: Duration = Duration::from_millis(16);
pub const HANDOFF_TIME: Duration = Duration::from_millis(750);

#[derive(Clone, Copy)]
pub struct Canvas {
    pub rect: RECT,
    pub background: [u8; 3],
    pub fit: FitMode,
}

pub enum Update<'a> {
    Waiting,
    Frame(Frame<'a>),
    Finished,
}

pub struct Frame<'a> {
    current: &'a RgbImage,
    target: &'a RgbImage,
    alpha: u8,
}

impl Frame<'_> {
    pub fn dimensions(&self) -> (u32, u32) {
        self.current.dimensions()
    }

    pub fn draw_bgra(&self, pixels: &mut [u8]) {
        for ((destination, current), target) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.current.as_raw().as_chunks::<3>().0)
            .zip(self.target.as_raw().as_chunks::<3>().0)
        {
            *destination = [
                mix(current[2], target[2], self.alpha),
                mix(current[1], target[1], self.alpha),
                mix(current[0], target[0], self.alpha),
                255,
            ];
        }
    }
}

pub trait FadeOverlay {
    fn present(&mut self, frame: Frame<'_>) -> Result<(), String>;
}

pub struct Crossfade {
    pub rect: RECT,
    duration: Duration,
    rendered: Receiver<Result<(RgbImage, RgbImage), String>>,
    running: Option<RunningFade>,
}

struct RunningFade {
    current: RgbImage,
    target: RgbImage,
    started: Instant,
    next_frame: Instant,
}

impl RunningFade {
    fn frame(&self, alpha: u8) -> Frame<'_> {
        Frame {
            current: &self.current,
            target: &self.target,
            alpha,
        }
    }
}

impl Crossfade {
    fn new(
        rect: RECT,
        duration: Duration,
        rendered: Receiver<Result<(RgbImage, RgbImage), String>>,
    ) -> Self {
        Self {
            rect,
            duration,
            rendered,
            running: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn scripted(
        rect: RECT,
        duration: Duration,
        result: Result<(RgbImage, RgbImage), String>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        sender.send(result).unwrap();
        Self::new(rect, duration, receiver)
    }

    pub fn start(
        current: PathBuf,
        target: PathBuf,
        canvas: Canvas,
        duration: Duration,
    ) -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("wallset-crossfade".into())
            .spawn(move || {
                let images = load(&current, &canvas)
                    .and_then(|current| load(&target, &canvas).map(|target| (current, target)));
                let _ = sender.send(images);
            })
            .map_err(|error| error.to_string())?;
        Ok(Self::new(canvas.rect, duration, receiver))
    }

    pub fn advance(&mut self, now: Instant) -> Result<Update<'_>, String> {
        if self.running.is_none() {
            match self.rendered.try_recv() {
                Ok(Ok((current, target))) => {
                    self.running = Some(RunningFade {
                        current,
                        target,
                        started: now,
                        next_frame: now,
                    });
                }
                Ok(Err(error)) => return Err(error),
                Err(TryRecvError::Disconnected) => {
                    return Err("The crossfade renderer stopped".into());
                }
                Err(TryRecvError::Empty) => return Ok(Update::Waiting),
            }
        }

        let running = self
            .running
            .as_mut()
            .expect("the renderer prepared the fade");
        let elapsed = now.duration_since(running.started);
        if elapsed >= self.duration {
            return Ok(Update::Finished);
        }
        if now < running.next_frame {
            return Ok(Update::Waiting);
        }

        let frame_ms = FRAME_INTERVAL.as_millis() as u64;
        let next_ms = (elapsed.as_millis() as u64 / frame_ms + 1) * frame_ms;
        running.next_frame = running.started + Duration::from_millis(next_ms);
        let alpha = (255.0 * elapsed.as_secs_f64() / self.duration.as_secs_f64()).round() as u8;
        Ok(Update::Frame(running.frame(alpha)))
    }

    pub fn final_frame(&self) -> Option<Frame<'_>> {
        self.running.as_ref().map(|fade| fade.frame(255))
    }
}

pub fn clear_legacy_frames(cache: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(cache) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && name
                .to_str()
                .and_then(|name| name.strip_prefix("frame-"))
                .and_then(|name| {
                    name.strip_suffix("-a.jpg")
                        .or_else(|| name.strip_suffix("-b.jpg"))
                })
                .is_some_and(|sequence| sequence.parse::<u64>().is_ok())
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn load(path: &Path, canvas: &Canvas) -> Result<RgbImage, String> {
    let width = canvas.rect.right - canvas.rect.left;
    let height = canvas.rect.bottom - canvas.rect.top;
    if width <= 0 || height <= 0 {
        return Err("The monitor has no usable wallpaper area".into());
    }
    let reader = image::ImageReader::open(path)
        .map_err(|error| format!("Cannot open {}: {error}", path.display()))?;
    let image = reader
        .decode()
        .map_err(|error| format!("Cannot decode {}: {error}", path.display()))?
        .into_rgba8();
    Ok(render(
        &image,
        width as u32,
        height as u32,
        canvas.fit,
        canvas.background,
    ))
}

fn render(
    image: &RgbaImage,
    width: u32,
    height: u32,
    fit: FitMode,
    background: [u8; 3],
) -> RgbImage {
    let resized = match fit {
        FitMode::Stretch => Some(imageops::resize(image, width, height, FilterType::Triangle)),
        FitMode::Fill => Some(render_fill(image, width, height)),
        FitMode::Fit => {
            let scale = (f64::from(width) / f64::from(image.width()))
                .min(f64::from(height) / f64::from(image.height()));
            let scaled_width = (f64::from(image.width()) * scale).round().max(1.0) as u32;
            let scaled_height = (f64::from(image.height()) * scale).round().max(1.0) as u32;
            Some(imageops::resize(
                image,
                scaled_width,
                scaled_height,
                FilterType::Triangle,
            ))
        }
        FitMode::Center | FitMode::Tile => None,
    };
    let source = resized.as_ref().unwrap_or(image);
    let offset_x = (i64::from(width) - i64::from(source.width())).div_euclid(2);
    let offset_y = (i64::from(height) - i64::from(source.height())).div_euclid(2);

    RgbImage::from_fn(width, height, |x, y| {
        let pixel = if fit == FitMode::Tile {
            source.get_pixel_checked(x % source.width(), y % source.height())
        } else {
            source.get_pixel_checked(
                (i64::from(x) - offset_x) as u32,
                (i64::from(y) - offset_y) as u32,
            )
        };
        pixel.map_or(Rgb(background), |rgba| {
            Rgb(std::array::from_fn(|channel| {
                mix(background[channel], rgba[channel], rgba[3])
            }))
        })
    })
}

fn render_fill(image: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    let scale = (f64::from(width) / f64::from(image.width()))
        .max(f64::from(height) / f64::from(image.height()));
    if scale >= 1.0 {
        // Sample the centered viewport directly, including fractional source pixels.
        // Allocating a fully scaled panoramic or portrait image can be much larger than the monitor.
        return sample_centered(image, width, height, scale);
    }

    // Keep a filter's worth of padding on each side so the downscale can sample
    // across the viewport edges while keeping its intermediate close to monitor size.
    let trim = |source: u32, output: u32| {
        ((f64::from(source) - f64::from(output) / scale) / 2.0 - 1.0 / scale)
            .floor()
            .max(0.0) as u32
    };
    let trim_x = trim(image.width(), width);
    let trim_y = trim(image.height(), height);
    let (crop_width, crop_height) = (image.width() - 2 * trim_x, image.height() - 2 * trim_y);
    let crop = imageops::crop_imm(image, trim_x, trim_y, crop_width, crop_height);
    let scaled = imageops::resize(
        &*crop,
        ((f64::from(crop_width) * scale).round() as u32).max(width),
        ((f64::from(crop_height) * scale).round() as u32).max(height),
        FilterType::Triangle,
    );
    let extra_x = scaled.width() - width;
    let extra_y = scaled.height() - height;
    if extra_x.is_multiple_of(2) && extra_y.is_multiple_of(2) {
        imageops::crop_imm(&scaled, extra_x / 2, extra_y / 2, width, height).to_image()
    } else {
        sample_centered(&scaled, width, height, 1.0)
    }
}

fn sample_centered(image: &RgbaImage, width: u32, height: u32, scale: f64) -> RgbaImage {
    let source_coordinate = |position: u32, output_size: u32, source_size: u32| {
        let from_center = (f64::from(position) + 0.5 - f64::from(output_size) / 2.0) / scale;
        let source_edge = f64::from(source_size - 1);
        (from_center + source_edge / 2.0).clamp(0.0, source_edge) as f32
    };
    RgbaImage::from_fn(width, height, |x, y| {
        let x = source_coordinate(x, width, image.width());
        let y = source_coordinate(y, height, image.height());
        imageops::interpolate_bilinear(image, x, y)
            .expect("coordinates are inside the source image")
    })
}

fn mix(current: u8, target: u8, alpha: u8) -> u8 {
    let alpha = u16::from(alpha);
    ((u16::from(current) * (255 - alpha) + u16::from(target) * alpha + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn fit_modes_scale_crop_letterbox_and_tile() {
        let red = Rgba([255, 0, 0, 255]);
        let blue = Rgba([0, 0, 255, 255]);
        let source = RgbaImage::from_fn(2, 1, |x, _| if x == 0 { red } else { blue });
        let background = [0, 255, 0];
        let fit = render(&source, 4, 4, FitMode::Fit, background);
        assert_eq!(*fit.get_pixel(0, 0), Rgb(background));
        assert_eq!(*fit.get_pixel(0, 1), Rgb([255, 0, 0]));
        assert_eq!(*fit.get_pixel(3, 2), Rgb([0, 0, 255]));
        let fill = render(&source, 4, 4, FitMode::Fill, background);
        assert_eq!(*fill.get_pixel(0, 0), Rgb([223, 0, 32]));
        assert_eq!(*fill.get_pixel(3, 0), Rgb([32, 0, 223]));
        let portrait = imageops::rotate90(&source);
        let fill = render(&portrait, 4, 4, FitMode::Fill, background);
        assert_eq!(*fill.get_pixel(0, 0), Rgb([223, 0, 32]));
        assert_eq!(*fill.get_pixel(0, 3), Rgb([32, 0, 223]));
        let stretch = render(&source, 4, 4, FitMode::Stretch, background);
        assert_eq!(*stretch.get_pixel(0, 3), Rgb([255, 0, 0]));
        assert_eq!(*stretch.get_pixel(3, 3), Rgb([0, 0, 255]));
        let center = render(&source, 4, 3, FitMode::Center, background);
        assert_eq!(*center.get_pixel(0, 1), Rgb(background));
        assert_eq!(*center.get_pixel(1, 1), Rgb([255, 0, 0]));
        assert_eq!(*center.get_pixel(2, 1), Rgb([0, 0, 255]));
        let tile = render(&source, 4, 3, FitMode::Tile, background);
        assert_eq!(*tile.get_pixel(2, 2), Rgb([255, 0, 0]));
        assert_eq!(*tile.get_pixel(3, 2), Rgb([0, 0, 255]));
    }

    #[test]
    fn fill_remains_centered_when_downscaling_leaves_an_odd_margin() {
        let source = RgbaImage::from_fn(10, 4, |x, _| {
            if x < 5 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let fill = render(&source, 2, 2, FitMode::Fill, [0; 3]);
        let [red, _, blue] = fill.get_pixel(0, 0).0;
        assert!(red > blue && blue > 0);
        assert_eq!(fill.get_pixel(1, 0).0, [blue, 0, red]);
    }

    #[test]
    fn transparent_pixels_use_the_desktop_background_and_frames_blend_rgb() {
        let image = RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 0]));
        let from = render(&image, 1, 1, FitMode::Center, [0, 100, 200]);
        let to = RgbImage::from_pixel(1, 1, Rgb([200, 100, 0]));
        let mut pixels = [0; 4];
        Frame {
            current: &from,
            target: &to,
            alpha: 128,
        }
        .draw_bgra(&mut pixels);
        assert_eq!(pixels, [100, 100, 100, 255]);
        Frame {
            current: &from,
            target: &to,
            alpha: 255,
        }
        .draw_bgra(&mut pixels);
        assert_eq!(pixels, [0, 100, 200, 255]);
    }
}
