# timelapser

A native Windows time-lapse / continuous camera + audio recorder written in Rust.

- **Any attached camera** via Media Foundation (`nokhwa`), auto-detected — polls until one appears
- **Sound recording** (microphone via WASAPI) muxed as an AAC track inside the MP4
- **Hourly video files** (`tl_YYYYMMDD_HHMMSS.mp4`), each starting on a clean keyframe
- **Burned-in timestamp** on every frame (local wall clock, bottom-left)
- **Time-lapse mode** (`--every N`) or continuous real-time mode (default)
- Clean shutdown on Ctrl-C or at a `--until` deadline — segments are always finalized

## Usage

```
timelapser --list                              # show cameras + default mic
timelapser --out D:\recordings --until 06:35   # continuous, hourly files, stop at 06:35
timelapser --every 5 --until 06:35             # time-lapse: 1 frame / 5 s -> 150x speedup
timelapser --test-source --seg-secs 5 --audio off --until 00:00:20   # pipeline smoke test
```

Notes:

- Time-lapse mode disables audio automatically (video frames are re-stamped to
  `--play-fps`; real-time audio cannot be time-aligned without resampling).
- If no microphone exists, recording continues video-only.
- **Crash safety (v0.2.0)**: every track config and sample (offset, size,
  timing, sync flag) is journaled to `<segment>.journal` and fsynced every ~2 s.
  A crash or power cut loses only the last ~2 s of index; on the next start the
  interrupted segment is automatically re-muxed in place into a finalized,
  playable MP4 and the journal removed. Ctrl-C / `--until` finalize cleanly as
  before. (Windows WAV sidecars get their headers patched periodically too.)
- **Tamper evidence (v0.3.0)**: each finalized segment is bound into a signed
  hash chain (`chain.tlr`): `head_n = SHA-256(prev_head | record)` with
  SHA-256 of every file, signed Ed25519. With `--anchor-repo owner/name` each
  record is also committed to a GitHub repo as an externally-timestamped
  anchor. `timelapser verify <dir>` re-checks linkage, signatures and file
  hashes (exit 1 on any tamper, plus a coverage-gap report). Delete old footage
  via `timelapser retire <dir> <file...>` so retirements are provable
  owner-actions instead of "missing files". Limitation: the signing key lives
  on this machine (`.tl-signing-key`) — an admin can tamper + re-chain while
  they hold the box; the GitHub anchors still prove which heads existed at
  which times. For stronger roots use TPM-held or remote signing keys.

## Building

Requires a Rust `windows-gnu` or `windows-msvc` toolchain and a C compiler (gcc
or MSVC) — `openh264` and `fdk-aac` compile their C/C++ sources from source.

```
cargo build --release
```

Feature `fdk-aac` (default) embeds AAC audio in the MP4. Building without it
(`--no-default-features`) falls back to `--audio wav` sidecar files.

## Architecture

```
[capture thread]  camera frame -> decode RGB -> burn timestamp -> (wall_ms, RgbImage) --\
[audio thread]    WASAPI s16le 48kHz stereo chunks --------------------------------------> | bounded channels
                                                                                           v
[writer thread]   openh264 encode -> Annex-B to AVCC -> mp4 muxer -> rotate file every hour
                  fdk-aac encode ---------------------------------^
[main]            Ctrl-C + --until deadline -> stop flag -> clean finalization
```

One master clock (`Instant` at session start): every sample's PTS derives from
wall-clock capture time; video sample durations come from the real inter-frame
delta (one frame of pipeline delay), so encoder hiccups never desync A/V.
