// Cloud forwarder: spool every decoded v2 packet, drain it to the dashboard
// Worker, and post a periodic receiver heartbeat.
//
// Design notes:
// - The spool is a plain file, so a restart (including one mid-drain) simply
//   re-reads it. Posting is idempotent on (node_id, seq), so a re-post after a
//   failed truncation is harmless.
// - curl is used for HTTPS so the release build adds no Rust dependency on the
//   small Pi. The token is read once from the environment, written once to a
//   mode-600 header file, and never logged or inherited by the child process.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::packet::WindPacketV2;

const BASE_URL: &str = "https://oyster-wind-dashboard.michel-dauguet.workers.dev";
const SPOOL_DIR: &str = "/var/lib/oyster-rx";
const RUN_DIR: &str = "/run/oyster-rx";
const AUTH_HEADER_PATH: &str = "/run/oyster-rx/auth-header";
const BODY_PATH: &str = "/run/oyster-rx/body.json";
const RESPONSE_PATH: &str = "/run/oyster-rx/response.json";
const DRAIN_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(600);
const MAX_BATCH: usize = 500;
const MAX_ATTEMPTS: u32 = 3;

struct Stats {
    last_packet_at: Option<Instant>,
    last_rssi: Option<i32>,
    last_snr: Option<i32>,
    packets_since_last: u64,
}

pub struct Cloud {
    spool_path: PathBuf,
    auth_header_path: PathBuf,
    body_path: PathBuf,
    response_path: PathBuf,
    started: Instant,
    file_lock: Mutex<()>,
    http_lock: Mutex<()>,
    stats: Mutex<Stats>,
}

struct PostResult {
    status: u16,
    accepted: i64,
    body: String,
}

impl Cloud {
    /// Build the forwarder from the environment. Returns `None` (and logs why)
    /// if the token is missing or the working directories cannot be prepared;
    /// the receiver keeps running locally in that case.
    pub fn start_from_env() -> Option<Arc<Cloud>> {
        let token = match std::env::var("INGEST_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t,
            _ => {
                println!("CLOUD: INGEST_TOKEN is not set - cloud forwarding disabled");
                return None;
            }
        };

        if let Err(e) = ensure_dir(SPOOL_DIR, 0o700).and_then(|_| ensure_dir(RUN_DIR, 0o700)) {
            println!("CLOUD: cannot create working directories: {}", e);
            return None;
        }

        let auth_header_path = PathBuf::from(AUTH_HEADER_PATH);
        let header = format!(
            "Authorization: Bearer {}\nContent-Type: application/json\n",
            token.trim()
        );
        if let Err(e) = write_private(&auth_header_path, header.as_bytes()) {
            println!("CLOUD: cannot write auth header: {}", e);
            return None;
        }

        match ntp_synchronised() {
            Some(v) if v == "yes" => println!("CLOUD: clock is NTP-synchronised"),
            Some(v) => println!(
                "CLOUD: WARNING clock is not NTP-synchronised (NTPSynchronized={}); archive timestamps may be wrong",
                v
            ),
            None => println!("CLOUD: WARNING could not read NTP status; check the Pi clock"),
        }

        let spool_path = PathBuf::from(format!("{}/spool.jsonl", SPOOL_DIR));
        if let Err(e) = OpenOptions::new().create(true).append(true).open(&spool_path) {
            println!("CLOUD: cannot open spool file: {}", e);
            return None;
        }

        println!("CLOUD: forwarding enabled, spool at {}", spool_path.display());

        Some(Arc::new(Cloud {
            spool_path,
            auth_header_path,
            body_path: PathBuf::from(BODY_PATH),
            response_path: PathBuf::from(RESPONSE_PATH),
            started: Instant::now(),
            file_lock: Mutex::new(()),
            http_lock: Mutex::new(()),
            stats: Mutex::new(Stats {
                last_packet_at: None,
                last_rssi: None,
                last_snr: None,
                packets_since_last: 0,
            }),
        }))
    }

