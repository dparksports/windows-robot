use crate::{log, overlay::burn_timestamp, Config, RUNNING};
use anyhow::{Context, Result};
use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};
use nokhwa::Camera;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// A frame plus its capture time in milliseconds since session start (master clock).
pub type TimedFrame = (u64, image::RgbImage);

/// Pick the best camera format: highest area up to 1920x1080, then highest fps.
fn pick_format(camera: &mut Camera) -> Result<Option<nokhwa::utils::CameraFormat>> {
    let formats = camera
        .compatible_camera_formats()
        .context("querying camera formats")?;
    let best = formats
        .into_iter()
        .filter(|f| {
            let (w, h) = (f.width(), f.height());
            w * h <= 1920 * 1080 && f.frame_rate() <= 60 && w >= 320 && h >= 240 && w % 2 == 0 && h % 2 == 0
        })
        .max_by_key(|f| f.width() * f.height() * 1000 + f.frame_rate() as u32);
    Ok(best)
}

fn open_camera(index: CameraIndex) -> Result<(Camera, Option<nokhwa::utils::CameraFormat>)> {
    // Open with a broad request first, then refine if the camera negotiated
    // something excessive (> 1080p).
    let mut camera = Camera::new(
        index,
        RequestedFormat::new::<nokhwa::pixel_format::RgbFormat>(
            RequestedFormatType::AbsoluteHighestFrameRate,
        ),
    )
    .context("opening camera")?;
    if let Some(fmt) = pick_format(&mut camera)? {
        let cur = camera.camera_format();
        if cur.width() * cur.height() > fmt.width() * fmt.height() {
            camera
                .set_camera_requset(RequestedFormat::new::<nokhwa::pixel_format::RgbFormat>(
                    RequestedFormatType::Closest(fmt),
                ))
                .context("setting reduced camera format")?;
        }
        let negotiated = camera.camera_format();
        Ok((camera, Some(negotiated)))
    } else {
        Ok((camera, None))
    }
}

/// Real camera capture loop. Never blocks the camera on the encoder: if the writer
/// is behind, frames are dropped (counted).
pub fn run(cfg: &Config, index: CameraIndex, tx: crossbeam_channel::Sender<TimedFrame>) -> Result<()> {
    let start = Instant::now();
    let (mut camera, fmt) = open_camera(index.clone())?;
        if let Some(f) = &fmt {
            log!("camera opened: {}x{}@{}fps", f.width(), f.height(), f.frame_rate());
        } else {
            log!("camera opened (format unknown; using negotiated default)");
        }
    camera.open_stream().context("opening camera stream")?;

    // Time-lapse sampling schedule.
    let every = cfg.every.map(Duration::from_secs_f64);
    let mut next_shot = Instant::now();
    let mut dropped = 0usize;

    'outer: loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        // frame() blocks until the camera delivers; transient failures reopen with backoff.
        let frame = match camera.frame() {
            Ok(f) => f,
            Err(e) => {
                log!("frame error: {e}; reopening camera");
                for attempt in 1..=12u32 {
                    if !RUNNING.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                    std::thread::sleep(Duration::from_secs(attempt.min(10) as u64));
                            match open_camera(index.clone()) {
                                Ok((c, f2)) => {
                                    camera = c;
                                    if let Some(f) = f2 {
                                        log!("reopened at {}x{}@{}", f.width(), f.height(), f.frame_rate());
                                    }
                            camera.open_stream().context("reopening camera stream")?;
                            log!("camera recovered");
                            continue 'outer;
                        }
                        Err(_) => continue,
                    }
                }
                anyhow::bail!("camera unrecoverable after retries");
            }
        };

        // In time-lapse mode, act only when the sampling interval elapses.
        if let Some(every) = every {
            let now = Instant::now();
            if now < next_shot {
                continue;
            }
            // If we fell far behind (e.g. machine slept), reschedule from now.
            next_shot = if now - next_shot > every * 3 { now + every } else { next_shot + every };
        }

        let mut img = frame
            .decode_image::<nokhwa::pixel_format::RgbFormat>()
            .context("decoding frame to RGB")?;
        burn_timestamp(&mut img, chrono::Local::now());
        let wall_ms = start.elapsed().as_millis() as u64;

        match tx.try_send((wall_ms, img)) {
            Ok(()) => {}
            Err(_) => {
                dropped += 1;
                if dropped % 300 == 1 {
                    log!("writer behind; dropped {dropped} frames so far");
                }
            }
        }
    }
    log!("capture loop ended (dropped {dropped} frames total)");
    Ok(())
}

/// Synthetic source: 1280x720 @ ~30fps moving pattern, for CI and pipeline tests
/// on machines with no camera.
pub fn run_test_source(cfg: &Config, tx: crossbeam_channel::Sender<TimedFrame>) -> Result<()> {
    let start = Instant::now();
    let (w, h) = (1280u32, 720u32);
    let every = cfg.every.map(Duration::from_secs_f64);
    let mut next_shot = Instant::now();
    let mut t = 0f32;
    log!("test source: {w}x{h}@30fps");
    loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        let frame_start = Instant::now();
        t += 1.0 / 30.0;
        let mut img = image::RgbImage::new(w, h);
        let bx = ((t * 120.0) as i32 % (w as i32 - 80)) as u32;
        for y in 0..h {
            let g = (y * 255 / h) as u8;
            for x in 0..w {
                img.put_pixel(x, y, image::Rgb([40, g, 120]));
            }
        }
        for y in 0..60u32 {
            for x in 0..80u32 {
                img.put_pixel(bx + x, 300 + y, image::Rgb([255, 180, 0]));
            }
        }
        burn_timestamp(&mut img, chrono::Local::now());
        let wall_ms = start.elapsed().as_millis() as u64;
        if tx.try_send((wall_ms, img)).is_err() {
            log!("test source: writer behind, frame dropped");
        }

        // Pace to 30fps; in time-lapse mode emit on the sampling schedule instead.
        match every {
            Some(e) => {
                next_shot += e;
                let wait = next_shot.saturating_duration_since(Instant::now());
                std::thread::sleep(wait);
            }
            None => {
                let spent = frame_start.elapsed();
                if spent < Duration::from_secs_f64(1.0 / 30.0) {
                    std::thread::sleep(Duration::from_secs_f64(1.0 / 30.0) - spent);
                }
            }
        }
    }
    Ok(())
}
