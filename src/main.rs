mod cloud;
mod packet;
mod rfm95w;


use axum::{routing::get, Router, extract::State};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Radio watchdog timings (see start_radio_rx_task). The SX127x can stop
// receiving silently, so the receiver re-arms itself rather than needing a
// manual restart. The mode check is frequent enough to catch a chip that has
// left RX; the no-packet backstop is the fallback, tolerating a couple of
// missed ~600 s windows before acting.
const MODE_CHECK_EVERY: Duration = Duration::from_secs(30);
const NO_PACKET_REARM: Duration = Duration::from_secs(1500);

#[derive(Clone)]
struct AppState {
    packet: Arc<Mutex<Option<packet::WindPacketV2>>>,
}

#[tokio::main]
async fn main() {
    // Which input path to use, chosen at startup from the environment so a
    // change in the field is a file edit and a restart, not a rebuild on a slow
    // Pi. RX_SOURCE is "radio" (default) or "serial"; RX_SERIAL is the device.
    let source = std::env::var("RX_SOURCE").unwrap_or_else(|_| "radio".to_string());
    let source = source.trim().to_lowercase();

    let state = AppState {
        packet: Arc::new(Mutex::new(None)),
    };

    // K_OVERRIDE rescales the emitter's wire speeds without reflashing it. It
    // defaults to the emitter's own K, so the default is a no-op; a non-zero
    // override divides out the emitter's K first (see packet::scale_tenths).
    // Logged at startup so the effective value is visible without reading the file.
    let k_override: u32 = std::env::var("K_OVERRIDE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|k| *k > 0)
        .unwrap_or(packet::EMITTER_K);
    println!(
        "K_OVERRIDE = {} (emitter K = {}), scale = {}/{}, calib_tag = k{}",
        k_override,
        packet::EMITTER_K,
        k_override,
        packet::EMITTER_K,
        k_override
    );

    let cloud = cloud::Cloud::start_from_env(k_override);
    if let Some(c) = &cloud {
        cloud::spawn_forwarders(c.clone());
    }

    let state_for_rx = state.clone();
    let cloud_for_rx = cloud.clone();
    if source == "serial" {
        // Serial fallback: the SPI radio is never opened, so a Pi without
        // /dev/spidev1.0 still runs and reads the port.
        // The durable form: /dev/ttyACMx can renumber across reboots and replugs,
        // but /dev/serial/by-id/... is stable for this T-Beam's USB-serial bridge.
        let dev = std::env::var("RX_SERIAL").unwrap_or_else(|_| {
            "/dev/serial/by-id/usb-1a86_USB_Single_Serial_5C49133995-if00".to_string()
        });
        let dev = dev.trim().to_string();
        println!("RX source: serial on {}", dev);
        std::thread::spawn(move || start_serial_rx_task(state_for_rx, cloud_for_rx, dev));
    } else {
        println!("RX source: radio (SPI)");
        match rfm95w::get_version() {
            Ok(v) => println!("Radio version: 0x{:2X}", v),
            Err(e) => println!("Radio error: {:?}", e),
        }
        std::thread::spawn(move || start_radio_rx_task(state_for_rx, cloud_for_rx));
    }

    let app = Router::new()
        .route("/", get(handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    println!("Server on http://192.168.18.80:3000");

    axum::serve(listener, app).await.unwrap();
}

fn start_radio_rx_task(state: AppState, cloud: Option<Arc<cloud::Cloud>>) {
    match rfm95w::Radio::new_receiver() {
        Ok(mut radio) => {
            println!("Radio RX task started");

            // Watchdog state. The RFM95W can stop receiving silently — most often
            // it has left RX (a supply glitch resets it to SLEEP) yet still answers
            // SPI, so nothing reaches the logs and the process keeps heartbeating
            // while the station looks online but deaf. Two checks recover it:
            // confirm RX-continuous mode every MODE_CHECK_EVERY, and re-arm as a
            // backstop if no packet arrives for NO_PACKET_REARM. RESET is tied to
            // 3.3 V on this rig, so recovery is a soft SPI re-init.
            let mut last_packet = Instant::now();
            let mut last_mode_check = Instant::now();

            loop {
                if last_mode_check.elapsed() >= MODE_CHECK_EVERY {
                    last_mode_check = Instant::now();
                    match radio.is_rx_continuous() {
                        Ok(true) => {}
                        Ok(false) => {
                            println!(
                                "Radio watchdog: not in RX-continuous mode — re-arming"
                            );
                            match radio.rearm() {
                                Ok(()) => last_packet = Instant::now(),
                                Err(e) => println!("Radio re-arm failed: {:?}", e),
                            }
                        }
                        Err(e) => println!("Radio watchdog: OP_MODE read error: {:?}", e),
                    }
                }
                if last_packet.elapsed() >= NO_PACKET_REARM {
                    println!(
                        "Radio watchdog: no packet for {} s — re-arming",
                        last_packet.elapsed().as_secs()
                    );
                    match radio.rearm() {
                        Ok(()) => last_packet = Instant::now(),
                        Err(e) => println!("Radio re-arm failed: {:?}", e),
                    }
                }

                match radio.poll_receive(Duration::from_millis(1000)) {
                    Ok(Some(bytes)) => {
                        last_packet = Instant::now();
                        println!("RX {} bytes: {:02X?}", bytes.len(), bytes);

                        match bytes.len() {
                            9 => println!(
                                "9-byte frame — v1 emitter, dropped ({} bytes)",
                                bytes.len()
                            ),
                            18 => match packet::decode_v2(&bytes) {
                                Some(p) => {
                                    println!(
                                        "DECODED v2 avg = {:.1}, gust = {:.1}, lull = {:.1}",
                                        (p.wind_avg as f32) / 10.0,
                                        (p.wind_gust as f32) / 10.0,
                                        (p.wind_lull as f32) / 10.0
                                    );
                                    // Read the per-packet metrics now: these
                                    // registers hold the last packet's values.
                                    let rssi = radio.read_pkt_rssi().unwrap_or_else(|e| {
                                        println!("RSSI read error: {:?}", e);
                                        0
                                    });
                                    let snr = radio.read_pkt_snr().unwrap_or_else(|e| {
                                        println!("SNR read error: {:?}", e);
                                        0
                                    });
                                    if let Some(c) = &cloud {
                                        c.enqueue(&p, rssi, snr);
                                    }
                                    let mut shared = state.packet.lock().unwrap();
                                    *shared = Some(p);
                                }
                                None => println!("v2 rejected by magic/version/crc"),
                            },
                            n => println!("Unexpected length: {}", n),
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        println!("Radio RX error: {:?}", e);
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        }
        Err(e) => println!("Radio init error: {:?}", e),
    }
}   



// ---- serial fallback path ----
// The T-Beam streams two kinds of line over USB serial, mixed with its own boot
// messages, dump markers and CSV log lines. Only TEL and ALIVE lines matter; the
// rest are skipped rather than treated as errors.

fn start_serial_rx_task(state: AppState, cloud: Option<Arc<cloud::Cloud>>, dev: String) {
    // Open the device as a plain file. O_NOCTTY keeps it from becoming the
    // service's controlling terminal. The port is put into 115200 raw by the
    // systemd unit's ExecStartPre `stty` (see deploy/oyster-rx.service).
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0o400) // O_NOCTTY
        .open(&dev)
    {
        Ok(f) => f,
        Err(e) => {
            println!("Serial open error ({}): {}", dev, e);
            return;
        }
    };
    println!("Serial RX task started on {}", dev);

    let reader = BufReader::new(file);
    for line in reader.lines() {
        match line {
            Ok(l) => handle_serial_line(&l, &state, cloud.as_ref()),
            Err(e) => {
                println!("Serial read error: {}", e);
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    println!("Serial RX task ended (port closed)");
}

fn handle_serial_line(raw: &str, state: &AppState, cloud: Option<&Arc<cloud::Cloud>>) {
    let line = raw.trim_end(); // strip \r and trailing spaces
    if line.starts_with("TEL,") {
        match parse_telemetry(line) {
            Some((p, rssi, snr)) => {
                println!(
                    "TEL seq {}: avg {:.1}, gust {:.1}, lull {:.1}, rssi {} snr {}",
                    p.sequence,
                    p.wind_avg as f32 / 10.0,
                    p.wind_gust as f32 / 10.0,
                    p.wind_lull as f32 / 10.0,
                    rssi,
                    snr
                );
                if let Some(c) = cloud {
                    c.enqueue(&p, rssi, snr);
                }
                let mut shared = state.packet.lock().unwrap();
                *shared = Some(p);
            }
            None => println!("TEL line ignored (unparseable): {}", line),
        }
    } else if line.starts_with("ALIVE,") {
        // The link is up. Only this separates "serial link dead" from "radio
        // hears nothing" in the heartbeat.
        if let Some(c) = cloud {
            c.mark_alive();
        }
    }
    // Anything else (boot banner, dump markers, CSV log lines) is ignored.
}

// TEL,node,seq,avg10,gust10,lull10,window_s,n_sub,flags,batt_mv,rssi,snr,utc,lat,lon,sats
// Wind values are tenths of m/s, exactly the row's units. The trailing GPS
// fields are ignored: the row has no GPS columns. A missing field makes the line
// fail to parse and be skipped, rather than becoming a row of invented zeros.
fn parse_telemetry(line: &str) -> Option<(packet::WindPacketV2, i32, i32)> {
    let mut it = line.split(',');
    if it.next() != Some("TEL") {
        return None;
    }
    let node_id = it.next()?.parse::<u8>().ok()?;
    let sequence = it.next()?.parse::<u16>().ok()?;
    let wind_avg = it.next()?.parse::<u16>().ok()?;
    let wind_gust = it.next()?.parse::<u16>().ok()?;
    let wind_lull = it.next()?.parse::<u16>().ok()?;
    let window_s = it.next()?.parse::<u16>().ok()?;
    let n_sub = it.next()?.parse::<u8>().ok()?;
    let flags = it.next()?.parse::<u8>().ok()?;
    let battery_mv = it.next()?.parse::<u16>().ok()?;
    let rssi = it.next()?.parse::<f32>().ok()? as i32;
    let snr = it.next()?.parse::<f32>().ok()? as i32;
    Some((
        packet::WindPacketV2 {
            node_id,
            wind_avg,
            wind_gust,
            wind_lull,
            battery_mv,
            sequence,
            window_s,
            n_sub,
            flags,
        },
        rssi,
        snr,
    ))
}

async fn handler(State(state): State<AppState>) -> String {
    let packet = state.packet.lock().unwrap();
    match *packet {
        Some(ref p) => {
            let qc_gust_suspect =
                packet::gust_suspect(p.wind_avg, p.wind_gust, p.wind_lull);
            format!(
            "Node: {}, Wind: {:.1} m/s ({:.1} kn) — gust {:.1}, lull {:.1}, window {} s / {} samples, Battery: {} mV, Seq: {}, qc_gust_suspect={}, Flags: sensor_ok={}, batt_low={}, window_truncated={}",
            p.node_id,
            (p.wind_avg as f32) / 10.0,
            (p.wind_avg as f32) / 10.0 * 1.94384,
            (p.wind_gust as f32) / 10.0,
            (p.wind_lull as f32) / 10.0,
            p.window_s,
            p.n_sub,
            p.battery_mv,
            p.sequence,
            qc_gust_suspect,
            p.flags & 0x01 != 0,
            p.flags & 0x02 != 0,
            p.flags & 0x04 != 0,
        )
        }
        None => "Station Starting up".to_string(),
    }
}
