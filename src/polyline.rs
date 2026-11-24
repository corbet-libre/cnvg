//! Google encoded polyline codec (precision 5), used to merge Google's per-instruction steps into legs.

/// Decodes an encoded polyline into `(lat, lon)` pairs in degrees.
pub fn decode(s: &str) -> Vec<(f64, f64)> {
    let b = s.as_bytes();
    let (mut i, mut lat, mut lon) = (0usize, 0i64, 0i64);
    let mut out = Vec::new();
    while i < b.len() {
        let mut vals = [0i64; 2];
        for v in vals.iter_mut() {
            let (mut shift, mut acc) = (0u32, 0i64);
            loop {
                let Some(&c) = b.get(i) else { return out };
                i += 1;
                let c = i64::from(c) - 63;
                acc |= (c & 0x1f) << shift;
                shift += 5;
                if c < 0x20 {
                    break;
                }
            }
            *v = if acc & 1 == 1 { !(acc >> 1) } else { acc >> 1 };
        }
        lat += vals[0];
        lon += vals[1];
        out.push((lat as f64 / 1e5, lon as f64 / 1e5));
    }
    out
}

/// Encodes `(lat, lon)` pairs in degrees as an encoded polyline.
pub fn encode(points: &[(f64, f64)]) -> String {
    let mut out = String::new();
    let (mut plat, mut plon) = (0i64, 0i64);
    for &(la, lo) in points {
        let (lat, lon) = ((la * 1e5).round() as i64, (lo * 1e5).round() as i64);
        for d in [lat - plat, lon - plon] {
            let mut v = if d < 0 { !(d << 1) } else { d << 1 };
            while v >= 0x20 {
                out.push((((v & 0x1f) | 0x20) as u8 + 63) as char);
                v >>= 5;
            }
            out.push((v as u8 + 63) as char);
        }
        plat = lat;
        plon = lon;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector() {
        // The reference example from Google's polyline documentation.
        let pts = decode("_p~iF~ps|U_ulLnnqC_mqNvxq`@");
        assert_eq!(
            pts,
            vec![(38.5, -120.2), (40.7, -120.95), (43.252, -126.453)]
        );
        assert_eq!(encode(&pts), "_p~iF~ps|U_ulLnnqC_mqNvxq`@");
    }

    #[test]
    fn truncated_input_does_not_panic() {
        assert!(decode("_p~iF~ps|U_ul").len() <= 2);
        assert!(decode("").is_empty());
    }
}
