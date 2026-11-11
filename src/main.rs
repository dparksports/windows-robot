mod audio;
mod capture;
mod chain;
mod overlay;
mod writer;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, NaiveTime, TimeZone};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Global stop flag: set by Ctrl-C or the --until deadline monitor.
pub static RUNNING: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AudioMode {
    /// AAC track inside the MP4 (requires the `fdk-aac` feature).
    Aac,
    /// 16-bit PCM WAV sidecar file next to each MP4 segment.
    Wav,
    Off,
}

#[derive(Clone)]
pub struct Config {
    /// Camera index or friendly-name substring; empty = first camera found.
    pub camera: String,
    pub out_dir: PathBuf,
    /// Time-lapse sampling interval in seconds; None = continuous real-time.
    pub every: Option<f64>,
    /// Output frame rate used when re-stamping time-lapse frames.
    pub play_fps: u32,
    /// Video bitrate; None = auto from resolution.
    pub bitrate: Option<u32>,
    /// Media seconds per segment file (default 3600 = hourly files).
    pub seg_secs: u64,
    /// Stop recording at this local wall-clock time.
    pub until: Option<DateTime<Local>>,
    pub audio: AudioMode,
    /// Synthetic moving-pattern source instead of a camera (CI / pipeline test).
    pub test_source: bool,
    /// Poll for a camera until one appears (or until deadline).
    pub wait_camera: bool,
    /// Rotate a segment early if its estimated on-disk size exceeds this.
    pub max_seg_bytes: u64,
    /// Optional "owner/repo" to anchor chain heads to (GitHub commits).
    pub anchor_repo: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            camera: String::new(),
            out_dir: PathBuf::from("recordings"),
            every: None,
            play_fps: 30,
            bitrate: None,
            seg_secs: 3600,
            until: None,
            audio: AudioMode::Aac,
            test_source: false,
            wait_camera: true,
            max_seg_bytes: 2_500_000_000,
            anchor_repo: None,
        }
    }
}

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {
        eprintln!("[{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), format!($($t)*))
    };
}

fn parse_until(s: &str) -> Result<DateTime<Local>> {
    // Accept "HH:MM", "HH:MM:SS" (today, or tomorrow if already passed) or a full RFC3339 timestamp.
    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M").or_else(|_| NaiveTime::parse_from_str(s, "%H:%M:%S")) {
        let now = Local::now();
        let mut dt = now.date_naive().and_time(t);
        let cand = Local.from_local_datetime(&dt).single().unwrap_or(now);
        if cand <= now {
            dt += chrono::Duration::days(1);
        }
        return Local
            .from_local_datetime(&dt)
            .single()
            .context("ambiguous local time for --until");
    }
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Local))
        .with_context(|| format!("cannot parse --until '{s}' (use HH:MM, HH:MM:SS or RFC3339)"))
}

fn usage() -> ! {
    eprintln!(
        "timelapser — camera + audio recorder with hourly MP4 segments and burned-in timestamps

USAGE: timelapser [OPTIONS]
  verify <DIR>                    check the evidence chain (exit 1 on tamper)
  retire <DIR> <FILE...> [--keep] bind files into the chain as retired, delete
  --camera <IDX|NAME-SUBSTRING>  pick camera (default: first found)
  --out <DIR>                     output directory (default: recordings)
  --every <SECONDS>               time-lapse: sample one frame every N s, restamp to --play-fps
  --play-fps <N>                  playback fps for time-lapse output (default 30)
  --bitrate <BPS>                 video bitrate (default: auto by resolution)
  --seg-secs <N>                  media seconds per file (default 3600)
  --until <HH:MM[:SS]|RFC3339>    stop cleanly at this local time
  --audio <aac|wav|off>           audio mode (default aac; wav writes a sidecar .wav)
  --no-wait                       fail if no camera instead of polling for one
  --max-seg-bytes <N>             rotate segment early above this size (default 2.5 GB)
  --anchor-repo <OWNER/REPO>      anchor chain heads to GitHub as commits
  --test-source                   synthetic frames, no camera (pipeline test)
  --list                          list cameras and exit
"
    );
    std::process::exit(2);
}

