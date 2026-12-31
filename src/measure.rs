//! Reading and writing real-world lengths for the Measure tool.
//! Imperial lengths are kept in inches, metric in millimetres.

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Units {
    Imperial, // value in inches
    Metric,   // value in millimetres
}

/// A drawing scale: how many real units one image pixel is.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Scale {
    pub units: Units,
    pub per_px: f64,
}

/// Parse what someone types for a length: 20' 6", 20'-6 1/2", 20.5', 246", 20 ft 6 in,
/// 6", 20 (bare numbers are feet), 5 m, 5.25m, 500 mm, 45 cm.
pub fn parse(input: &str) -> Option<(f64, Units)> {
    let s = input.trim().to_lowercase().replace(['\u{2019}', '\u{2032}'], "'").replace(['\u{201D}', '\u{2033}'], "\"");
    if s.is_empty() {
        return None;
    }
    // Metric first.
    for (suffix, mm) in [("mm", 1.0), ("cm", 10.0), ("m", 1000.0)] {
        if let Some(num) = s.strip_suffix(suffix) {
            let v: f64 = num.trim().parse().ok()?;
            return (v > 0.0).then_some((v * mm, Units::Metric));
        }
    }
    // Imperial: normalize words to ' and ".
    let s = s
        .replace("feet", "'")
        .replace("foot", "'")
        .replace("ft", "'")
        .replace("inches", "\"")
        .replace("inch", "\"")
        .replace("in", "\"")
        .replace("''", "\"");
    if s.trim_start().starts_with('-') {
        return None; // negative
    }
    let (feet_part, inch_part) = match s.find('\'') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None if s.contains('"') => ("", s.as_str()),
        // "20-6" or "20-6 1/2" is shorthand for 20'-6".
        None => match s.split_once('-') {
            Some((f, i)) if !f.trim().is_empty() => (f, i),
            _ => (s.as_str(), ""), // bare number: feet
        },
    };
    let feet = if feet_part.trim().is_empty() { 0.0 } else { number(feet_part)? };
    let inch_str = inch_part.trim().trim_start_matches('-').trim().trim_end_matches('"').trim();
    let inches = if inch_str.is_empty() { 0.0 } else { number(inch_str)? };
    let total = feet * 12.0 + inches;
    (total > 0.0).then_some((total, Units::Imperial))
}

/// "6", "6.5", "1/2", "6 1/2" or "6-1/2".
fn number(s: &str) -> Option<f64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(|c: char| c == ' ' || c == '-').filter(|p| !p.is_empty()).collect();
    // Only "whole" or "whole fraction" (6 1/2). "20 6" is ambiguous, so refuse it.
    if parts.is_empty() || parts.len() > 2 || (parts.len() == 2 && !parts[1].contains('/')) {
        return None;
    }
    let mut total = 0.0;
    for p in parts {
        if let Some((a, b)) = p.split_once('/') {
            let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
            if b == 0.0 {
                return None;
            }
            total += a / b;
        } else {
            total += p.parse::<f64>().ok()?;
        }
    }
    Some(total)
}

/// Format a length the way it's written on drawings: 12'-6 1/4", 8 1/2", 3.25 m, 450 mm.
pub fn format(value: f64, units: Units) -> String {
    match units {
        Units::Imperial => {
            let q = (value * 4.0).round() as i64; // quarter inches
            let feet = q / 48;
            let rem = q % 48;
            let whole = rem / 4;
            let frac = match rem % 4 {
                1 => " 1/4",
                2 => " 1/2",
                3 => " 3/4",
                _ => "",
            };
            if feet > 0 {
                format!("{feet}'-{whole}{frac}\"")
            } else {
                format!("{whole}{frac}\"")
            }
        }
        Units::Metric => {
            let mm = value.round();
            if mm >= 1000.0 {
                format!("{:.2} m", value / 1000.0)
            } else {
                format!("{} mm", mm as i64)
            }
        }
    }
}

/// Label for a line `px` image pixels long.
pub fn label(px: f64, scale: Option<Scale>) -> String {
    match scale {
        Some(s) => format(px * s.per_px, s.units),
        None => format!("{} px", px.round() as i64),
    }
}

/// Area inside a polygon (shoelace formula), in square image pixels.
pub fn polygon_area(pts: &[(f32, f32)]) -> f64 {
    if pts.len() < 3 {
        return 0.0;
    }
    let mut twice = 0.0f64;
    for (i, a) in pts.iter().enumerate() {
        let b = pts[(i + 1) % pts.len()];
        twice += a.0 as f64 * b.1 as f64 - b.0 as f64 * a.1 as f64;
    }
    (twice / 2.0).abs()
}

/// Distance all the way round a polygon (closing edge included), in image pixels.
pub fn polygon_perimeter(pts: &[(f32, f32)]) -> f64 {
    if pts.len() < 2 {
        return 0.0;
    }
    (0..pts.len())
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
            ((b.0 - a.0) as f64).hypot((b.1 - a.1) as f64)
        })
        .sum()
}

/// 1,234,567 style.
fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        out.insert(0, '-');
    }
    out
}

/// Quantities the way a takeoff reads: 3.25, 48.5, 1,234.
fn quantity(v: f64) -> String {
    if v < 10.0 {
        format!("{v:.2}")
    } else if v < 100.0 {
        format!("{v:.1}")
    } else {
        grouped(v.round() as i64)
    }
}

