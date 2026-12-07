//! Privacy redaction for locations (port of `privacyUtil.ts`).

use crate::js;

/// `formatCoordinate`: `"41.XXXX"` by default, 4 decimals with privacy off.
pub fn format_coordinate(coord: f64, privacy_off: bool) -> String {
    if privacy_off {
        js::to_fixed(coord, 4)
    } else {
        format!("{}.XXXX", js::number_to_string(js::round(coord)))
    }
}

fn find_ipv4(s: &str) -> Option<(usize, usize)> {
    // Equivalent of /(\d+\.\d+\.\d+\.\d+)/: leftmost match, greedy digit runs.
    let b = s.as_bytes();
    for start in 0..b.len() {
        if !b[start].is_ascii_digit() {
            continue;
        }
        let mut i = start;
        let mut ok = true;
        for group in 0..4 {
            let run = b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            if run == 0 {
                ok = false;
                break;
            }
            i += run;
            if group < 3 {
                if b.get(i) != Some(&b'.') {
                    ok = false;
                    break;
                }
                i += 1;
            }
        }
        if ok {
            return Some((start, i));
        }
    }
    None
}

/// `formatSource`: redacts the first three octets of an IPv4 address in e.g. `"geoip (1.2.3.4)"`.
pub fn format_source(source: &str, privacy_off: bool) -> String {
    if privacy_off || !source.contains('(') {
        return source.to_string();
    }
    match find_ipv4(source) {
        Some((start, end)) => {
            let ip = &source[start..end];
            let last = ip.rsplit('.').next().unwrap_or("");
            // String.replace with a string pattern replaces the first occurrence.
            source.replacen(ip, &format!("XXX.XXX.XXX.{last}"), 1)
        }
        None => source.to_string(),
    }
}

/// `formatLocation`: `"41.XXXX°, -74.XXXX° (manual)"`.
pub fn format_location(lat: f64, lon: f64, source: &str, privacy_off: bool) -> String {
    format!(
        "{}°, {}° ({})",
        format_coordinate(lat, privacy_off),
        format_coordinate(lon, privacy_off),
        format_source(source, privacy_off)
    )
}
