use crate::events::{EventGate, EventSink, MotionDetector, EventKind};
use crate::{log, overlay::burn_timestamp, Config, RUNNING};
use anyhow::{Context, Result};
use nokhwa::utils::{CameraIndex, RequestedFormat, RequestedFormatType};
use nokhwa::Camera;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// A frame plus its capture time in milliseconds since session start (master clock).
pub type TimedFrame = (u64, image::RgbImage);

/// Shared between the capture and audio threads; each thread keeps its own
/// detector + ring locally.
pub struct AdaptiveShared {
    pub gate: Arc<EventGate>,
    pub sink: EventSink,
}

/// Local adaptive state for the capture loop.
struct CaptureAdaptive {
    motion: MotionDetector,
    ring: VecDeque<(u64, chrono::DateTime<chrono::Local>, image::RgbImage)>, // raw, un-burned
    was_active: bool,
    next_idle_shot: u64,
    idle_every_ms: u64,
    pre_roll_ms: u64,
    post_roll_ms: u64,
    motion_sens: f32,
}

fn send_frame(tx: &crossbeam_channel::Sender<TimedFrame>, dropped: &mut usize, f: TimedFrame) {
    match tx.try_send(f) {
        Ok(()) => {}
        Err(_) => {
            *dropped += 1;
            if *dropped % 300 == 1 {
                log!("writer behind; dropped {dropped} frames so far");
            }
        }
    }
}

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
/// is behind, frames are dropped (counted). With `adaptive`, runs the motion
/// detector on the raw frame and switches between full-rate and sparse idle
/// sampling with a pre-roll ring.
pub fn run(
    cfg: &Config,
    index: CameraIndex,
    tx: crossbeam_channel::Sender<TimedFrame>,
    shared: Option<Arc<AdaptiveShared>>,
) -> Result<()> {
    let start = Instant::now();
    let (mut camera, fmt) = open_camera(index.clone())?;
    if let Some(f) = &fmt {
        log!("camera opened: {}x{}@{}fps", f.width(), f.height(), f.frame_rate());
    } else {
        log!("camera opened (format unknown; using negotiated default)");
    }
    camera.open_stream().context("opening camera stream")?;

    // Time-lapse sampling schedule (legacy mode).
    let every = cfg.every.map(Duration::from_secs_f64);
    let mut next_shot = Instant::now();
    let mut dropped = 0usize;

    let mut ad = shared.clone().map(|s| CaptureAdaptive {
        motion: MotionDetector::new(cfg.motion_sens),
        ring: VecDeque::new(),
        was_active: false,
        next_idle_shot: 0,
        idle_every_ms: (cfg.idle_every * 1000.0) as u64,
        pre_roll_ms: (cfg.pre_roll * 1000.0) as u64,
        post_roll_ms: (cfg.post_roll * 1000.0) as u64,
        motion_sens: cfg.motion_sens,
    });
    if let Some(a) = &ad {
        log!(
            "adaptive: idle every {} s, pre-roll {} s, post-roll {} s",
            cfg.idle_every,
            cfg.pre_roll,
            cfg.post_roll
        );
    }

    'outer: loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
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

        let mut img = frame
            .decode_image::<nokhwa::pixel_format::RgbFormat>()
            .context("decoding frame to RGB")?;
        let wall_ms = start.elapsed().as_millis() as u64;
        let now = chrono::Local::now();

        if let (Some(s), Some(a)) = (&shared, ad.as_mut()) {
            // 1) motion detection on the RAW frame (pre-overlay)
            let score = a.motion.process(&img);
            if score > a.motion_sens {
                s.gate.trigger(EventKind::Motion, wall_ms);
                if !a.was_active {
                    s.sink.fire(EventKind::Motion, wall_ms, Some(&img));
                }
            }
            let active = s.gate.active(wall_ms, a.post_roll_ms);

            // 2) idle -> event transition: flush pre-roll ring first
            if active && !a.was_active {
                for (t, when, mut rimg) in a.ring.drain(..) {
                    burn_timestamp(&mut rimg, when);
                    send_frame(&tx, &mut dropped, (t, rimg));
                }
            }
            a.was_active = active;

            // 3) full-rate while active
            if active {
                burn_timestamp(&mut img, now);
                send_frame(&tx, &mut dropped, (wall_ms, img));
                continue;
            }

            // 4) idle: keep raw frames in the ring (bounded by ~2x pre-roll),
            //    emit one burned frame per idle interval
            a.ring.push_back((wall_ms, now, img));
            let keep = Duration::from_millis((a.pre_roll_ms.max(2000)) * 2);
            while a
                .ring
                .front()
                .map(|(t, _, _)| start.elapsed().saturating_sub(Duration::from_millis(*t)) > keep)
                .unwrap_or(false)
            {
                a.ring.pop_front();
            }
            if wall_ms >= a.next_idle_shot {
                a.next_idle_shot = wall_ms + a.idle_every_ms;
                if let Some((t, when, mut rimg)) = a.ring.pop_back() {
                    burn_timestamp(&mut rimg, when);
                    send_frame(&tx, &mut dropped, (t, rimg));
                }
            }
            continue;
        }

        // legacy modes: continuous or fixed time-lapse
        if let Some(every) = every {
            let nowi = Instant::now();
            if nowi < next_shot {
                continue;
            }
            next_shot = if nowi - next_shot > every * 3 {
                nowi + every
            } else {
                next_shot + every
            };
        }
        burn_timestamp(&mut img, now);
        send_frame(&tx, &mut dropped, (wall_ms, img));
    }
    log!("capture loop ended (dropped {dropped} frames total)");
    Ok(())
}