/// Label for an area: "1,234 SF · 156 LF" (square feet and the perimeter in linear
/// feet), "12.35 m² · 14.2 m", or "12,345 px²" before a scale is set.
pub fn area_label(area_px: f64, perim_px: f64, scale: Option<Scale>) -> String {
    match scale {
        Some(s) => match s.units {
            Units::Imperial => {
                let sf = area_px * s.per_px * s.per_px / 144.0;
                let lf = perim_px * s.per_px / 12.0;
                format!("{} SF \u{00B7} {} LF", quantity(sf), quantity(lf))
            }
            Units::Metric => {
                let m2 = area_px * s.per_px * s.per_px / 1_000_000.0;
                let m = perim_px * s.per_px / 1000.0;
                format!("{} m\u{00B2} \u{00B7} {} m", quantity(m2), quantity(m))
            }
        },
        None => format!("{} px\u{00B2}", grouped(area_px.round() as i64)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inches(s: &str) -> f64 {
        match parse(s) {
            Some((v, Units::Imperial)) => v,
            other => panic!("{s:?} -> {other:?}"),
        }
    }
    #[test]
    fn imperial() {
        assert_eq!(inches("20'"), 240.0);
        assert_eq!(inches("20' 6\""), 246.0);
        assert_eq!(inches("20'-6\""), 246.0);
        assert_eq!(inches("20'6"), 246.0);
        assert_eq!(inches("12'-6 1/2\""), 150.5);
        assert_eq!(inches("6\""), 6.0);
        assert_eq!(inches("6 1/2\""), 6.5);
        assert_eq!(inches("20"), 240.0);
        assert_eq!(inches("20.5'"), 246.0);
        assert_eq!(inches("20 ft 6 in"), 246.0);
        assert_eq!(inches("3 feet"), 36.0);
        assert_eq!(inches("20\u{2019} 6\u{201D}"), 246.0);
        assert_eq!(inches("20-6"), 246.0);
        assert_eq!(inches("20-6 1/2"), 246.5);
        assert_eq!(inches("6'"), 72.0);
        assert_eq!(inches("1/2\""), 0.5);
    }
    #[test]
    fn metric() {
        assert_eq!(parse("5 m"), Some((5000.0, Units::Metric)));
        assert_eq!(parse("5.25m"), Some((5250.0, Units::Metric)));
        assert_eq!(parse("450 mm"), Some((450.0, Units::Metric)));
        assert_eq!(parse("45cm"), Some((450.0, Units::Metric)));
    }
    #[test]
    fn junk() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("abc"), None);
        assert_eq!(parse("0"), None);
        assert_eq!(parse("1/0\""), None);
        assert_eq!(parse("-5"), None);
        assert_eq!(parse("20 6"), None);
    }
    #[test]
    fn formatting() {
        assert_eq!(format(246.0, Units::Imperial), "20'-6\"");
        assert_eq!(format(150.26, Units::Imperial), "12'-6 1/4\"");
        assert_eq!(format(8.5, Units::Imperial), "8 1/2\"");
        assert_eq!(format(240.0, Units::Imperial), "20'-0\"");
        assert_eq!(format(3250.0, Units::Metric), "3.25 m");
        assert_eq!(format(450.4, Units::Metric), "450 mm");
        assert_eq!(format(999.6, Units::Metric), "1.00 m");
        assert_eq!(format(11.9, Units::Imperial), "1'-0\"");
        assert_eq!(label(100.0, None), "100 px");
        let s = Scale { units: Units::Imperial, per_px: 2.46 };
        assert_eq!(label(100.0, Some(s)), "20'-6\"");
    }

    #[test]
    fn polygon_area_and_perimeter() {
        let sq = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        assert_eq!(polygon_area(&sq), 100.0);
        assert_eq!(polygon_perimeter(&sq), 40.0);
        // Same square, drawn the other way round.
        let rev: Vec<_> = sq.iter().rev().copied().collect();
        assert_eq!(polygon_area(&rev), 100.0);
        // An L shape: 10x10 minus a 5x5 corner.
        let l = [(0.0, 0.0), (10.0, 0.0), (10.0, 5.0), (5.0, 5.0), (5.0, 10.0), (0.0, 10.0)];
        assert_eq!(polygon_area(&l), 75.0);
        assert_eq!(polygon_area(&sq[..2]), 0.0);
    }

    #[test]
    fn area_labels() {
        // 1 px = 1 inch: a 120 x 120 px room is 10' x 10' = 100 SF, 40 LF round.
        let ft = Some(Scale { units: Units::Imperial, per_px: 1.0 });
        let room = [(0.0, 0.0), (120.0, 0.0), (120.0, 120.0), (0.0, 120.0)];
        assert_eq!(area_label(polygon_area(&room), polygon_perimeter(&room), ft), "100 SF \u{00B7} 40.0 LF");
        // 1 px = 1 ft: a 50' x 30' slab.
        let big = Some(Scale { units: Units::Imperial, per_px: 12.0 });
        let slab = [(0.0, 0.0), (50.0, 0.0), (50.0, 30.0), (0.0, 30.0)];
        assert_eq!(area_label(polygon_area(&slab), polygon_perimeter(&slab), big), "1,500 SF \u{00B7} 160 LF");
        // 1 px = 10 mm: 300 x 200 px = 3 m x 2 m.
        let mm = Some(Scale { units: Units::Metric, per_px: 10.0 });
        let r = [(0.0, 0.0), (300.0, 0.0), (300.0, 200.0), (0.0, 200.0)];
        assert_eq!(area_label(polygon_area(&r), polygon_perimeter(&r), mm), "6.00 m\u{00B2} \u{00B7} 10.0 m");
        assert_eq!(area_label(12345.4, 0.0, None), "12,345 px\u{00B2}");
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(999), "999");
    }
}