fn parse_args() -> Config {
    let mut cfg = Config::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let mut list = false;
    macro_rules! next {
        ($name:expr) => {{
            i += 1;
            if i >= args.len() {
                eprintln!("missing value for {}", $name);
                usage();
            }
            args[i].clone()
        }};
    }
    while i < args.len() {
        match args[i].as_str() {
            "--camera" => cfg.camera = next!("--camera"),
            "--out" => cfg.out_dir = PathBuf::from(next!("--out")),
            "--every" => cfg.every = Some(next!("--every").parse().unwrap_or_else(|_| usage())),
            "--play-fps" => cfg.play_fps = next!("--play-fps").parse().unwrap_or_else(|_| usage()),
            "--bitrate" => cfg.bitrate = Some(next!("--bitrate").parse().unwrap_or_else(|_| usage())),
            "--seg-secs" => cfg.seg_secs = next!("--seg-secs").parse().unwrap_or_else(|_| usage()),
            "--until" => cfg.until = Some(parse_until(&next!("--until")).unwrap_or_else(|e| {
                eprintln!("{e:#}");
                usage();
            })),
            "--audio" => {
                cfg.audio = match next!("--audio").as_str() {
                    "aac" => AudioMode::Aac,
                    "wav" => AudioMode::Wav,
                    "off" => AudioMode::Off,
                    _ => usage(),
                }
            }
            "--no-wait" => cfg.wait_camera = false,
            "--max-seg-bytes" => cfg.max_seg_bytes = next!("--max-seg-bytes").parse().unwrap_or_else(|_| usage()),
            "--anchor-repo" => cfg.anchor_repo = Some(next!("--anchor-repo")),
            "--test-source" => cfg.test_source = true,
            "--list" => list = true,
            _ => usage(),
        }
        i += 1;
    }
    if list {
        list_cameras();
        std::process::exit(0);
    }
    if cfg.every.is_some() && cfg.audio != AudioMode::Off {
        log!("audio disabled automatically in time-lapse mode (video is re-stamped; real-time audio cannot be mixed in)");
        cfg.audio = AudioMode::Off;
    }
    #[cfg(not(feature = "fdk-aac"))]
    if cfg.audio == AudioMode::Aac {
        log!("built without the fdk-aac feature; falling back to wav sidecar");
        cfg.audio = AudioMode::Wav;
    }
    cfg
}

fn list_cameras() {
    match nokhwa::query(nokhwa::native_api_backend().expect("native camera backend")) {
        Ok(devs) => {
            if devs.is_empty() {
                println!("no cameras found");
            }
            for (i, d) in devs.iter().enumerate() {
                println!("[{i}] {}", d.human_name());
            }
        }
        Err(e) => println!("camera query failed: {e}"),
    }
    match audio::probe_default_mic() {
        Ok(name) => println!("default microphone: {name}"),
        Err(_) => println!("no default microphone"),
    }
}

/// Pick the camera to use: name substring match first, then numeric index.
fn find_camera(want: &str) -> Option<nokhwa::utils::CameraIndex> {
    let devs = nokhwa::query(nokhwa::native_api_backend().expect("native camera backend")).ok()?;
    if devs.is_empty() {
        return None;
    }
    if !want.is_empty() {
        if let Ok(idx) = want.parse::<usize>() {
            return devs.get(idx).map(|d| d.index().clone());
        }
        let lower = want.to_lowercase();
        if let Some(d) = devs.iter().find(|d| d.human_name().to_lowercase().contains(&lower)) {
            return Some(d.index().clone());
        }
        log!("no camera matches '{want}'; using first device");
    }
    Some(devs[0].index().clone())
}

