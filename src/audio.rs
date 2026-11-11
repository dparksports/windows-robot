use crate::{log, Config, RUNNING};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::Instant;
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

/// Capture in f32 and emit chunks of 2048 interleaved i16 samples
/// (102024 stereo frames = exactly one AAC-LC frame when the fdk-aac feature is on).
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
/// Returns an error (recorded as a log line) if there is no microphone —
/// audio is optional and the writer carries on video-only.
pub fn run(_cfg: &Config, tx: crossbeam_channel::Sender<(u64, Vec<i16>)>) -> Result<()> {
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
            // interleaved f32 -> interleaved i16
            let samples: Vec<i16> = byte_buf
                .chunks_exact(4)
                .map(|p| {
                    let f = f32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                    (f.clamp(-1.0, 1.0) * 32767.0) as i16
                })
                .collect();
            let wall_ms = start.elapsed().as_millis() as u64;
            // If the writer is behind, drop this chunk rather than stall capture.
            if tx.try_send((wall_ms, samples)).is_err() {
                log!("writer behind; dropped an audio chunk");
            }
            chunks += 1;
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
