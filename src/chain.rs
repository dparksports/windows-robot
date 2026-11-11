//! Tamper-evident evidence chain (v0.3.0).
//!
//! Every finalized segment (and later retirements) becomes a signed record in
//! `chain.tlr` (JSONL). Each record carries the SHA-256 of its files and the
//! previous record's head: `head_n = SHA-256("prev_head|canonical_record")`.
//! Records are signed with an Ed25519 key generated on first run. The latest
//! head is optionally anchored to a GitHub repository (one commit per anchor),
//! giving the chain an externally-timestamped root an on-box attacker cannot
//! rewrite. `timelapser verify <dir>` re-checks everything.

use crate::log;
use anyhow::{bail, Context, Result};
use base64::Engine;
use chrono::Local;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::OnceLock;

pub const CHAIN_FILE: &str = "chain.tlr";
const KEY_FILE: &str = ".tl-signing-key";
pub const PUBKEY_FILE: &str = "chain-pubkey.hex";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ChainRecord {
    pub r#type: String, // "baseline" | "seg" | "retire"
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts_end: Option<String>,
    pub files: Vec<FileEntry>,
    pub prev_head: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub sig: String,
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn hash_file(path: &Path) -> Result<FileEntry> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut f, &mut hasher)?;
    Ok(FileEntry {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        sha256: hex::encode(hasher.finalize()),
        size: f.metadata()?.len(),
    })
}

/// Canonical form that gets hashed: the record with head/sig cleared —
/// deterministic field order, excludes the fields being computed.
fn canonical(rec: &ChainRecord) -> String {
    let mut r = rec.clone();
    r.head = String::new();
    r.sig = String::new();
    serde_json::to_string(&r).expect("serialize chain record")
}

fn head_of(rec: &ChainRecord) -> String {
    sha256_hex(format!("{}|{}", rec.prev_head, canonical(rec)).as_bytes())
}

/// Load or create the signing keypair inside the recordings dir.
fn ensure_keypair(dir: &Path) -> Result<SigningKey> {
    let key_path = dir.join(KEY_FILE);
    if key_path.exists() {
        let seed = std::fs::read(&key_path)?;
        let bytes: [u8; 32] = seed
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("signing key file corrupt"))?;
        return Ok(SigningKey::from_bytes(&bytes));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("OS RNG: {e:?}"))?;
    std::fs::write(&key_path, seed)?;
    let key = SigningKey::from_bytes(&seed);
    std::fs::write(dir.join(PUBKEY_FILE), hex::encode(key.verifying_key().as_bytes()))?;
    log!(
        "chain: new signing key created; anchor {} outside this machine to make forgery provable",
        dir.join(PUBKEY_FILE).display()
    );
    Ok(key)
}

pub fn load_pubkey(dir: &Path) -> Result<VerifyingKey> {
    let hexstr = std::fs::read_to_string(dir.join(PUBKEY_FILE))?.trim().to_string();
    let bytes = hex::decode(hexstr)?;
    let arr: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad pubkey"))?;
    Ok(VerifyingKey::from_bytes(&arr)?)
}

/// Read the whole chain.
pub fn read_chain(dir: &Path) -> Result<Vec<ChainRecord>> {
    let p = dir.join(CHAIN_FILE);
    if !p.exists() {
        return Ok(Vec::new());
    }
    let f = std::fs::File::open(&p)?;
    let mut out = Vec::new();
    for (i, line) in std::io::BufReader::new(f).lines().enumerate() {
        let line = line.context("reading chain")?;
        if line.trim().is_empty() {
            continue;
        }
        let rec: ChainRecord =
            serde_json::from_str(&line).with_context(|| format!("chain line {} unparseable", i + 1))?;
        out.push(rec);
    }
    Ok(out)
}

fn last_state(dir: &Path) -> (u64, String) {
    match read_chain(dir).ok().and_then(|c| c.last().cloned()) {
        Some(r) => (r.seq, r.head),
        None => (0, "GENESIS".to_string()),
    }
}

