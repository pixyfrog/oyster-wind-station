// Cloud forwarder: spool every decoded v2 packet, drain it to the dashboard
// Worker, and post a periodic receiver heartbeat.
//
// Design notes:
// - The spool is a plain file, so a restart (including one mid-drain) simply
//   re-reads it. The emitter's redundant second copy is dropped here, before it
//   is spooled, so the archive receives one row per window; posting is idempotent
//   on (node_id, received_ts, seq), which a retry survives and which a restarted
//   emitter — whose `seq` resets — still lands past, since its `received_ts` is new.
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
    // The previous spooled packet's sequence and when it arrived, so the
    // emitter's redundant second copy can be dropped here (see `is_redundant`).
    last_seq: Option<u16>,
    last_seq_at: Option<Instant>,
    // When the last serial "alive" line arrived. Only the serial path produces
    // these, so it is None in radio mode. It separates "the serial link is dead"
    // from "the radio hears nothing" in the heartbeat.
    last_alive_at: Option<Instant>,
}

pub struct Cloud {
    spool_path: PathBuf,
    auth_header_path: PathBuf,
    body_path: PathBuf,
    response_path: PathBuf,
    started: Instant,
    calib_tag: String,
    k_override: u32,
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
    pub fn start_from_env(k_override: u32) -> Option<Arc<Cloud>> {
        let token = match std::env::var("INGEST_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t,
            _ => {
                println!("CLOUD: INGEST_TOKEN is not set - cloud forwarding disabled");
                return None;
            }
        };

        // Which K produced the wind speeds in these rows. It rides in every
        // spooled row because `wind_avg` arrives already scaled by the emitter,
        // so once K changes the archive holds two scales and nothing else records
        // it. Derived from the K actually applied (K_OVERRIDE): k55 by default,
        // k66 when overridden — never set it by hand.
        let calib_tag = format!("k{}", k_override);
        println!("CLOUD: calib_tag = {}", calib_tag);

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
            calib_tag,
            k_override,
            file_lock: Mutex::new(()),
            http_lock: Mutex::new(()),
            stats: Mutex::new(Stats {
                last_packet_at: None,
                last_rssi: None,
                last_snr: None,
                packets_since_last: 0,
                last_seq: None,
                last_seq_at: None,
                last_alive_at: None,
            }),
        }))
    }

    /// Append one decoded packet to the spool and update the heartbeat stats.
    pub fn enqueue(&self, p: &WindPacketV2, rssi: i32, snr: i32) {
        let now = Instant::now();

        // Drop the emitter's redundant second copy before it reaches the archive.
        // The two copies arrive ~1 s apart with the same `seq`; a genuine next
        // window is 600 s away, so a repeat inside the guard is the copy and never
        // a restarted emitter (which resets `seq`). The copy is still logged, so
        // per-copy link visibility lives on the receiver instead of in history.
        {
            let s = self.stats.lock().unwrap();
            if is_redundant(s.last_seq, s.last_seq_at, p.sequence, now) {
                println!(
                    "CLOUD: seq {} is the redundant copy (rssi {} snr {}), not spooled",
                    p.sequence, rssi, snr
                );
                return;
            }
        }

        let received_at = utc_now_iso8601();
        let received_ts = utc_now_epoch();
        let line = row_json(p, rssi, snr, &received_at, received_ts, &self.calib_tag, self.k_override);

        {
            let _guard = self.file_lock.lock().unwrap();
            if let Err(e) = append_line(&self.spool_path, &line) {
                println!("CLOUD: spool append failed: {}", e);
                return;
            }
        }

        // Only record the seq once the row is safely spooled, so a failed append
        // does not make the following copy look redundant.
        let mut s = self.stats.lock().unwrap();
        s.last_seq = Some(p.sequence);
        s.last_seq_at = Some(now);
        s.last_packet_at = Some(now);
        s.last_rssi = Some(rssi);
        s.last_snr = Some(snr);
        s.packets_since_last += 1;
    }

    /// Record that the serial "alive" line arrived, so the heartbeat can tell a
    /// dead serial link from a silent transmitter. Radio mode never calls this,
    /// so `link_age_s` stays null there.
    pub fn mark_alive(&self) {
        let mut s = self.stats.lock().unwrap();
        s.last_alive_at = Some(Instant::now());
    }
}

const REDUNDANT_WINDOW: Duration = Duration::from_secs(60);