    /// Append one decoded packet to the spool and update the heartbeat stats.
    pub fn enqueue(&self, p: &WindPacketV2, rssi: i32, snr: i32) {
        let received_at = utc_now_iso8601();
        let line = row_json(p, rssi, snr, &received_at);

        {
            let _guard = self.file_lock.lock().unwrap();
            if let Err(e) = append_line(&self.spool_path, &line) {
                println!("CLOUD: spool append failed: {}", e);
                return;
            }
        }

        let mut s = self.stats.lock().unwrap();
        s.last_packet_at = Some(Instant::now());
        s.last_rssi = Some(rssi);
        s.last_snr = Some(snr);
        s.packets_since_last += 1;
    }
}

/// Spawn the two forwarder threads: a drain loop and a heartbeat loop.
pub fn spawn_forwarders(cloud: Arc<Cloud>) {
    let hb = cloud.clone();
    std::thread::spawn(move || {
        // One heartbeat at startup, so a restart is visible in the archive.
        hb.post_heartbeat();
        loop {
            std::thread::sleep(HEARTBEAT_INTERVAL);
            hb.post_heartbeat();
        }
    });

    let drain = cloud.clone();
    std::thread::spawn(move || {
        // Flush any backlog left by a previous run before settling into a loop.
        drain.drain_once();
        loop {
            std::thread::sleep(DRAIN_INTERVAL);
            drain.drain_once();
        }
    });
}

impl Cloud {
    fn drain_once(&self) {
        let lines = {
            let _guard = self.file_lock.lock().unwrap();
            match read_lines(&self.spool_path) {
                Ok(l) => l,
                Err(e) => {
                    println!("CLOUD: spool read failed: {}", e);
                    return;
                }
            }
        };
        if lines.is_empty() {
            return;
        }

        let take = lines.len().min(MAX_BATCH);
        let body = format!("[{}]", lines[..take].join(","));

        match self.post(&format!("{}/ingest", BASE_URL), &body) {
            Ok(r) if r.status == 200 => {
                {
                    let _guard = self.file_lock.lock().unwrap();
                    // Re-read so any packet appended during the POST is kept;
                    // drop only the first `take` lines, the ones just posted.
                    match read_lines(&self.spool_path) {
                        Ok(current) => {
                            let remaining = current[take.min(current.len())..].join("\n");
                            if let Err(e) = rewrite_spool(&self.spool_path, &remaining) {
                                println!("CLOUD: spool rewrite failed: {}", e);
                            }
                        }
                        Err(e) => println!(
                            "CLOUD: spool re-read failed, leaving spool intact: {}",
                            e
                        ),
                    }
                }
                println!("CLOUD: posted {} row(s), accepted={}", take, r.accepted);
            }
            Ok(r) => println!(
                "CLOUD: /ingest returned HTTP {} ({}), keeping {} row(s) spooled",
                r.status,
                r.body.trim(),
                lines.len()
            ),
            Err(e) => println!(
                "CLOUD: /ingest failed: {}, keeping {} row(s) spooled",
                e,
                lines.len()
            ),
        }
    }

    fn post_heartbeat(&self) {
        let received_at = utc_now_iso8601();
        let (age, rssi, snr, sent) = {
            let s = self.stats.lock().unwrap();
            (
                s.last_packet_at.map(|t| t.elapsed().as_secs()),
                s.last_rssi,
                s.last_snr,
                s.packets_since_last,
            )
        };
        let uptime = self.started.elapsed().as_secs();
        let body = heartbeat_json(&received_at, age, sent, rssi, snr, uptime);

        match self.post(&format!("{}/heartbeat", BASE_URL), &body) {
            Ok(r) if r.status == 200 => {
                let mut s = self.stats.lock().unwrap();
                s.packets_since_last = s.packets_since_last.saturating_sub(sent);
                println!("CLOUD: heartbeat sent, accepted={}", r.accepted);
            }
            Ok(r) => println!(
                "CLOUD: heartbeat returned HTTP {} ({})",
                r.status,
                r.body.trim()
            ),
            Err(e) => println!("CLOUD: heartbeat failed: {}", e),
        }
    }

