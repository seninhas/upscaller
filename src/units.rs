//! Numbers as people read them: sizes, durations, frame rates, channel layouts.

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[unit]) }
}

pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// `24000/1001` → 23.976.
pub fn rate(text: &str) -> f64 {
    match text.split_once('/') {
        Some((n, d)) => match (n.trim().parse::<f64>(), d.trim().parse::<f64>()) {
            (Ok(n), Ok(d)) if d != 0.0 => n / d,
            _ => 0.0,
        },
        None => text.trim().parse().unwrap_or(0.0),
    }
}

pub fn fps(v: f64) -> String {
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub fn channels(n: u32) -> String {
    match n {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} ch"),
    }
}

pub fn bitrate(bits_per_second: u64) -> String {
    if bits_per_second >= 1_000_000 {
        format!("{:.1} Mb/s", bits_per_second as f64 / 1e6)
    } else {
        format!("{} kb/s", bits_per_second / 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_numbers() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(4_300_000_000), "4.3 GB");
        assert_eq!(duration(3725.4), "1:02:05");
        assert_eq!(duration(65.0), "1:05");
        assert_eq!(fps(rate("24000/1001")), "23.976");
        assert_eq!(fps(rate("25/1")), "25");
        assert_eq!(rate("0/0"), 0.0);
        assert_eq!(channels(6), "5.1");
        assert_eq!(bitrate(12_345_678), "12.3 Mb/s");
    }
}
