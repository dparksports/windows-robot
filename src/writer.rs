use crate::{log, AudioMode, Config, RUNNING};
use anyhow::{Context, Result};
use bytes::Bytes;
use chrono::Local;
use mp4::{AvcConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};
#[cfg(feature = "fdk-aac")]
use mp4::{AacConfig, ChannelConfig, SampleFreqIndex};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

const VIDEO_TIMESCALE: u64 = 90_000;
const AUDIO_TIMESCALE: u64 = 48_000;
/// AAC-LC: 1024 samples per frame (per channel).
#[cfg_attr(not(feature = "fdk-aac"), allow(dead_code))]
const AAC_SAMPLES_PER_FRAME: u32 = 1024;
/// i16 samples (interleaved) consumed per AAC frame: 1024 frames * 2 channels.
#[cfg_attr(not(feature = "fdk-aac"), allow(dead_code))]
const AAC_IN_SAMPLES: usize = 2048;
/// Video sample duration fallback (last frame of a segment): 1/30 s.
#[cfg_attr(not(test), allow(dead_code))]
const FALLBACK_VDUR: u32 = 3_000;

/// A video sample waiting for its duration (which is only known when the next
/// frame arrives — real capture cadence, not a hardcoded fps).
struct PendingV {
    wall_ms: u64,
    bytes: Vec<u8>,
    is_sync: bool,
}

struct SegState {
    v_track: Option<u32>,
    a_track: Option<u32>,
    next_track_id: u32,
    v_pts: u64,     // next video start_time (video timescale)
    v_media: u64,   // video media duration written (video timescale)
    a_media: u64,   // audio media duration written (audio timescale)
    a_sample_i: u64,
    bytes_written: u64,
}

