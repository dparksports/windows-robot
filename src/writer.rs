use crate::{log, AudioMode, Config, RUNNING};
use anyhow::{Context, Result};
use bytes::Bytes;
use chrono::Local;
use mp4::{AvcConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};
#[cfg(feature = "fdk-aac")]
use mp4::{AacConfig, ChannelConfig, SampleFreqIndex};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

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
        // Clone for periodic fsync (the muxer takes ownership of the file below).
        let sync_handle = file.try_clone().context("cloning segment file handle")?;
        // Shared write-position counter: lets the journal record each sample's
        // byte offset even though the Mp4Writer owns the file.
        let wpos = Arc::new(AtomicU64::new(0));
        let mut mux = Mp4Writer::write_start(
            CountingFile::new(file, wpos.clone()),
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
        // Crash journal: append-only record of track configs + sample table entries.
        // Present on disk = this segment was interrupted; deleted on clean finalize.
        let mut journal = Journal::create(&path)?;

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
        #[cfg(feature = "fdk-aac")]
        let mut _aac_wall: Option<u64> = None;
        #[cfg(not(feature = "fdk-aac"))]
        let mut _aac_wall: Option<u64> = None;
        let mut v_done = false;
        let mut a_done = !audio_wanted;

        let mut rotate = false;
        let mut stop_all = false;
        let mut tick: u32 = 0;

        loop {
            crossbeam_channel::select! {
                recv(vrx) -> msg => match msg {
                    Ok((wall_ms, img)) => {
                        let img = even_dims(img);
                        if enc.is_none() {
                            enc = Some(new_encoder(cfg, img.width(), img.height())?);
                        }
                        let e = enc.as_mut().unwrap();
                        // Adaptive mode can introduce multi-second gaps; force a
                        // keyframe after one so every post-gap frame decodes
                        // standalone and seeking stays snappy.
                        if let Some(prev) = pending.as_ref() {
                            if wall_ms.saturating_sub(prev.wall_ms) > 1500 {
                                e.force_intra_frame();
                            }
                        }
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
                            journal
                                .track(st.next_track_id, 0, VIDEO_TIMESCALE as u32, img.width() as u16, img.height() as u16, &sps, &pps)
                                .context("journaling video track")?;
                            st.v_track = Some(st.next_track_id);
                        }

                        if let Some(prev) = pending.take() {
                            let dur = if cfg.every.is_some() {
                                tl_vdur
                            } else {
                                // real gap to this frame; 65 s bound covers idle
                                // gaps in adaptive mode without desyncing A/V
                                let delta_ms = wall_ms.saturating_sub(prev.wall_ms).clamp(5, 65_000);
                                (delta_ms * VIDEO_TIMESCALE / 1000) as u32
                            };
                            write_video(&mut mux, &mut st, &mut journal, &wpos, prev, dur)?;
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
                                    if _aac_in.is_empty() {
                                        _aac_wall = Some(_wall_ms);
                                    }
                                    _aac_in.extend_from_slice(&samples);
                                    while _aac_in.len() >= AAC_IN_SAMPLES {
                                        // PTS from the wall clock: adaptive mode drops
                                        // chunks during idle, and wall-derived start
                                        // times keep the (gapped) audio on the true
                                        // timeline instead of compressing it.
                                        let block_wall = _aac_wall.take().unwrap_or(_wall_ms);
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
                                            journal
                                                .track(st.next_track_id, 1, AUDIO_TIMESCALE as u32, 0, 0, &[], &[])
                                                .context("journaling audio track")?;
                                            st.a_track = Some(st.next_track_id);
                                        }
                                        let track = st.a_track.unwrap();
                                        let start = block_wall * AUDIO_TIMESCALE / 1000;
                                        let len = info.output_size as u64;
                                        let off = wpos.load(Ordering::Relaxed);
                                        let sample = Mp4Sample {
                                            start_time: start,
                                            duration: AAC_SAMPLES_PER_FRAME,
                                            rendering_offset: 0,
                                            is_sync: true,
                                            bytes: Bytes::copy_from_slice(&out[..info.output_size]),
                                        };
                                        mux.write_sample(track, &sample)
                                            .context("writing aac sample")?;
                                        journal
                                            .sample(track, start, AAC_SAMPLES_PER_FRAME, true, off, len)
                                            .context("journaling aac sample")?;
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
            tick = tick.wrapping_add(1);
            if tick % 10 == 0 {
                // ~2 s durability cadence: fsync journal + segment, patch wav header.
                if let Err(e) = journal.sync_data() {
                    log!("journal fsync failed: {e:#}");
                }
                let _ = sync_handle.sync_data();
                if let Some(w) = wav.as_mut() {
                    let _ = w.patch_header();
                }
            }
            let drained = vrx.is_empty() && (a_done || arx.is_empty());
            match housekeeping(cfg, &st, v_done, a_done, drained) {
                Action::Continue => {}
                Action::Stop => {
                    close_segment(&mut mux, &mut st, wav.as_mut(), pending.take(), tl_vdur, journal, &wpos, &sync_handle)?;
                    crate::chain::record_segment(
                        &path,
                        (cfg.audio == AudioMode::Wav).then(|| path.with_extension("wav")),
                        &seg_start.to_rfc3339(),
                    );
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
                    close_segment(&mut mux, &mut st, wav.as_mut(), pending.take(), tl_vdur, journal, &wpos, &sync_handle)?;
                    crate::chain::record_segment(
                        &path,
                        (cfg.audio == AudioMode::Wav).then(|| path.with_extension("wav")),
                        &seg_start.to_rfc3339(),
                    );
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
    mux: &mut Mp4Writer<CountingFile>,
    st: &mut SegState,
    mut wav: Option<&mut WavSidecar>,
    pending: Option<PendingV>,
    tl_vdur: u32,
    mut journal: Journal,
    wpos: &Arc<AtomicU64>,
    sync_handle: &std::fs::File,
) -> Result<()> {
    flush_pending(mux, st, &mut journal, wpos, pending, tl_vdur)?;
    mux.write_end().context("finalizing mp4")?;
    let _ = sync_handle.sync_data();
    if let Some(w) = wav.as_mut() {
        w.finish()?;
    }
    // Delete the journal only after the moov is durably on disk: journal file
    // present = segment was interrupted.
    journal.finalize()?;
    Ok(())
}

fn flush_pending(
    mux: &mut Mp4Writer<CountingFile>,
    st: &mut SegState,
    journal: &mut Journal,
    wpos: &Arc<AtomicU64>,
    pending: Option<PendingV>,
    tl_vdur: u32,
) -> Result<()> {
    if let (Some(prev), Some(_tid)) = (pending, st.v_track) {
        write_video(mux, st, journal, wpos, prev, tl_vdur.max(1))?;
    }
    Ok(())
}

fn write_video(
    mux: &mut Mp4Writer<CountingFile>,
    st: &mut SegState,
    journal: &mut Journal,
    wpos: &Arc<AtomicU64>,
    p: PendingV,
    dur: u32,
) -> Result<()> {
    let track = st.v_track.expect("video track");
    let start = st.v_pts;
    let len = p.bytes.len() as u64;
    let off = wpos.load(Ordering::Relaxed);
    let sample = Mp4Sample {
        start_time: start,
        duration: dur,
        rendering_offset: 0,
        is_sync: p.is_sync,
        bytes: Bytes::from(p.bytes),
    };
    mux.write_sample(track, &sample).context("writing video sample")?;
    journal
        .sample(track, start, dur, p.is_sync, off, len)
        .context("journaling video sample")?;
    st.v_pts += dur as u64;
    st.v_media += dur as u64;
    st.bytes_written += len;
    Ok(())
}

// ================================================================
// Crash safety: counting writer, append-only journal, recovery.
//
// The mp4 crate writes the sample index (moov) only at write_end(), so an
// interrupted segment is unplayable. We journal every track config and sample
// (offset, size, timing, sync flag) to `<segment>.journal`, fsync both files
// every ~2 s, and delete the journal only after a clean finalize. On startup,
// any leftover journal triggers a re-mux of the segment's own bytes into a
// fresh, finalized MP4.
// ================================================================

/// Wraps the segment file the Mp4Writer owns, tracking the absolute write
/// position (shared via Arc so the journaling side can read it).
struct CountingFile {
    inner: std::fs::File,
    pos: Arc<AtomicU64>,
}

impl CountingFile {
    fn new(inner: std::fs::File, pos: Arc<AtomicU64>) -> Self {
        Self { inner, pos }
    }
}

impl Write for CountingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.pos.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for CountingFile {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let p = self.inner.seek(pos)?;
        self.pos.store(p, Ordering::Relaxed);
        Ok(p)
    }
}

struct Journal {
    file: std::io::BufWriter<std::fs::File>,
    path: PathBuf,
}

impl Journal {
    /// Create `<mp4>.journal` and durably write the magic header.
    fn create(mp4_path: &Path) -> Result<Self> {
        let mut s = mp4_path.as_os_str().to_os_string();
        s.push(".journal");
        let path = PathBuf::from(s);
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        file.write_all(b"TLJ1")?;
        file.flush()?;
        file.get_ref().sync_data()?;
        Ok(Self { file, path })
    }

    /// kind: 0 = video (width/height/SPS/PPS), 1 = audio (config is constant).
    fn track(
        &mut self,
        id: u32,
        kind: u8,
        timescale: u32,
        w: u16,
        h: u16,
        sps: &[u8],
        pps: &[u8],
    ) -> std::io::Result<()> {
        let mut r = Vec::with_capacity(16 + sps.len() + pps.len());
        r.push(b'T');
        r.extend_from_slice(&id.to_le_bytes());
        r.push(kind);
        r.extend_from_slice(&timescale.to_le_bytes());
        r.extend_from_slice(&w.to_le_bytes());
        r.extend_from_slice(&h.to_le_bytes());
        r.extend_from_slice(&(sps.len() as u16).to_le_bytes());
        r.extend_from_slice(sps);
        r.extend_from_slice(&(pps.len() as u16).to_le_bytes());
        r.extend_from_slice(pps);
        self.file.write_all(&r)
    }

    fn sample(&mut self, id: u32, start: u64, dur: u32, sync: bool, off: u64, len: u64) -> std::io::Result<()> {
        let mut r = Vec::with_capacity(38);
        r.push(b'S');
        r.extend_from_slice(&id.to_le_bytes());
        r.extend_from_slice(&start.to_le_bytes());
        r.extend_from_slice(&dur.to_le_bytes());
        r.push(sync as u8);
        r.extend_from_slice(&off.to_le_bytes());
        r.extend_from_slice(&len.to_le_bytes());
        self.file.write_all(&r)
    }

    fn sync_data(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        Ok(())
    }

    /// Clean finalization: the segment's moov is durable, so the journal —
    /// the "this segment was interrupted" marker — can go.
    fn finalize(mut self) -> Result<()> {
        self.sync_data()?;
        std::fs::remove_file(&self.path).context("removing finalized journal")?;
        Ok(())
    }
}

struct JTrack {
    id: u32,
    kind: u8,
    timescale: u32,
    width: u16,
    height: u16,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

struct JSample {
    track: u32,
    start: u64,
    dur: u32,
    sync: bool,
    off: u64,
    len: u64,
}

fn le_u16(d: &[u8], p: usize) -> u16 {
    u16::from_le_bytes(d[p..p + 2].try_into().unwrap())
}
fn le_u32(d: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(d[p..p + 4].try_into().unwrap())
}
fn le_u64(d: &[u8], p: usize) -> u64 {
    u64::from_le_bytes(d[p..p + 8].try_into().unwrap())
}

/// Parse a journal; returns (tracks, samples). A torn final record (crash
/// mid-append) is tolerated: everything before it is recovered.
fn parse_journal(d: &[u8]) -> Result<(Vec<JTrack>, Vec<JSample>)> {
    anyhow::ensure!(d.starts_with(b"TLJ1"), "bad journal magic");
    let mut tracks = Vec::new();
    let mut samples = Vec::new();
    let fits = |end: usize| end <= d.len();
    let mut p = 4usize;
    while p < d.len() {
        match d[p] {
            b'T' => {
                if !fits(p + 16) {
                    break;
                }
                let sps_len = le_u16(d, p + 14) as usize;
                if !fits(p + 16 + sps_len + 2) {
                    break;
                }
                let pps_len = le_u16(d, p + 16 + sps_len) as usize;
                if !fits(p + 16 + sps_len + 2 + pps_len) {
                    break;
                }
                tracks.push(JTrack {
                    id: le_u32(d, p + 1),
                    kind: d[p + 5],
                    timescale: le_u32(d, p + 6),
                    width: le_u16(d, p + 10),
                    height: le_u16(d, p + 12),
                    sps: d[p + 16..p + 16 + sps_len].to_vec(),
                    pps: d[p + 16 + sps_len + 2..p + 16 + sps_len + 2 + pps_len].to_vec(),
                });
                p += 16 + sps_len + 2 + pps_len;
            }
            b'S' => {
                if !fits(p + 34) {
                    break;
                }
                samples.push(JSample {
                    track: le_u32(d, p + 1),
                    start: le_u64(d, p + 5),
                    dur: le_u32(d, p + 13),
                    sync: d[p + 17] != 0,
                    off: le_u64(d, p + 18),
                    len: le_u64(d, p + 26),
                });
                p += 34;
            }
            other => anyhow::bail!("corrupt journal: unknown tag 0x{other:02x} at offset {p}"),
        }
    }
    Ok((tracks, samples))
}

/// Scan `dir` for leftover journals and re-mux each interrupted segment in
/// place. Called at startup, before any new recording starts.
pub fn recover_interrupted(dir: &Path) -> Result<usize> {
    let mut recovered = 0usize;
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("scanning {} for interrupted segments", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("journal"))
        .collect();
    for jpath in entries {
        // `tl_X.mp4.journal` -> `tl_X.mp4`
        let mp4_path = jpath.with_extension("");
        match recover_one(&jpath, &mp4_path) {
            Ok(()) => {
                recovered += 1;
                log!("recovered interrupted segment {}", mp4_path.display());
            }
            Err(e) => {
                log!("recovery of {} FAILED: {e:#} (journal kept)", mp4_path.display());
                let _ = std::fs::remove_file(mp4_path.with_extension("rebuilding.mp4"));
            }
        }
    }
    Ok(recovered)
}

/// Re-mux the interrupted segment's own bytes into a finalized MP4.
fn recover_one(jpath: &Path, mp4_path: &Path) -> Result<()> {
    let data = std::fs::read(jpath)?;
    let (tracks, samples) = parse_journal(&data)?;
    anyhow::ensure!(!tracks.is_empty(), "journal has no track records");

    let mut src = std::fs::File::open(mp4_path)
        .with_context(|| format!("opening interrupted {}", mp4_path.display()))?;
    let file_len = src.metadata().context("recovery: stat segment")?.len();
    let tmp = mp4_path.with_extension("rebuilding.mp4");
    let out = std::fs::File::create(&tmp)?;
    let wpos = Arc::new(AtomicU64::new(0));
    let mut mux = Mp4Writer::write_start(
        CountingFile::new(out, wpos),
        &mp4_config(),
    )
    .context("starting recovery muxer")?;

    // Re-add tracks in ascending original id order so ids stay stable.
    let mut tracks = tracks;
    tracks.sort_by_key(|t| t.id);
    for t in &tracks {
        if t.kind == 1 {
            #[cfg(not(feature = "fdk-aac"))]
            {
                log!("recovery: dropping audio track (built without fdk-aac)");
                continue;
            }
            #[cfg(feature = "fdk-aac")]
            mux.add_track(&TrackConfig {
                track_type: TrackType::Audio,
                timescale: t.timescale,
                language: "und".into(),
                media_conf: MediaConfig::AacConfig(AacConfig {
                    bitrate: 128_000,
                    profile: mp4::AudioObjectType::AacLowComplexity,
                    freq_index: SampleFreqIndex::Freq48000,
                    chan_conf: ChannelConfig::Stereo,
                }),
            })
            .context("recovery: adding audio track")?;
        } else {
            mux.add_track(&TrackConfig {
                track_type: TrackType::Video,
                timescale: t.timescale,
                language: "und".into(),
                media_conf: MediaConfig::AvcConfig(AvcConfig {
                    width: t.width,
                    height: t.height,
                    seq_param_set: t.sps.clone(),
                    pic_param_set: t.pps.clone(),
                }),
            })
            .context("recovery: adding video track")?;
        }
    }

    let mut buf = Vec::new();
    let mut recovered_samples = 0usize;
    let mut skipped_tail = 0usize;
    for s in &samples {
        if !tracks.iter().any(|t| t.id == s.track) {
            continue; // dropped track (e.g. audio on a no-fdk build)
        }
        // A hard kill can leave the journal marginally ahead of the file
        // (torn tail): skip samples whose bytes are not fully on disk.
        if s.off.saturating_add(s.len) > file_len {
            skipped_tail += 1;
            continue;
        }
        buf.resize(s.len as usize, 0);
        src.seek(SeekFrom::Start(s.off)).context("recovery: seeking to sample")?;
        src.read_exact(&mut buf).context("recovery: reading sample bytes")?;
        mux.write_sample(
            s.track,
            &Mp4Sample {
                start_time: s.start,
                duration: s.dur,
                rendering_offset: 0,
                is_sync: s.sync,
                bytes: Bytes::from(buf.clone()),
            },
        )
        .context("recovery: writing sample")?;
        recovered_samples += 1;
    }
    if skipped_tail > 0 {
        log!("recovery: {skipped_tail} trailing sample(s) not yet on disk — skipped");
    }
    mux.write_end().context("recovery: finalizing")?;
    drop(mux);
    std::fs::rename(&tmp, mp4_path).context("recovery: replacing segment")?;
    std::fs::remove_file(jpath).context("recovery: removing journal")?;
    log!(
        "recovery: {} samples re-muxed into {}",
        recovered_samples,
        mp4_path.display()
    );
    Ok(())
}

fn mp4_config() -> Mp4Config {
    Mp4Config {
        major_brand: FourCC::from(*b"isom"),
        minor_version: 512,
        compatible_brands: vec![
            FourCC::from(*b"isom"),
            FourCC::from(*b"iso2"),
            FourCC::from(*b"avc1"),
            FourCC::from(*b"mp41"),
        ],
        timescale: 1000,
    }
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

    /// Periodically rewrite the 44-byte header with current sizes so the wav is
    /// playable even if the process dies before finish().
    fn patch_header(&mut self) -> Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&Self::header(self.data_bytes))?;
        self.file.seek(SeekFrom::End(0))?;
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