/// Append a signed record to the chain (worker, retire and tests).
pub fn append_record(dir: &Path, key: &SigningKey, mut rec: ChainRecord) -> Result<ChainRecord> {
    let (last_seq, prev_head) = last_state(dir);
    rec.seq = last_seq + 1;
    rec.prev_head = prev_head;
    rec.head = head_of(&rec);
    let sig = key.sign(rec.head.as_bytes());
    rec.sig = hex::encode(sig.to_bytes());
    let line = serde_json::to_string(&rec)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(CHAIN_FILE))?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    f.flush()?;
    f.sync_data()?;
    Ok(rec)
}

// ---------------------------------------------------------------- worker ---

enum Job {
    Baseline { files: Vec<PathBuf> },
    Segment { mp4: PathBuf, wav: Option<PathBuf>, ts_start: String },
    Event { kind: String, wall: String, frame: Option<PathBuf> },
}

/// tl_* recordings currently in the dir (snapshot).
fn list_backlog(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("tl_") && (name.ends_with(".mp4") || name.ends_with(".wav")) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

static TX: std::sync::Mutex<Option<SyncSender<Job>>> = std::sync::Mutex::new(None);
static WORKER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

/// Start the background chain worker. Recording is never blocked: hashing,
/// signing and anchoring happen off the writer thread; chain problems are
/// logged, never fatal to recording.
pub fn start_worker(dir: PathBuf, anchor_repo: Option<String>) -> Result<()> {
    let key = ensure_keypair(&dir)?;
    let chain_id: String = hex::encode(&key.verifying_key().as_bytes()[..4]).to_string();
    // Snapshot the backlog BEFORE any new recording starts, so the baseline can
    // never race the first new segment file.
    let backlog = list_backlog(&dir);
    let (tx, rx) = sync_channel::<Job>(64);
    {
        let mut g = TX.lock().unwrap();
        if g.is_some() {
            return Ok(()); // worker already running
        }
        *g = Some(tx);
    }
    let handle = std::thread::Builder::new()
        .name("chain".into())
        .spawn(move || {
            // Baseline first (queued below), then segments in order. Anchoring
            // runs inline: this thread is already off the recording path.
            while let Ok(job) = rx.recv() {
                let rec = match job {
                    Job::Baseline { files } => baseline(&dir, &key, &files),
                    Job::Segment { mp4, wav, ts_start } => {
                        segment(&dir, &key, &mp4, wav.as_deref(), &ts_start)
                    }
                    Job::Event { kind, wall, frame } => event(&dir, &key, &kind, &wall, frame.as_deref()),
                };
                match rec {
                    Ok(r) => {
                        if let Some(repo) = anchor_repo.as_deref() {
                            anchor(repo, &r, &chain_id);
                        }
                    }
                    Err(e) => log!("chain: record append failed: {e:#}"),
                }
            }
        })
        .context("spawning chain worker")?;
    *WORKER.lock().unwrap() = Some(handle);
    // Queue the baseline so pre-existing recordings enter the chain.
    if let Some(tx) = TX.lock().unwrap().as_ref() {
        let _ = tx.send(Job::Baseline { files: backlog });
    }
    Ok(())
}

/// Drain pending chain work and wait for the worker (including its anchor
/// uploads) to finish. Must be called before process exit, or the final
/// segment's record is lost.
pub fn flush() {
    let sender = TX.lock().unwrap().take();
    drop(sender); // close the channel -> worker exits after draining
    if let Some(h) = WORKER.lock().unwrap().take() {
        let _ = h.join();
    }
}

/// Notify the worker that a segment was finalized. Non-blocking; if no worker
/// is running (e.g. unit tests) this is a no-op.
pub fn record_segment(mp4: &Path, wav: Option<PathBuf>, ts_start: &str) {
    let g = TX.lock().unwrap();
    if let Some(tx) = g.as_ref() {
        let _ = tx.try_send(Job::Segment {
            mp4: mp4.to_path_buf(),
            wav,
            ts_start: ts_start.to_string(),
        });
    }
}

fn segment(dir: &Path, key: &SigningKey, mp4: &Path, wav: Option<&Path>, ts_start: &str) -> Result<ChainRecord> {
    let mut files = vec![hash_file(mp4).with_context(|| format!("hashing {}", mp4.display()))?];
    if let Some(w) = wav {
        if w.exists() {
            files.push(hash_file(w).with_context(|| format!("hashing {}", w.display()))?);
        }
    }
    let rec = ChainRecord {
        r#type: "seg".into(),
        seq: 0,
        ts_start: Some(ts_start.to_string()),
        ts_end: Some(Local::now().to_rfc3339()),
        files,
        prev_head: String::new(),
        head: String::new(),
        sig: String::new(),
    };
    let rec = append_record(dir, key, rec)?;
    log!(
        "chain: seq {} anchored over {} file(s), head {}",
        rec.seq,
        rec.files.len(),
        &rec.head[..16.min(rec.head.len())]
    );
    Ok(rec)
}

/// One-time record covering all pre-existing recordings (so history made
/// before the chain existed is still bound into it). The file list is a
/// snapshot taken before recording started.
fn baseline(dir: &Path, key: &SigningKey, backlog: &[PathBuf]) -> Result<ChainRecord> {
    let mut files = Vec::new();
    for p in backlog {
        if let Ok(fe) = hash_file(p) {
            files.push(fe);
        }
    }
    if files.is_empty() {
        log!("chain: baseline empty (no prior recordings)");
    }
    let rec = ChainRecord {
        r#type: "baseline".into(),
        seq: 0,
        ts_start: files
            .iter()
            .map(|f| f.name.clone())
            .min()
            .map(|n| n.trim_start_matches("tl_").trim_end_matches(".mp4|.wav").to_string()),
        ts_end: Some(Local::now().to_rfc3339()),
        files,
        prev_head: String::new(),
        head: String::new(),
        sig: String::new(),
    };
    let rec = append_record(dir, key, rec)?;
    log!("chain: baseline covers {} pre-existing file(s)", rec.files.len());
    Ok(rec)
}

/// Bind an event (and its saved frame) into the chain — a tamper-evident
/// event log: editing or removing event history breaks the chain.
fn event(dir: &Path, key: &SigningKey, kind: &str, wall: &str, frame: Option<&Path>) -> Result<ChainRecord> {
    let mut files = Vec::new();
    if let Some(f) = frame {
        if let Ok(fe) = hash_file(f) {
            files.push(fe);
        }
    }
    let rec = ChainRecord {
        r#type: "event".into(),
        seq: 0,
        ts_start: Some(wall.to_string()),
        ts_end: None,
        files,
        prev_head: String::new(),
        head: String::new(),
        sig: String::new(),
    };
    let rec = append_record(dir, key, rec)?;
    log!("chain: event record seq {} ({kind})", rec.seq);
    Ok(rec)
}

/// Queue an event record (called from capture/audio threads; non-blocking).
/// `frame` is the already-saved JPEG path under <out>/events/, if any.
pub fn record_event(kind: &str, wall: &str, frame: Option<&Path>) {
    if let Some(tx) = TX.lock().unwrap().as_ref() {
        let _ = tx.try_send(Job::Event {
            kind: kind.to_string(),
            wall: wall.to_string(),
            frame: frame.map(|p| p.to_path_buf()),
        });
    }
}


/// timestamped history. Anchor files are namespaced by the first bytes of the
/// chain's public key so different recording dirs never collide. Best-effort:
/// failures are logged and the chain continues; the previous anchor still
/// bounds the window.
fn anchor(repo: &str, rec: &ChainRecord, chain_id: &str) {
    let json = serde_json::to_string(rec).expect("serialize record");
    let content = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
    let path = format!("repos/{repo}/contents/anchor/chain-{chain_id}-{seq}.json", seq = rec.seq);
    let out = std::process::Command::new("gh")
        .args([
            "api", &path, "-X", "PUT",
            "-f", &format!("message=timelapser anchor seq {} head {}", rec.seq, &rec.head[..16]),
            "-f", &format!("content={content}"),
        ])
        .output();
    match out {
        Ok(o) if o.status.success() => log!("chain: anchored seq {} to {repo}", rec.seq),
        Ok(o) => log!(
            "chain: anchor failed for seq {}: {}",
            rec.seq,
            String::from_utf8_lossy(&o.stderr).lines().next().unwrap_or("?")
        ),
        Err(e) => log!("chain: anchor spawn failed: {e}"),
    }
}

// -------------------------------------------------------------- commands ---

pub struct VerifyReport {
    pub records: usize,
    pub breaks: Vec<String>,
    pub gaps: Vec<String>,
    pub last_head: Option<String>,
}

pub fn verify(dir: &Path) -> Result<VerifyReport> {
    let chain = read_chain(dir)?;
    if chain.is_empty() {
        bail!("no chain found in {}", dir.display());
    }
    let pubkey = load_pubkey(dir).ok();
    let mut breaks = Vec::new();
    let mut gaps = Vec::new();
    let mut prev: Option<&ChainRecord> = None;

    for rec in &chain {
        // 1. linkage + head recomputation
        let expect_prev = prev.map(|p| p.head.as_str()).unwrap_or("GENESIS");
        if rec.prev_head != expect_prev {
            breaks.push(format!(
                "seq {}: prev_head does not match prior head (chain fork/truncation)",
                rec.seq
            ));
        }
        if head_of(rec) != rec.head {
            breaks.push(format!("seq {}: head mismatch (record fields altered)", rec.seq));
        }
        // 2. signature
        if let Some(pk) = &pubkey {
            let sig_bytes = match hex::decode(&rec.sig) {
                Ok(b) => match Signature::from_slice(&b) {
                    Ok(s) => Some(s),
                    Err(_) => None,
                },
                Err(_) => None,
            };
            match sig_bytes {
                Some(sig) => {
                    if pk.verify(rec.head.as_bytes(), &sig).is_err() {
                        breaks.push(format!("seq {}: bad signature", rec.seq));
                    }
                }
                None => breaks.push(format!("seq {}: signature missing/unparseable", rec.seq)),
            }
        } else {
            breaks.push("pubkey missing — signature checks skipped".into());
        }
        // 3. files exist and hash correctly (retire records: they are GONE by design)
        if rec.r#type != "retire" {
            for fe in &rec.files {
                // segment files live in the dir root; event frames in events/
                let p = if dir.join(&fe.name).exists() {
                    dir.join(&fe.name)
                } else {
                    dir.join("events").join(&fe.name)
                };
                if !p.exists() {
                    breaks.push(format!("seq {}: file missing: {}", rec.seq, fe.name));
                    continue;
                }
                match hash_file(&p) {
                    Ok(actual) if actual.sha256 != fe.sha256 => {
                        breaks.push(format!("seq {}: file modified: {}", rec.seq, fe.name));
                    }
                    Ok(actual) if actual.size != fe.size => {
                        breaks.push(format!("seq {}: file size changed: {}", rec.seq, fe.name));
                    }
                    Err(e) => breaks.push(format!("seq {}: hashing {}: {e}", rec.seq, fe.name)),
                    Ok(_) => {}
                }
            }
        }
        // 4. coverage gaps between consecutive segments (informational)
        if let (Some(p), Some(ts_s), Some(ts_e)) = (
            prev,
            rec.ts_start.clone(),
            prev.and_then(|p| p.ts_end.clone()),
        ) {
            if rec.r#type == "seg" && p.r#type == "seg" {
                if let (Ok(a), Ok(b)) = (
                    chrono::DateTime::parse_from_rfc3339(&ts_e),
                    chrono::DateTime::parse_from_rfc3339(&ts_s),
                ) {
                    let gap = b - a;
                    if gap.num_seconds() > 120 {
                        gaps.push(format!(
                            "unrecorded span: {} -> {} ({:.1} h)",
                            a.with_timezone(&Local).format("%m-%d %H:%M"),
                            b.with_timezone(&Local).format("%m-%d %H:%M"),
                            gap.num_hours() as f64 + gap.num_minutes() as f64 / 60.0
                        ));
                    }
                }
            }
        }
        prev = Some(rec);
    }
    Ok(VerifyReport {
        records: chain.len(),
        breaks,
        gaps,
        last_head: chain.last().map(|r| r.head.clone()),
    })
}

