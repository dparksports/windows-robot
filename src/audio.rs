use crate::capture::AdaptiveShared;
use crate::events::{EventKind, SoundDetector};
use crate::{log, Config, RUNNING};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

/// Capture in f32 and emit chunks of 2048 interleaved i16 samples
/// (1024 stereo frames = exactly one AAC-LC frame when the fdk-aac feature is on).
/// 2048 samples * 2 ch * 4 bytes(f32) = 16384 bytes per chunk.
const CHUNK_BYTES: usize = 16_384;

pub fn probe_default_mic() -> Result<String> {
    let _ = wasapi::initialize_mta();
    let enumerator = DeviceEnumerator::new().context("creating device enumerator")?;
    let device = enumerator
        .get_default_device(Direction::Capture)
        .context("no default capture device")?;
    device.get_friendlyname().context("reading mic name")
}

/// Microphone capture loop, adapted from the `wasapi` crate's own record example:
/// event-driven shared mode with autoconvert into 48 kHz stereo f32.
///
/// With `shared` (adaptive mode): chunks are only forwarded while the gate is
/// active (motion or sound within post-roll); a pre-roll ring is flushed on
/// transition. Returns an error (logged) if there is no microphone — audio is
/// optional.
pub fn run(
    cfg: &Config,
    tx: crossbeam_channel::Sender<(u64, Vec<i16>)>,
    shared: Option<Arc<AdaptiveShared>>,
) -> Result<()> {
    let _ = wasapi::initialize_mta();
    let start = Instant::now();

    let enumerator = DeviceEnumerator::new().context("creating device enumerator")?;
    let device = enumerator
        .get_default_device(Direction::Capture)
        .context("no default microphone; recording video only")?;
    let name = device.get_friendlyname().unwrap_or_else(|_| "unknown".into());
    log!("microphone: {name}");

    let mut audio_client = device.get_iaudioclient().context("getting audio client")?;
    let desired = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let (_, min_time) = audio_client.get_device_period().context("device period")?;
    audio_client
        .initialize_client(
            &desired,
            Direction::Capture,
            StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: min_time,
            },
            None,
        )
        .context("initializing WASAPI capture")?;
    let h_event = audio_client.set_get_eventhandle().context("capture event")?;
    let capture = audio_client.get_audiocaptureclient().context("capture client")?;
    audio_client.start_stream().context("starting capture")?;

    let mut queue: VecDeque<u8> = VecDeque::with_capacity(CHUNK_BYTES * 8);
    let mut byte_buf: Vec<u8> = Vec::with_capacity(CHUNK_BYTES);
    let mut chunks = 0u64;

    let mut det = shared.as_ref().map(|_| SoundDetector::new());
    let mut ring: VecDeque<(u64, Vec<i16>)> = VecDeque::new();
    let mut was_active = false;
    if shared.is_some() {
        if cfg.audio == crate::AudioMode::Wav {
            log!("adaptive + wav: sidecar will contain event-window audio only (no timestamps in WAV); prefer the AAC build for gap-accurate audio");
        }
    }

    loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        capture
            .read_from_device_to_deque(&mut queue)
            .context("reading capture buffer")?;
        while queue.len() >= CHUNK_BYTES {
            byte_buf.clear();
            byte_buf.extend(queue.drain(..CHUNK_BYTES));
            let samples: Vec<i16> = byte_buf
                .chunks_exact(4)
                .map(|p| {
                    let f = f32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                    (f.clamp(-1.0, 1.0) * 32767.0) as i16
                })
                .collect();
            let wall_ms = start.elapsed().as_millis() as u64;
            chunks += 1;

            if let (Some(s), Some(d)) = (&shared, det.as_mut()) {
                let headroom = d.process(&samples);
                let loud = d.loud(headroom, cfg.sound_sens);
                if loud {
                    s.gate.trigger(EventKind::Sound, wall_ms);
                    if !was_active {
                        // sound event: no frame in hand here; the capture thread
                        // carries frames. Notify with metadata only.
                        s.sink.fire(EventKind::Sound, wall_ms, None);
                    }
                }
                // telemetry every ~30 s (700 chunks): headroom vs threshold
                if chunks % 700 == 0 {
                    log!(
                        "adaptive: sound headroom {headroom:.1} dB (trigger > {:.1}), gate active: {}",
                        cfg.sound_sens,
                        s.gate.active(wall_ms, (cfg.post_roll * 1000.0) as u64)
                    );
                }
                let active = s.gate.active(wall_ms, (cfg.post_roll * 1000.0) as u64);
                if active && !was_active {
                    for (t, r) in ring.drain(..) {
                        let _ = tx.try_send((t, r));
                    }
                }
                was_active = active;
                if active {
                    let _ = tx.try_send((wall_ms, samples));
                } else {
                    ring.push_back((wall_ms, samples));
                    // bound the ring to ~2x pre-roll (samples: ~42ms per chunk)
                    let max_items = (((cfg.pre_roll * 1000.0) as u64).max(2000) / 43) * 2;
                    while ring.len() as u64 > max_items {
                        ring.pop_front();
                    }
                }
                if chunks == 1 {
                    log!("first audio chunk captured (adaptive)");
                }
                continue;
            }

            // continuous mode
            let _ = tx.try_send((wall_ms, samples));
            if chunks == 1 {
                log!("first audio chunk captured");
            }
        }
        if h_event.wait_for_event(2000).is_err() {
            log!("audio event timeout; stopping audio capture");
            break;
        }
    }
    let _ = audio_client.stop_stream();
    log!("audio loop ended after {chunks} chunks");
    Ok(())
}