// True when this packet is the emitter's redundant second copy: the same `seq`
// as the previous spooled packet, arriving within the guard. A genuine next
// window is 600 s away, so a restarted emitter — which resets `seq`, possibly
// even to the previous value — can never land inside the guard, and its first
// window is always spooled.
fn is_redundant(prev_seq: Option<u16>, prev_at: Option<Instant>, seq: u16, now: Instant) -> bool {
    match (prev_seq, prev_at) {
        (Some(prev), Some(at)) => {
            prev == seq && now.saturating_duration_since(at) < REDUNDANT_WINDOW
        }
        _ => false,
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
                if r.accepted < take as i64 {
                    println!(
                        "CLOUD: WARNING posted {} row(s) but only {} accepted - {} not archived (check the Worker and the readings schema)",
                        take,
                        r.accepted,
                        take as i64 - r.accepted
                    );
                } else {
                    println!("CLOUD: posted {} row(s), accepted={}", take, r.accepted);
                }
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
        let (age, rssi, snr, sent, link_age) = {
            let s = self.stats.lock().unwrap();
            (
                s.last_packet_at.map(|t| t.elapsed().as_secs()),
                s.last_rssi,
                s.last_snr,
                s.packets_since_last,
                s.last_alive_at.map(|t| t.elapsed().as_secs()),
            )
        };
        let uptime = self.started.elapsed().as_secs();
        let body = heartbeat_json(&received_at, age, sent, rssi, snr, link_age, uptime);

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

fn row_json(
    p: &WindPacketV2,
    rssi: i32,
    snr: i32,
    received_at: &str,
    received_ts: i64,
    calib_tag: &str,
    k_override: u32,
) -> String {
    // The scaled values are what the archive treats as the wind; the raw values
    // are exactly what the wire carried (the emitter's K), kept beside them so a
    // later recalibration can be exact. The QC flag reads the measured signature,
    // before any rescaling.
    let avg = crate::packet::scale_tenths(p.wind_avg, k_override);
    let gust = crate::packet::scale_tenths(p.wind_gust, k_override);
    let lull = crate::packet::scale_tenths(p.wind_lull, k_override);
    let qc_gust_suspect = crate::packet::gust_suspect(p.wind_avg, p.wind_gust, p.wind_lull);
    format!(
        "{{\"node_id\":{},\"seq\":{},\"received_ts\":{},\"received_at\":\"{}\",\"calib_tag\":\"{}\",\"window_s\":{},\"n_sub\":{},\"wind_avg\":{},\"wind_gust\":{},\"wind_lull\":{},\"wind_avg_raw\":{},\"wind_gust_raw\":{},\"wind_lull_raw\":{},\"qc_gust_suspect\":{},\"batt_mv\":{},\"flags\":{},\"rssi\":{},\"snr\":{}}}",
        p.node_id,
        p.sequence,
        received_ts,
        received_at,
        calib_tag,
        p.window_s,
        p.n_sub,
        avg,
        gust,
        lull,
        p.wind_avg,
        p.wind_gust,
        p.wind_lull,
        qc_gust_suspect,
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
    link_age_s: Option<u64>,
    uptime_s: u64,
) -> String {
    let age = json_opt(last_packet_age_s.map(|v| v as i64));
    let rssi = json_opt(last_rssi.map(|v| v as i64));
    let snr = json_opt(last_snr.map(|v| v as i64));
    let link = json_opt(link_age_s.map(|v| v as i64));
    format!(
        "{{\"received_at\":\"{}\",\"last_packet_age_s\":{},\"packets_since_last\":{},\"last_rssi\":{},\"last_snr\":{},\"link_age_s\":{},\"uptime_s\":{}}}",
        received_at, age, packets_since_last, rssi, snr, link, uptime_s
    )
}

fn json_opt(v: Option<i64>) -> String {
    v.map(|n| n.to_string()).unwrap_or_else(|| "null".to_string())
}

fn utc_now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
}

fn utc_now_iso8601() -> String {
    let secs = utc_now_epoch();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redundant_only_for_same_seq_within_the_guard() {
        let t0 = Instant::now();
        // The first packet of a run: nothing to compare against.
        assert!(!is_redundant(None, None, 7, t0));
        // The emitter's second copy: same seq, one second later.
        assert!(is_redundant(
            Some(7),
            Some(t0),
            7,
            t0 + Duration::from_secs(1)
        ));
        // A genuine next window: a different seq.
        assert!(!is_redundant(
            Some(7),
            Some(t0),
            8,
            t0 + Duration::from_secs(1)
        ));
        // A restart resets seq: seq 0 after seq 0, but days later, so it lands.
        assert!(!is_redundant(
            Some(0),
            Some(t0),
            0,
            t0 + Duration::from_secs(86_400)
        ));
        // Same seq beyond the guard is a new run, not a copy.
        assert!(!is_redundant(
            Some(7),
            Some(t0),
            7,
            t0 + Duration::from_secs(120)
        ));
    }
}