pub fn run(
    cfg: &Config,
    mut vrx: crossbeam_channel::Receiver<(u64, image::RgbImage)>,
    mut arx: crossbeam_channel::Receiver<(u64, Vec<i16>)>,
) -> Result<Vec<PathBuf>> {
    let mut segments: Vec<PathBuf> = Vec::new();
    let audio_wanted = cfg.audio != AudioMode::Off;
    // Fixed output sample duration in time-lapse mode.
    let tl_vdur = (VIDEO_TIMESCALE / cfg.play_fps.max(1) as u64).max(1) as u32;

    loop {
        // ------------------------------------------------ new segment ---------
        let seg_start = Local::now();
        let base = seg_start.format("%Y%m%d_%H%M%S").to_string();
        let mut path = cfg.out_dir.join(format!("tl_{base}.mp4"));
        let mut alt = 1;
        while path.exists() {
            path = cfg.out_dir.join(format!("tl_{base}_{alt}.mp4"));
            alt += 1;
        }
        log!("segment start: {}", path.display());
        let file =
            std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        let mut mux = Mp4Writer::write_start(
            file,
            &Mp4Config {
                major_brand: FourCC::from(*b"isom"),
                minor_version: 512,
                compatible_brands: vec![
                    FourCC::from(*b"isom"),
                    FourCC::from(*b"iso2"),
                    FourCC::from(*b"avc1"),
                    FourCC::from(*b"mp41"),
                ],
                timescale: 1000,
            },
        )
        .context("starting mp4 writer")?;

        let mut enc: Option<openh264::encoder::Encoder> = None; // created on first frame (dims known)
        #[cfg(feature = "fdk-aac")]
        let mut aac: Option<fdk_aac::enc::Encoder> =
            if cfg.audio == AudioMode::Aac { Some(new_aac_encoder()?) } else { None };
        #[cfg(not(feature = "fdk-aac"))]
        let mut _aac: Option<std::convert::Infallible> = None;

        let mut wav: Option<WavSidecar> = if cfg.audio == AudioMode::Wav {
            let wpath = path.with_extension("wav");
            Some(
                WavSidecar::create(&wpath)
                    .with_context(|| format!("creating {}", wpath.display()))?,
            )
        } else {
            None
        };

        let mut st = SegState {
            v_track: None,
            a_track: None,
            next_track_id: 0,
            v_pts: 0,
            v_media: 0,
            a_media: 0,
            a_sample_i: 0,
            bytes_written: 0,
        };
        let mut sps: Vec<u8> = Vec::new();
        let mut pps: Vec<u8> = Vec::new();
        let mut pending: Option<PendingV> = None;
        #[allow(unused_mut)]
        let mut _aac_in: Vec<i16> = Vec::with_capacity(AAC_IN_SAMPLES * 4);
        let mut v_done = false;
        let mut a_done = !audio_wanted;

        let mut rotate = false;
        let mut stop_all = false;

        loop {
            crossbeam_channel::select! {
                recv(vrx) -> msg => match msg {
                    Ok((wall_ms, img)) => {
                        let img = even_dims(img);
                        if enc.is_none() {
                            enc = Some(new_encoder(cfg, img.width(), img.height())?);
                        }
                        let e = enc.as_mut().unwrap();
                        let yuv = openh264::formats::YUVBuffer::from_rgb_source(
                            openh264::formats::RgbSliceU8::new(
                                img.as_raw(),
                                (img.width() as usize, img.height() as usize),
                            ),
                        );
                        let bs = e.encode(&yuv).context("h264 encode failed")?;
                        let is_sync = matches!(
                            bs.frame_type(),
                            openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I
                        );
                        let (sample, got_sps, got_pps) = annexb_to_avcc(&bs.to_vec());
                        if !got_sps.is_empty() { sps = got_sps; }
                        if !got_pps.is_empty() { pps = got_pps; }

                        // The very first packet of a fresh encoder carries SPS/PPS + an
                        // IDR slice, so the track can be configured immediately.
                        if st.v_track.is_none() && !sps.is_empty() && !pps.is_empty() {
                            st.next_track_id += 1;
                            mux.add_track(&TrackConfig {
                                track_type: TrackType::Video,
                                timescale: VIDEO_TIMESCALE as u32,
                                language: "und".into(),
                                media_conf: MediaConfig::AvcConfig(AvcConfig {
                                    width: img.width() as u16,
                                    height: img.height() as u16,
                                    seq_param_set: sps.clone(),
                                    pic_param_set: pps.clone(),
                                }),
                            })
                            .context("adding video track")?;
                            st.v_track = Some(st.next_track_id);
                        }

                        if let Some(prev) = pending.take() {
                            let dur = if cfg.every.is_some() {
                                tl_vdur
                            } else {
                                let delta_ms = wall_ms.saturating_sub(prev.wall_ms).clamp(5, 2000);
                                (delta_ms * VIDEO_TIMESCALE / 1000) as u32
                            };
                            write_video(&mut mux, &mut st, prev, dur)?;
                        }
                        pending = Some(PendingV { wall_ms, bytes: sample, is_sync });
                    }
                    Err(_) => {
                        if !v_done {
                            log!("video stream ended");
                        }
                        v_done = true;
                        // A disconnected channel is perpetually "ready" (recv -> Err
                        // immediately), which starves the default arm below. Swap in
                        // a never-ready receiver so the timeout arm can fire again.
                        vrx = crossbeam_channel::never();
                    }
                },

                recv(arx) -> msg => if !a_done {
                    match msg {
                        Ok((_wall_ms, samples)) => match cfg.audio {
                            AudioMode::Aac => {
                                #[cfg(feature = "fdk-aac")]
                                {
                                    _aac_in.extend_from_slice(&samples);
                                    while _aac_in.len() >= AAC_IN_SAMPLES {
                                        let chunk: Vec<i16> = _aac_in.drain(..AAC_IN_SAMPLES).collect();
                                        let mut out = [0u8; 16384];
                                        let info = aac
                                            .as_ref()
                                            .unwrap()
                                            .encode(&chunk, &mut out)
                                            .map_err(|e| anyhow::anyhow!("aac encode failed: {e:?}"))?;
                                        if info.output_size == 0 {
                                            continue;
                                        }
                                        if st.a_track.is_none() {
                                            st.next_track_id += 1;
                                            mux.add_track(&TrackConfig {
                                                track_type: TrackType::Audio,
                                                timescale: AUDIO_TIMESCALE as u32,
                                                language: "und".into(),
                                                media_conf: MediaConfig::AacConfig(AacConfig {
                                                    bitrate: 128_000,
                                                    profile: mp4::AudioObjectType::AacLowComplexity,
                                                    freq_index: SampleFreqIndex::Freq48000,
                                                    chan_conf: ChannelConfig::Stereo,
                                                }),
                                            })
                                            .context("adding audio track")?;
                                            st.a_track = Some(st.next_track_id);
                                        }
                                        let sample = Mp4Sample {
                                            start_time: st.a_sample_i * AAC_SAMPLES_PER_FRAME as u64,
                                            duration: AAC_SAMPLES_PER_FRAME,
                                            rendering_offset: 0,
                                            is_sync: true,
                                            bytes: Bytes::copy_from_slice(&out[..info.output_size]),
                                        };
                                        mux.write_sample(st.a_track.unwrap(), &sample)
                                            .context("writing aac sample")?;
                                        st.a_sample_i += 1;
                                        st.a_media += AAC_SAMPLES_PER_FRAME as u64;
                                        st.bytes_written += info.output_size as u64;
                                    }
                                }
                                #[cfg(not(feature = "fdk-aac"))]
                                let _ = samples;
                            }
                            AudioMode::Wav => {
                                if let Some(w) = wav.as_mut() {
                                    w.write_i16(&samples)?;
                                }
                                st.a_media += samples.len() as u64 / 2; // frames
                            }
                            AudioMode::Off => unreachable!(),
                        },
                        Err(_) => {
                            log!("audio stream ended");
                            a_done = true;
                            arx = crossbeam_channel::never();
                        }
                    }
                },

                default(std::time::Duration::from_millis(200)) => {}
            }

            // ---- housekeeping: runs after EVERY event (frame / chunk / timeout),
            // because a 30 fps stream starves a timeout-only arm. ----
            let drained = vrx.is_empty() && (a_done || arx.is_empty());
            match housekeeping(cfg, &st, v_done, a_done, drained) {
                Action::Continue => {}
                Action::Stop => {
                    close_segment(&mut mux, &mut st, wav.as_mut(), pending.take(), tl_vdur)?;
                    segments.push(path.clone());
                    log!(
                        "segment closed: {} ({} s video, {} s audio)",
                        path.display(),
                        st.v_media / VIDEO_TIMESCALE,
                        st.a_media / AUDIO_TIMESCALE
                    );
                    stop_all = true;
                    break;
                }
                Action::Rotate => {
                    close_segment(&mut mux, &mut st, wav.as_mut(), pending.take(), tl_vdur)?;
                    segments.push(path.clone());
                    log!(
                        "segment rotated: {} s media, {} MB",
                        st.v_media / VIDEO_TIMESCALE,
                        st.bytes_written / 1_000_000
                    );
                    rotate = true;
                    break;
                }
            }
        }
        if stop_all {
            return Ok(segments);
        }
        if rotate {
            continue; // start the next hourly file
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Action {
    Continue,
    Rotate,
    Stop,
}

/// Stop / rotate decision, evaluated after every writer event.
fn housekeeping(cfg: &Config, st: &SegState, v_done: bool, a_done: bool, drained: bool) -> Action {
    let stopped = !RUNNING.load(Ordering::Relaxed);
    let all_sources_done = v_done && a_done;
    if (stopped && drained) || (all_sources_done && drained) {
        return Action::Stop;
    }
    let media_hit = st.v_media / VIDEO_TIMESCALE >= cfg.seg_secs;
    let size_hit = st.bytes_written >= cfg.max_seg_bytes;
    if !v_done && (media_hit || size_hit) && drained {
        return Action::Rotate;
    }
    Action::Continue
}

fn close_segment(
    mux: &mut Mp4Writer<std::fs::File>,
    st: &mut SegState,
    mut wav: Option<&mut WavSidecar>,
    pending: Option<PendingV>,
    tl_vdur: u32,
) -> Result<()> {
    flush_pending(mux, st, pending, tl_vdur)?;
    mux.write_end().context("finalizing mp4")?;
    if let Some(w) = wav.as_mut() {
        w.finish()?;
    }
    Ok(())
}

fn flush_pending(
    mux: &mut Mp4Writer<std::fs::File>,
    st: &mut SegState,
    pending: Option<PendingV>,
    tl_vdur: u32,
) -> Result<()> {
    if let (Some(prev), Some(_tid)) = (pending, st.v_track) {
        write_video(mux, st, prev, tl_vdur.max(1))?;
    }
    Ok(())
}

fn write_video(
    mux: &mut Mp4Writer<std::fs::File>,
    st: &mut SegState,
    p: PendingV,
    dur: u32,
) -> Result<()> {
    let sample = Mp4Sample {
        start_time: st.v_pts,
        duration: dur,
        rendering_offset: 0,
        is_sync: p.is_sync,
        bytes: Bytes::from(p.bytes),
    };
    mux.write_sample(st.v_track.expect("video track"), &sample)
        .context("writing video sample")?;
    st.v_pts += dur as u64;
    st.v_media += dur as u64;
    st.bytes_written += sample.bytes.len() as u64;
    Ok(())
}

fn even_dims(img: image::RgbImage) -> image::RgbImage {
    let (w, h) = (img.width(), img.height());
    if w % 2 == 0 && h % 2 == 0 {
        return img;
    }
    log!("odd dimensions {w}x{h}; cropping 1 px for 4:2:0");
    image::imageops::crop_imm(&img, 0, 0, w - (w % 2), h - (h % 2)).to_image()
}

fn auto_bitrate(w: u32, h: u32) -> u32 {
    match w * h {
        p if p > 1_800_000 => 5_000_000,
        p if p > 900_000 => 4_000_000,
        p if p > 400_000 => 2_500_000,
        _ => 1_200_000,
    }
}

fn new_encoder(cfg: &Config, w: u32, h: u32) -> Result<openh264::encoder::Encoder> {
    let bitrate = cfg.bitrate.unwrap_or_else(|| auto_bitrate(w, h));
    log!("h264 encoder: {w}x{h} @ {bitrate} bps");
    let config = openh264::encoder::EncoderConfig::new()
        .bitrate(openh264::encoder::BitRate::from_bps(bitrate))
        .max_frame_rate(openh264::encoder::FrameRate::from_hz(30.0));
    openh264::encoder::Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
        .context("creating openh264 encoder")
}

#[cfg(feature = "fdk-aac")]
fn new_aac_encoder() -> Result<fdk_aac::enc::Encoder> {
    use fdk_aac::enc as fe;
    fe::Encoder::new(fe::EncoderParams {
        bit_rate: fe::BitRate::Cbr(128_000),
        sample_rate: 48_000,
        transport: fe::Transport::Raw,
        channels: fe::ChannelMode::Stereo,
        audio_object_type: fe::AudioObjectType::Mpeg4LowComplexity,
    })
    .map_err(|e| anyhow::anyhow!("creating fdk-aac encoder: {e:?}"))
}

/// Split an Annex-B H.264 packet (00 00 01 / 00 00 00 01 start codes) into
/// length-prefixed (AVCC) sample bytes. SPS(7)/PPS(8)/AUD(9) are stripped from
/// the sample and returned separately for the track's avcC config.
/// Returns (avcc_sample, sps, pps).
fn annexb_to_avcc(annexb: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut out = Vec::with_capacity(annexb.len());
    let mut sps = Vec::new();
    let mut pps = Vec::new();
    let mut nal_start: Option<usize> = None;
    let mut i = 0usize;

    macro_rules! emit {
        ($from:expr, $to:expr) => {{
            let nal = &annexb[$from..$to];
            if !nal.is_empty() {
                match nal[0] & 0x1f {
                    7 => sps = nal.to_vec(),
                    8 => pps = nal.to_vec(),
                    9 => {} // AUD — not wanted in-band in mp4
                    _ => {
                        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        out.extend_from_slice(nal);
                    }
                }
            }
        }};
    }

    while i < annexb.len() {
        if annexb[i..].starts_with(&[0, 0, 0, 1]) {
            if let Some(s) = nal_start.replace(i + 4) {
                emit!(s, i);
            }
            i += 4;
        } else if annexb[i..].starts_with(&[0, 0, 1]) {
            if let Some(s) = nal_start.replace(i + 3) {
                emit!(s, i);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(s) = nal_start {
        emit!(s, annexb.len());
    }
    (out, sps, pps)
}

/// Minimal 48 kHz stereo 16-bit WAV sidecar writer (used in `--audio wav` mode).
struct WavSidecar {
    file: std::fs::File,
    path: PathBuf,
    data_bytes: u64,
}

impl WavSidecar {
    fn create(path: &Path) -> Result<Self> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(&Self::header(0))?;
        Ok(Self { file, path: path.to_path_buf(), data_bytes: 0 })
    }

    fn header(data_bytes: u64) -> Vec<u8> {
        let byte_rate = 48_000u32 * 2 * 2;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&((36 + data_bytes) as u32).to_le_bytes());
        h.extend_from_slice(b"WAVE");
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&2u16.to_le_bytes()); // stereo
        h.extend_from_slice(&48_000u32.to_le_bytes());
        h.extend_from_slice(&byte_rate.to_le_bytes());
        h.extend_from_slice(&4u16.to_le_bytes()); // block align
        h.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(data_bytes as u32).to_le_bytes());
        h
    }

    fn write_i16(&mut self, samples: &[i16]) -> Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.file.write_all(&bytes)?;
        self.data_bytes += bytes.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&Self::header(self.data_bytes))?;
        self.file.flush()?;
        log!("wav sidecar closed: {} ({} MB)", self.path.display(), self.data_bytes / 1_000_000);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::annexb_to_avcc;

    fn nal(t: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, t];
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn avcc_conversion() {
        let annexb = [nal(0x67, &[1, 2]), nal(0x68, &[3]), nal(0x65, &[9, 9])].concat();
        let (avcc, sps, pps) = annexb_to_avcc(&annexb);
        assert_eq!(sps, vec![0x67, 1, 2]);
        assert_eq!(pps, vec![0x68, 3]);
        // only the IDR slice remains: 4-byte length + nal
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x65, 9, 9]);
    }

    #[test]
    fn avcc_three_byte_start_code() {
        let mut annexb = vec![0, 0, 1, 0x41];
        annexb.extend_from_slice(&[7u8; 5]);
        let (avcc, _, _) = annexb_to_avcc(&annexb);
        assert_eq!(avcc, vec![0, 0, 0, 6, 0x41, 7, 7, 7, 7, 7]);
    }

    #[test]
    fn avcc_trailing_zero_bytes() {
        // Emulation-prevention can leave 00 00 sequences inside a NAL; a trailing
        // partial start code must not lose the final NAL.
        let annexb = [nal(0x27, &[0xaa]), nal(0x41, &[1, 2, 3])].concat();
        let (avcc, sps, _) = annexb_to_avcc(&annexb);
        assert_eq!(sps, vec![0x27, 0xaa]);
        assert_eq!(avcc, vec![0, 0, 0, 4, 0x41, 1, 2, 3]);
    }
}

#[cfg(test)]
mod encode_probe {
    use super::*;

    #[test]
    fn openh264_encodes_90_frames_without_hanging() {
        let (w, h) = (640usize, 480usize);
        let config = openh264::encoder::EncoderConfig::new()
            .bitrate(openh264::encoder::BitRate::from_bps(1_000_000))
            .max_frame_rate(openh264::encoder::FrameRate::from_hz(30.0));
        let mut enc = openh264::encoder::Encoder::with_api_config(
            openh264::OpenH264API::from_source(),
            config,
        )
        .expect("encoder");
        for i in 0..90 {
            let raw = vec![((i * 7) % 255) as u8; w * h * 3];
            let yuv = openh264::formats::YUVBuffer::from_rgb_source(
                openh264::formats::RgbSliceU8::new(&raw, (w, h)),
            );
            let bs = enc.encode(&yuv).expect("encode");
            assert!(!bs.to_vec().is_empty(), "empty packet at frame {i}");
        }
        eprintln!("90 frames encoded OK");
    }
}
