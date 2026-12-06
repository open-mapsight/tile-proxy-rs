//! Port of `XyzTile.php` and `WmsUrl::expandPlaceholders()`.

use crate::error::{ProxyError, ProxyResult};

pub const ORIGIN_SHIFT: f64 = 20037508.342789244;
pub const MAX_ZOOM: i64 = 30;
pub const MAX_LATITUDE: f64 = 85.051129;

pub fn assert_valid(z: i64, x: i64, y: i64) -> ProxyResult<()> {
    if !(0..=MAX_ZOOM).contains(&z) {
        return Err(ProxyError::user(format!(
            "Tile zoom \"{z}\" is out of range"
        )));
    }
    let max_index = (1i64 << z) - 1;
    if x < 0 || x > max_index || y < 0 || y > max_index {
        return Err(ProxyError::user(format!(
            "Tile \"{z}/{x}/{y}\" is out of range"
        )));
    }
    Ok(())
}

pub fn bbox3857(z: i64, x: i64, y: i64) -> ProxyResult<[f64; 4]> {
    assert_valid(z, x, y)?;
    let n = (1i64 << z) as f64;
    let size = (2.0 * ORIGIN_SHIFT) / n;
    let min_x = (x as f64 * size) - ORIGIN_SHIFT;
    let max_x = ((x + 1) as f64 * size) - ORIGIN_SHIFT;
    let max_y = ORIGIN_SHIFT - (y as f64 * size);
    let min_y = ORIGIN_SHIFT - ((y + 1) as f64 * size);
    Ok([min_x, min_y, max_x, max_y])
}

pub fn meters_to_lon_lat(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / ORIGIN_SHIFT) * 180.0;
    let lat = (y / ORIGIN_SHIFT) * 180.0;
    let lat = (180.0 / std::f64::consts::PI)
        * ((2.0 * (lat * std::f64::consts::PI / 180.0).exp().atan())
            - (std::f64::consts::PI / 2.0));
    (lon, lat)
}

pub fn bbox4326(z: i64, x: i64, y: i64) -> ProxyResult<[f64; 4]> {
    let [a, b, c, d] = bbox3857(z, x, y)?;
    let (min_lon, min_lat) = meters_to_lon_lat(a, b);
    let (max_lon, max_lat) = meters_to_lon_lat(c, d);
    Ok([min_lon, min_lat, max_lon, max_lat])
}

/// `sprintf('%.12F')` with trailing zeros and dot trimmed.
pub fn format_coord(v: f64) -> String {
    let s = format!("{v:.12}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

pub fn format_bbox(b: &[f64; 4]) -> String {
    b.iter()
        .map(|v| format_coord(*v))
        .collect::<Vec<_>>()
        .join(",")
}

/// PHP `(int)"…"` for a decimal-digit string (saturating like PHP_INT_MAX).
pub fn parse_coord(s: &str) -> i64 {
    crate::php::str_to_int(s)
}

/// `WmsUrl::expandPlaceholders()`
pub fn expand_placeholders(
    url: &str,
    z: &str,
    x: &str,
    y: &str,
    prefix: Option<&str>,
) -> ProxyResult<String> {
    let mut url = url.to_string();
    if let Some(p) = prefix {
        url = url.replace("{prefix}", p);
    }
    url = url.replace("{z}", z).replace("{x}", x).replace("{y}", y);
    if !url.contains("{bbox") {
        return Ok(url);
    }
    let (zi, xi, yi) = (parse_coord(z), parse_coord(x), parse_coord(y));
    let b3857 = format_bbox(&bbox3857(zi, xi, yi)?);
    let b4326 = format_bbox(&bbox4326(zi, xi, yi)?);
    Ok(url
        .replace("{bbox3857}", &b3857)
        .replace("{bbox4326}", &b4326)
        .replace("{bbox}", &b3857))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_and_validation() {
        let b = bbox3857(0, 0, 0).unwrap();
        assert_eq!(format_bbox(&b), "-20037508.342789243907,-20037508.342789243907,20037508.342789243907,20037508.342789243907");
        assert!(matches!(assert_valid(1, 2, 0), Err(ProxyError::User(_))));
        assert!(matches!(assert_valid(31, 0, 0), Err(ProxyError::User(_))));
        let ll = bbox4326(1, 1, 0).unwrap();
        assert_eq!(format_coord(ll[0]), "0");
        assert_eq!(format_coord(ll[2]), "180");
    }

    #[test]
    fn placeholders() {
        assert_eq!(
            expand_placeholders(
                "file:///t/{prefix}/{z}/{x}/{y}.png",
                "1",
                "0",
                "1",
                Some("ink")
            )
            .unwrap(),
            "file:///t/ink/1/0/1.png"
        );
        assert_eq!(
            expand_placeholders("x/{prefix}/{z}", "3", "0", "0", None).unwrap(),
            "x/{prefix}/3"
        );
        let u = expand_placeholders("w?BBOX={bbox}", "1", "0", "0", None).unwrap();
        assert_eq!(u, "w?BBOX=-20037508.342789243907,0,0,20037508.342789243907");
    }
}