fn main() -> Result<()> {
    // ---- subcommands that don't record ----
    let args: Vec<String> = std::env::args().collect();
    if let Some(sub) = args.get(1).map(String::as_str) {
        match sub {
            "verify" => {
                let dir = args.get(2).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("recordings"));
                let ok = chain::verify_cmd(&dir)?;
                std::process::exit(if ok { 0 } else { 1 });
            }
            "retire" => {
                // retire <dir> <file...> [--keep]
                let dir = args.get(2).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("recordings"));
                let files: Vec<PathBuf> = args[3..]
                    .iter()
                    .filter(|a| !a.starts_with("--"))
                    .map(PathBuf::from)
                    .collect();
                if files.is_empty() {
                    eprintln!("usage: timelapser retire <dir> <file...> [--keep]");
                    std::process::exit(2);
                }
                let keep = args.iter().any(|a| a == "--keep");
                chain::retire_cmd(&dir, &files, keep)?;
                std::process::exit(0);
            }
            _ => {}
        }
    }

    let cfg = parse_args();
    std::fs::create_dir_all(&cfg.out_dir)
        .with_context(|| format!("creating output dir {}", cfg.out_dir.display()))?;

    // Crash recovery: any segment with a leftover journal gets re-muxed in place
    // before a new recording starts.
    let recovered = writer::recover_interrupted(&cfg.out_dir)?;
    if recovered > 0 {
        log!("startup: recovered {recovered} interrupted segment(s)");
    }

    // Tamper-evident chain: bind every finalized segment (and the pre-existing
    // backlog) into a signed hash chain; optionally anchor heads to GitHub.
    chain::start_worker(cfg.out_dir.clone(), cfg.anchor_repo.clone())?;

    ctrlc::set_handler(|| {
        log!("stop requested (Ctrl-C); finalizing current segment...");
        RUNNING.store(false, Ordering::Relaxed);
    })
    .context("installing ctrl-c handler")?;

    let cam_index = if cfg.test_source {
        None
    } else {
        // Wait for a camera to appear: poll until found, deadline, or stop.
        let mut heartbeat = 0u32;
        loop {
            if !RUNNING.load(Ordering::Relaxed) {
                bail!("stopped before any camera appeared");
            }
            if let Some(idx) = find_camera(&cfg.camera) {
                if heartbeat > 0 {
                    log!("camera appeared; starting");
                }
                break Some(idx);
            }
            if !cfg.wait_camera {
                bail!("no camera found (use --list; remove --no-wait to poll until one appears)");
            }
            if let Some(deadline) = cfg.until {
                if Local::now() >= deadline {
                    bail!("--until deadline reached while waiting for a camera; nothing recorded");
                }
            }
            if heartbeat % 12 == 0 {
                log!("waiting for a camera to be attached... ({})", cfg.camera.as_str().is_empty().then_some("any").unwrap_or(&cfg.camera));
            }
            heartbeat += 1;
            std::thread::sleep(Duration::from_secs(5));
        }
    };

    let (vtx, vrx) = crossbeam_channel::bounded::<(u64, image::RgbImage)>(8);
    let (atx, arx) = crossbeam_channel::bounded::<(u64, Vec<i16>)>(32);

    // Camera / synthetic frames.
    std::thread::Builder::new()
        .name("capture".into())
        .spawn({
            let cfg = cfg.clone();
            let cam_index = cam_index.clone();
            move || {
                let r = if cfg.test_source {
                    capture::run_test_source(&cfg, vtx)
                } else {
                    capture::run(&cfg, cam_index.expect("camera index"), vtx)
                };
                if let Err(e) = r {
                    log!("capture thread ended: {e:#}");
                }
                // Dropping tx (on return) tells the writer the video stream is over.
            }
        })
        .context("spawning capture thread")?;

    // Microphone (optional — absent mic just means a video-only file).
    if cfg.audio != AudioMode::Off {
        std::thread::Builder::new()
            .name("audio".into())
            .spawn({
                let cfg = cfg.clone();
                move || {
                    if let Err(e) = audio::run(&cfg, atx) {
                        log!("audio thread ended: {e:#}");
                    }
                }
            })
            .context("spawning audio thread")?;
    }

    // Encode + mux + rotation. Runs on the main thread; also watches the deadline.
    let writer_handle = std::thread::Builder::new()
        .name("writer".into())
        .spawn({
            let cfg = cfg.clone();
            move || writer::run(&cfg, vrx, arx)
        })
        .context("spawning writer thread")?;

    // Deadline monitor.
    loop {
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        if let Some(deadline) = cfg.until {
            if Local::now() >= deadline {
                log!("--until deadline reached; finalizing...");
                RUNNING.store(false, Ordering::Relaxed);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    let result = writer_handle
        .join()
        .map_err(|_| anyhow::anyhow!("writer thread panicked"))?;
    // Finalize any pending chain records/anchors before exit.
    chain::flush();
    match &result {
        Ok(segs) if !segs.is_empty() => {
            log!("done: {} segment(s)", segs.len());
            for s in segs {
                log!("  {}", s.display());
            }
        }
        Ok(_) => log!("done: no segments were produced"),
        Err(_) => {}
    }
    result.map(|_| ())
}
