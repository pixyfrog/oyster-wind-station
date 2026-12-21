// ---- wind quality control (QC) ----
//
// The anemometer's pulse line chatters when the rotor stalls near the sensor's
// switching point, only in very light wind. The chatter is counted as pulses, so
// it inflates the gust (many times the average) and the average slightly, while
// the lull sits at or near zero and `no_pulse` stays clear. Flag only: never
// correct a measured value and never invent a derived one.

/// A lull below this is "dead calm" for the chatter signature, in m/s.
/// 0.5 m/s is 0.97 kn, so it matches "lull below 1 knot".
pub const LULL_MAX: f32 = 0.5;

/// A gust above this multiple of the average is suspect.
pub const GUST_FACTOR_MAX: f32 = 4.0;

/// True when a window matches the gust-chatter signature: the lull is below
/// `LULL_MAX` and the gust exceeds `GUST_FACTOR_MAX` times the average. Values
/// are the wire's tenths of m/s, compared on that scale so no rounding is added.
/// At a zero average the ratio is undefined, so a non-zero gust is flagged
/// instead (a genuine calm window has a zero gust and stays clear).
pub fn gust_suspect(wind_avg: u16, wind_gust: u16, wind_lull: u16) -> bool {
    let avg = wind_avg as f32;
    let gust = wind_gust as f32;
    let lull = wind_lull as f32;
    if avg == 0.0 {
        return gust > 0.0;
    }
    lull < LULL_MAX * 10.0 && gust > GUST_FACTOR_MAX * avg
}

// ---- calibration override (K) ----

/// The emitter's pulse constant: tenths of a centimetre of wind run per pulse.
/// MUST match `K_TENTHS_CM_PER_PULSE` in the emitter firmware
/// (`oyster-pico-tx/src/main.rs`), currently 55. The receiver rescales the wire
/// values by `K_OVERRIDE / EMITTER_K`, so the default (K_OVERRIDE = 55) is a
/// no-op and the archive keeps a known scale in `calib_tag`.
pub const EMITTER_K: u32 = 55;

/// Rescale a wire value — tenths of m/s as the emitter's K produced them — to a
/// different K. Integer arithmetic on the tenths the wire carries: multiply
/// before dividing, so the ratio survives without an early truncation.
pub fn scale_tenths(raw: u16, k_override: u32) -> u16 {
    ((raw as u32 * k_override) / EMITTER_K) as u16
}

pub fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0;
    for byte in data {
       crc = crc.wrapping_add(*byte) 
    }
    crc
}

// ---- packet v2 18 bytes ---

pub const MAGIC: u8 = 0xAA;
pub const VERSION_V2: u8 = 0x02;

#[derive(Debug)]
pub struct WindPacketV2 {
    pub node_id: u8,
    pub wind_avg: u16,
    pub wind_gust: u16,
    pub wind_lull: u16,
    pub battery_mv: u16,
    pub sequence: u16,
    pub window_s: u16,
    pub n_sub: u8,
    pub flags: u8,
}