    /// POST a body with bounded retries. Retries transport errors and 5xx;
    /// a 4xx (e.g. a bad token) is returned at once, since retrying is futile.
    fn post(&self, url: &str, body: &str) -> Result<PostResult, String> {
        let _guard = self.http_lock.lock().unwrap();
        write_private(&self.body_path, body.as_bytes()).map_err(|e| e.to_string())?;

        let mut last_err = String::from("no attempt made");
        for attempt in 0..MAX_ATTEMPTS {
            let last = attempt + 1 == MAX_ATTEMPTS;
            match curl_post(url, &self.auth_header_path, &self.body_path, &self.response_path) {
                Ok(status) => {
                    let resp = fs::read_to_string(&self.response_path).unwrap_or_default();
                    let accepted = parse_accepted(&resp).unwrap_or(0);
                    if status < 500 || last {
                        return Ok(PostResult {
                            status,
                            accepted,
                            body: resp,
                        });
                    }
                    last_err = format!("HTTP {}", status);
                }
                Err(e) => {
                    last_err = e;
                }
            }
            let backoff = 2u64.pow(attempt);
            println!(
                "CLOUD: attempt {}/{} to {} failed: {}; retrying in {}s",
                attempt + 1,
                MAX_ATTEMPTS,
                url,
                last_err,
                backoff
            );
            std::thread::sleep(Duration::from_secs(backoff));
        }
        Err(last_err)
    }
}

fn curl_post(url: &str, auth_header: &Path, body: &Path, response: &Path) -> Result<u16, String> {
    let output = Command::new("/usr/bin/curl")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("--silent")
        .arg("--show-error")
        .arg("--connect-timeout")
        .arg("10")
        .arg("--max-time")
        .arg("30")
        .arg("-o")
        .arg(response)
        .arg("-w")
        .arg("%{http_code}")
        .arg("-H")
        .arg(format!("@{}", auth_header.display()))
        .arg("--data-binary")
        .arg(format!("@{}", body.display()))
        .arg(url)
        .output()
        .map_err(|e| format!("spawn curl: {}", e))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("curl exit {:?}: {}", output.status.code(), err));
    }

    let code = String::from_utf8_lossy(&output.stdout).trim().to_string();
    code.parse::<u16>()
        .map_err(|_| format!("unparseable HTTP status {:?}", code))
}

fn parse_accepted(body: &str) -> Option<i64> {
    let key = "\"accepted\"";
    let idx = body.find(key)?;
    let rest = body[idx + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let num: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    num.parse().ok()
}

fn row_json(p: &WindPacketV2, rssi: i32, snr: i32, received_at: &str) -> String {
    format!(
        "{{\"node_id\":{},\"seq\":{},\"received_at\":\"{}\",\"window_s\":{},\"n_sub\":{},\"wind_avg\":{},\"wind_gust\":{},\"wind_lull\":{},\"batt_mv\":{},\"flags\":{},\"rssi\":{},\"snr\":{}}}",
        p.node_id,
        p.sequence,
        received_at,
        p.window_s,
        p.n_sub,
        p.wind_avg,
        p.wind_gust,
        p.wind_lull,
        p.battery_mv,
        p.flags,
        rssi,
        snr
    )
}

fn heartbeat_json(
    received_at: &str,
    last_packet_age_s: Option<u64>,
    packets_since_last: u64,
    last_rssi: Option<i32>,
    last_snr: Option<i32>,
    uptime_s: u64,
) -> String {
    let age = json_opt(last_packet_age_s.map(|v| v as i64));
    let rssi = json_opt(last_rssi.map(|v| v as i64));
    let snr = json_opt(last_snr.map(|v| v as i64));
    format!(
        "{{\"received_at\":\"{}\",\"last_packet_age_s\":{},\"packets_since_last\":{},\"last_rssi\":{},\"last_snr\":{},\"uptime_s\":{}}}",
        received_at, age, packets_since_last, rssi, snr, uptime_s
    )
}

fn json_opt(v: Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "null".to_string())
}

fn utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y, mo, d, h, m, s
    )
}

/// Howard Hinnant's civil-from-days: days since 1970-01-01 -> (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn ntp_synchronised() -> Option<String> {
    let out = Command::new("timedatectl")
        .args(["show", "-p", "NTPSynchronized", "--value"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ensure_dir(path: &str, mode: u32) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.flush()?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

fn read_lines(path: &Path) -> std::io::Result<Vec<String>> {
    let data = match fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(data
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect())
}

fn rewrite_spool(path: &Path, remaining: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(remaining.as_bytes())?;
        if !remaining.is_empty() {
            f.write_all(b"\n")?;
        }
        f.flush()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}
