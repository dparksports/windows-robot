//! Out-of-band event notifications (v0.4.0).
//!
//! The whole point: the event frame and its metadata leave this machine
//! within seconds of the event, so an on-prem attacker who later wipes or
//! edits local storage cannot unsend what was already delivered.
//!
//! Sinks:
//!   - webhook (multipart POST with the JPEG — works with Discord, Slack
//!     bridges, or any receiver; Discord gives instant phone push)
//!   - GitHub issue (commits the frame via gh, then opens an issue — GitHub
//!     notifies the repo owner by email/push; needs no new credentials)

use crate::events::EventKind;
use crate::log;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Mutex;
use std::time::Duration;

pub struct Notifier {
    tx: SyncSender<Job>,
    last_sent: Mutex<std::collections::HashMap<(String, String), std::time::Instant>>,
    min_interval: Duration,
}

struct Job {
    kind: &'static str,
    wall: String,
    jpeg: Option<Vec<u8>>,
}

#[derive(Clone)]
pub enum Sink {
    Webhook(String),
    Issue { repo: String },
}

impl Notifier {
    pub fn start(sinks: Vec<Sink>, min_interval: Duration) -> Notifier {
        let (tx, rx) = sync_channel::<Job>(64);
        let n = Notifier {
            tx,
            last_sent: Mutex::new(std::collections::HashMap::new()),
            min_interval,
        };
        std::thread::Builder::new()
            .name("notify".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    for sink in &sinks {
                        let r = match sink {
                            Sink::Webhook(url) => webhook(url, &job),
                            Sink::Issue { repo } => github_issue(repo, &job),
                        };
                        if let Err(e) = r {
                            log!("notify: {e:#}");
                        }
                    }
                }
            })
            .ok();
        n
    }

    /// Fire-and-forget with per-kind throttling.
    pub fn notify(&self, kind: EventKind, wall: &str, jpeg: Option<Vec<u8>>) {
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        let key = (kind.as_str().to_string(), day);
        let mut g = self.last_sent.lock().unwrap();
        if let Some(t) = g.get(&key) {
            if t.elapsed() < self.min_interval {
                return; // throttled; the recording itself still captures everything
            }
        }
        g.insert(key, std::time::Instant::now());
        drop(g);
        let _ = self.tx.try_send(Job {
            kind: kind.as_str(),
            wall: wall.to_string(),
            jpeg,
        });
    }
}

fn webhook(url: &str, job: &Job) -> anyhow::Result<()> {
    let boundary = "----timelapser7712";
    let mut body: Vec<u8> = Vec::new();
    let meta = serde_json::json!({
        "content": format!("🚨 {} event at {} (timelapser)", job.kind, job.wall),
        "kind": job.kind,
        "wall": job.wall,
    });
    body.extend_from_slice(
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{meta}\r\n",
            b = boundary,
            meta = meta
        )
        .as_bytes(),
    );
    if let Some(j) = &job.jpeg {
        body.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"frame.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n",
                b = boundary
            )
            .as_bytes(),
        );
        body.extend_from_slice(j);
        body.extend_from_slice(format!("\r\n--{b}--\r\n", b = boundary).as_bytes());
    } else {
        body.extend_from_slice(format!("--{b}--\r\n", b = boundary).as_bytes());
    }
    let resp = ureq::post(url)
        .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .timeout(Duration::from_secs(15))
        .send_bytes(&body);
    match resp {
        Ok(r) if r.status() < 300 => {
            log!("notify: webhook delivered ({})", r.status());
            Ok(())
        }
        Ok(r) => anyhow::bail!("webhook status {}", r.status()),
        Err(e) => Err(anyhow::anyhow!("webhook: {e}")),
    }
}

fn github_issue(repo: &str, job: &Job) -> anyhow::Result<()> {
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S%.3f");
    let jpg_name = format!("evt_{stamp}_{}.jpg", job.kind);
    // 1) commit the frame off-box (evidence survives local tampering).
    //    The base64 body is passed via a temp file: Windows command lines cap
    //    at ~32K chars and a JPEG exceeds that once encoded.
    let mut blob_url = String::new();
    if let Some(j) = &job.jpeg {
        let content = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(j)
        };
        let body = serde_json::json!({
            "message": format!("event {} {}", job.kind, job.wall),
            "content": content,
        });
        let tmp = std::env::temp_dir().join(format!("tl-notify-{}.json", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, body.to_string()) {
            log!("notify: temp body write failed: {e}");
        } else {
            let path = format!("repos/{repo}/contents/events/{jpg_name}");
            // The chain-anchor commits to the same branch; a 409 race is normal —
            // retry once after a beat.
            let mut out = None;
            for attempt in 0..2 {
                let o = std::process::Command::new("gh")
                    .args(["api", &path, "-X", "PUT", "--input"])
                    .arg(&tmp)
                    .output()
                    .map_err(|e| anyhow::anyhow!("gh spawn: {e}"))?;
                let ok = o.status.success();
                let conflicted = String::from_utf8_lossy(&o.stderr).contains("409");
                out = Some(o);
                if ok || !conflicted || attempt == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            let out = out.unwrap();
            if out.status.success() {
                blob_url = format!("https://github.com/{repo}/blob/main/events/{jpg_name}");
            } else {
                log!(
                    "notify: frame commit failed: {}",
                    String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("?")
                );
            }
            let _ = std::fs::remove_file(&tmp);
        }
    }
    // 2) open an issue -> owner gets a GitHub notification (email/push)
    let body = if blob_url.is_empty() {
        format!("**{kind}** event at {wall}.\n(frame unavailable)", kind = job.kind, wall = job.wall)
    } else {
        format!("**{kind}** event at {wall}.\n\n![event frame]({blob_url})", kind = job.kind, wall = job.wall)
    };
    let title = format!("🚨 {kind} event {wall}", kind = job.kind, wall = job.wall);
    let out = std::process::Command::new("gh")
        .args([
            "api", &format!("repos/{repo}/issues"),
            "-f", &format!("title={title}"),
            "-f", &format!("body={body}"),
        ])
        .output()
        .map_err(|e| anyhow::anyhow!("gh spawn: {e}"))?;
    if out.status.success() {
        log!("notify: issue opened on {repo}");
        Ok(())
    } else {
        anyhow::bail!(
            "issue create failed: {}",
            String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("?")
        )
    }
}
