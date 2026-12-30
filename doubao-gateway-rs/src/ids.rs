use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn rfc3339_from_unix(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", year, m, d, hour, minute, second)
}

pub fn new_message_id() -> String {
    format!("msg_{}", new_uuid().replace('-', ""))
}

pub fn new_uuid() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let mut h1 = std::collections::hash_map::DefaultHasher::new();
    (nanos, pid, n).hash(&mut h1);
    let a = h1.finish();
    let mut h2 = std::collections::hash_map::DefaultHasher::new();
    (a, n.wrapping_mul(0x9E3779B97F4A7C15), nanos.swap_bytes()).hash(&mut h2);
    let b = h2.finish();
    let p1 = (a >> 32) as u32;
    let p2 = ((a >> 16) & 0xFFFF) as u16;
    let p3 = ((a & 0x0FFF) as u16) | 0x4000;
    let hi = ((b >> 56) as u8 & 0x3F) | 0x80;
    let lo = (b >> 48) as u8;
    let node = b & 0x0000_FFFF_FFFF_FFFFu64;
    format!("{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:012x}", p1, p2, p3, hi, lo, node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn uuids_unique_and_v4_shape() {
        let mut set = HashSet::new();
        for _ in 0..2000 {
            let id = new_uuid();
            assert_eq!(id.len(), 36);
            let parts: Vec<&str> = id.split('-').collect();
            assert_eq!(parts[2].len(), 4);
            assert!(parts[2].starts_with('4'));
            assert!(matches!(parts[3].chars().next(), Some('8') | Some('9') | Some('a') | Some('b')));
            assert!(set.insert(id));
        }
    }

    #[test]
    fn rfc3339_formats_known_epochs() {
        assert_eq!(rfc3339_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_from_unix(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