pub fn verify_cmd(dir: &Path) -> Result<bool> {
    let report = verify(dir)?;
    println!("chain records: {}", report.records);
    println!("last head:     {}", report.last_head.as_deref().unwrap_or("-"));
    if !report.gaps.is_empty() {
        println!("\ncoverage gaps (recorder stopped/disarmed):");
        for g in &report.gaps {
            println!("  {g}");
        }
    }
    if report.breaks.is_empty() {
        println!("\nOK: chain intact, all recorded files verified");
        Ok(true)
    } else {
        println!("\nTAMPER EVIDENCE / PROBLEMS:");
        for b in &report.breaks {
            println!("  {b}");
        }
        Ok(false)
    }
}

/// `timelapser retire <dir> <files...> [--keep]`: bind the files into the
/// chain as deleted-by-owner, then remove them. A later `verify` sees the
/// retirement record instead of reporting missing files.
pub fn retire_cmd(dir: &Path, files: &[PathBuf], keep: bool) -> Result<()> {
    let key = ensure_keypair(dir)?;
    let mut entries = Vec::new();
    for f in files {
        let p = if f.is_absolute() { f.clone() } else { dir.join(f) };
        entries.push(hash_file(&p).with_context(|| format!("hashing {}", p.display()))?);
    }
    let rec = ChainRecord {
        r#type: "retire".into(),
        seq: 0,
        ts_start: None,
        ts_end: Some(Local::now().to_rfc3339()),
        files: entries,
        prev_head: String::new(),
        head: String::new(),
        sig: String::new(),
    };
    let rec = append_record(dir, &key, rec)?;
    log!("chain: seq {} retired {} file(s)", rec.seq, files.len());
    if !keep {
        for f in files {
            let p = if f.is_absolute() { f.clone() } else { dir.join(f) };
            let _ = std::fs::remove_file(&p);
        }
        println!("retired and deleted");
    } else {
        println!("retired (files kept)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tlchain-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_file(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }

    fn seg_rec(mp4: &Path, ts: &str) -> ChainRecord {
        let fe = hash_file(mp4).unwrap();
        ChainRecord {
            r#type: "seg".into(),
            seq: 0,
            ts_start: Some(ts.to_string()),
            ts_end: None,
            files: vec![fe],
            prev_head: String::new(),
            head: String::new(),
            sig: String::new(),
        }
    }

    #[test]
    fn roundtrip_and_tamper_detection() {
        let dir = tmpdir("rt");
        let key = SigningKey::from_bytes(&[7u8; 32]);
        std::fs::write(dir.join(PUBKEY_FILE), hex::encode(key.verifying_key().as_bytes())).unwrap();

        let f1 = write_file(&dir, "tl_a.mp4", b"hello world");
        let _rec1 = append_record(&dir, &key, seg_rec(&f1, "2026-01-01T10:00:00+00:00")).unwrap();
        let f2 = write_file(&dir, "tl_b.mp4", b"second segment");
        let rec2 = append_record(&dir, &key, seg_rec(&f2, "2026-01-01T11:00:00+00:00")).unwrap();
        assert_eq!(rec2.seq, 2);
        assert_eq!(rec2.prev_head, _rec1.head);

        // clean chain verifies
        let report = verify(&dir).unwrap();
        assert!(report.breaks.is_empty(), "{:?}", report.breaks);

        // modifying a covered file is detected
        std::fs::write(&f1, b"hello tampered").unwrap();
        let report = verify(&dir).unwrap();
        assert!(
            report.breaks.iter().any(|b| b.contains("modified")),
            "{:?}",
            report.breaks
        );
        std::fs::write(&f1, b"hello world").unwrap();

        // deleting a covered file is detected
        let _ = std::fs::remove_file(&f2);
        let report = verify(&dir).unwrap();
        assert!(
            report.breaks.iter().any(|b| b.contains("missing")),
            "{:?}",
            report.breaks
        );
        let _ = std::fs::remove_dir_all(&dir);

        // forging: edit a record's fields but keep the old head/signature
        let dir2 = tmpdir("forge");
        std::fs::write(dir2.join(PUBKEY_FILE), hex::encode(key.verifying_key().as_bytes())).unwrap();
        let fa = write_file(&dir2, "tl_x.mp4", b"data");
        let rec = append_record(&dir2, &key, seg_rec(&fa, "2026-01-01T10:00:00+00:00")).unwrap();
        // forged line: ts_end changed, original head/sig kept
        let doctored = serde_json::json!({
            "type": rec.r#type,
            "seq": rec.seq,
            "ts_start": rec.ts_start,
            "ts_end": "2026-01-01T12:00:00+00:00",
            "files": rec.files,
            "prev_head": rec.prev_head,
            "head": rec.head,
            "sig": rec.sig,
        });
        std::fs::write(dir2.join(CHAIN_FILE), doctored.to_string() + "\n").unwrap();
        let report = verify(&dir2).unwrap();
        assert!(
            report.breaks.iter().any(|b| b.contains("head mismatch")),
            "{:?}",
            report.breaks
        );
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