/// Synthetic source: 1280x720 @ ~30fps, for CI and pipeline tests on machines
/// with no camera. In adaptive mode the pattern alternates so tests are
/// deterministic: the box moves for 3 s (motion events), parks for 7 s (idle).
pub fn run_test_source(
    cfg: &Config,
    tx: crossbeam_channel::Sender<TimedFrame>,
    shared: Option<Arc<AdaptiveShared>>,
) -> Result<()> {
    let start = Instant::now();
    let (w, h) = (1280u32, 720u32);
    let mut t = 0f32;
    let mut dropped = 0usize;
    let mut parked_x: u32 = 0;
    let mut ad = shared.clone().map(|s| CaptureAdaptive {
        motion: MotionDetector::new(cfg.motion_sens),
        ring: VecDeque::new(),
        was_active: false,
        next_idle_shot: 0,
        idle_every_ms: (cfg.idle_every * 1000.0) as u64,
        pre_roll_ms: (cfg.pre_roll * 1000.0) as u64,
        post_roll_ms: (cfg.post_roll * 1000.0) as u64,
        motion_sens: cfg.motion_sens,
    });
    log!("test source: {w}x{h}@30fps{}", if ad.is_some() { " (adaptive pattern: 2s move / 18s park)" } else { "" });
    loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        let frame_start = Instant::now();
        t += 1.0 / 30.0;
        let moving = ad.is_none() || (t % 20.0) < 2.0; // 2s move / 18s park when adaptive
        let mut img = image::RgbImage::new(w, h);
        if moving {
            parked_x = ((t * 120.0) as i32 % (w as i32 - 160)) as u32;
        }
        let bx = parked_x;
        for y in 0..h {
            let g = (y * 255 / h) as u8;
            for x in 0..w {
                img.put_pixel(x, y, image::Rgb([40, g, 120]));
            }
        }
        for y in 0..120u32 {
            for x in 0..160u32 {
                img.put_pixel(bx + x, 280 + y, image::Rgb([255, 180, 0]));
            }
        }
        let wall_ms = start.elapsed().as_millis() as u64;
        let now = chrono::Local::now();

        if let (Some(s), Some(a)) = (&shared, ad.as_mut()) {
            let score = a.motion.process(&img);
            if score > a.motion_sens {
                s.gate.trigger(EventKind::Motion, wall_ms);
                if !a.was_active {
                    s.sink.fire(EventKind::Motion, wall_ms, Some(&img));
                }
            }
            let active = s.gate.active(wall_ms, a.post_roll_ms);
            if active && !a.was_active {
                for (tm, when, mut rimg) in a.ring.drain(..) {
                    burn_timestamp(&mut rimg, when);
                    send_frame(&tx, &mut dropped, (tm, rimg));
                }
            }
            a.was_active = active;
            if active {
                burn_timestamp(&mut img, now);
                send_frame(&tx, &mut dropped, (wall_ms, img));
            } else {
                a.ring.push_back((wall_ms, now, img));
                let keep = Duration::from_millis((a.pre_roll_ms.max(2000)) * 2);
                while a
                    .ring
                    .front()
                    .map(|(tm, _, _)| start.elapsed().saturating_sub(Duration::from_millis(*tm)) > keep)
                    .unwrap_or(false)
                {
                    a.ring.pop_front();
                }
                if wall_ms >= a.next_idle_shot {
                    a.next_idle_shot = wall_ms + a.idle_every_ms;
                    if let Some((tm, when, mut rimg)) = a.ring.pop_back() {
                        burn_timestamp(&mut rimg, when);
                        send_frame(&tx, &mut dropped, (tm, rimg));
                    }
                }
            }
        } else {
            burn_timestamp(&mut img, now);
            if tx.try_send((wall_ms, img)).is_err() {
                log!("test source: writer behind, frame dropped");
            }
        }

        let spent = frame_start.elapsed();
        if spent < Duration::from_secs_f64(1.0 / 30.0) {
            std::thread::sleep(Duration::from_secs_f64(1.0 / 30.0) - spent);
        }
    }
    Ok(())
}