pub fn decode_v2(buf: &[u8]) -> Option<WindPacketV2> {
    if buf.len() != 18 {
        return None;
    }
    if buf[0] != MAGIC {
        return None;
    }
    if buf[1] != VERSION_V2 {
        return None;
    }
    if crc8(&buf[0..17]) != buf[17] {
        return None;
    }
    Some(WindPacketV2 {
        node_id: buf[2],
        wind_avg: ((buf[4] as u16) << 8) | (buf[5] as u16),
        wind_gust: ((buf[6] as u16) << 8) | (buf[7] as u16),
        wind_lull: ((buf[8] as u16) << 8) | (buf[9] as u16),
        battery_mv: ((buf[10] as u16) << 8) | (buf[11] as u16),
        sequence: ((buf[12] as u16) << 8) | (buf[13] as u16),
        window_s: ((buf[14] as u16) << 8) | (buf[15] as u16),
        n_sub: buf[16],
        flags: buf[3],
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_v1_length_frame() {
        let mut buf = [0u8; 9];
        buf[0] = MAGIC;
        buf[1] = VERSION_V2;
        assert!(decode_v2(&buf).is_none());
    }

    #[test]
    fn decode_v2_reads_the_fields() {
        let mut buf = [0u8; 18];
        buf[0] = 0xAA;
        buf[1] = 0x02;
        buf[2] = 1;
        buf[3] = 0x05;                   // flags: sensor_ok + window_truncated
        buf[4] = 0x01; buf[5] = 0x90;    // avg   400  = 40.0 m/s
        buf[6] = 0x02; buf[7] = 0x58;    // gust  600
        buf[8] = 0x00; buf[9] = 0x64;    // lull  100
        buf[10] = 0x0E; buf[11] = 0x74;  // batt  3700 mV
        buf[12] = 0x00; buf[13] = 0x2A;  // seq   42
        buf[14] = 0x02; buf[15] = 0x58;  // window_s 600
        buf[16] = 200;                   // n_sub
        buf[17] = crc8(&buf[0..17]);

        let p = decode_v2(&buf).expect("valid v2 packet must decode");
        assert_eq!(p.wind_avg, 400);
        assert_eq!(p.wind_gust, 600);
        assert_eq!(p.wind_lull, 100);
        assert_eq!(p.battery_mv, 3700);
        assert_eq!(p.sequence, 42);
        assert_eq!(p.window_s, 600);
        assert_eq!(p.n_sub, 200);
        assert_eq!(p.flags, 0x05);
    }

    #[test]
    fn gust_suspect_matches_the_chatter_signature() {
        // The three archive examples: lull 0.0, gust many times the average.
        assert!(gust_suspect(10, 124, 0)); // seq 18:  avg 1.0, gust 12.4, lull 0.0
        assert!(gust_suspect(13, 141, 0)); // seq 181: avg 1.3, gust 14.1, lull 0.0
        assert!(gust_suspect(11, 108, 0)); // seq 187: avg 1.1, gust 10.8, lull 0.0
        // A genuine calm window (seq 15: 0 / 0 / 0) must stay clear.
        assert!(!gust_suspect(0, 0, 0));
        // Zero average with a non-zero gust is flagged: the ratio is undefined.
        assert!(gust_suspect(0, 16, 0));
        // A big gust in real wind: the lull is above LULL_MAX, so not flagged.
        assert!(!gust_suspect(20, 100, 6));
        // The bound is strict: exactly GUST_FACTOR_MAX is not "greater than".
        assert!(!gust_suspect(10, 40, 0));
        assert!(gust_suspect(10, 41, 0));
    }

    #[test]
    fn gust_suspect_needs_both_conditions() {
        // Strong factor but a lull at/above LULL_MAX: real gusty wind, kept.
        assert!(!gust_suspect(10, 90, 5));
        // Dead calm lull but no gust: a real lull, kept.
        assert!(!gust_suspect(30, 60, 0));
    }

    #[test]
    fn scale_tenths_is_identity_at_the_emitter_k_and_scales_otherwise() {
        // Default: K_OVERRIDE == EMITTER_K, so every value is unchanged.
        assert_eq!(scale_tenths(10, EMITTER_K), 10);
        assert_eq!(scale_tenths(65535, EMITTER_K), 65535);
        // 0.1 m/s scale: 10 * 66 / 55 = 12 exactly.
        assert_eq!(scale_tenths(10, 66), 12);
        // 10 * 77 / 55 = 14 exactly, and zero stays zero.
        assert_eq!(scale_tenths(10, 77), 14);
        assert_eq!(scale_tenths(0, 66), 0);
        // 13 * 66 / 55 = 15.6 -> 15: integer division truncates, no rounding up.
        assert_eq!(scale_tenths(13, 66), 15);
    }
}
