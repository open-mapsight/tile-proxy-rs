//! Port of `WmsUrl.php`: builds WMS 1.1.1 / 1.3.0 `GetMap` URLs from XYZ tile
//! coordinates and expands `{z}/{x}/{y}/{prefix}/{bbox}/{bbox3857}/{bbox4326}`
//! placeholders.

use crate::error::{ProxyError, ProxyResult};
use crate::php;
use crate::pipeline::ReqArgs;
use crate::xyz;
use serde_json::{Map, Value};

/// `WmsUrl::fromConfig()`
pub fn from_config(wms: &Map<String, Value>, req: &ReqArgs) -> ProxyResult<String> {
    let base_url = match wms.get("url") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Err(ProxyError::runtime("WMS source requires `url`")),
    };

    let layers = match wms.get("layers") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Err(ProxyError::runtime("WMS source requires `layers`")),
    };

    let version = match wms.get("version").filter(|v| !v.is_null()) {
        Some(v) => php::to_string(v),
        None => "1.1.1".to_string(),
    };
    if version != "1.1.1" && version != "1.3.0" {
        return Err(ProxyError::runtime(format!(
            "Unsupported WMS version \"{version}\""
        )));
    }

    let srs = match wms
        .get("srs")
        .filter(|v| !v.is_null())
        .or_else(|| wms.get("crs").filter(|v| !v.is_null()))
    {
        Some(v) => php::to_string(v).to_ascii_uppercase(),
        None => "EPSG:3857".to_string(),
    };

    let format = match wms.get("format").filter(|v| !v.is_null()) {
        Some(v) => php::to_string(v),
        None => "image/png".to_string(),
    };

    let styles = match wms.get("styles").filter(|v| !v.is_null()) {
        Some(v) => php::to_string(v),
        None => String::new(),
    };

    let width = match wms.get("width").filter(|v| !v.is_null()) {
        Some(v) => php::to_int(v),
        None => 256,
    };

    let height = match wms.get("height").filter(|v| !v.is_null()) {
        Some(v) => php::to_int(v),
        None => 256,
    };

    let transparent = match wms.get("transparent").filter(|v| !v.is_null()) {
        Some(v) => php::to_bool(v),
        None => false,
    };

    let mut params: Vec<(String, String)> = vec![
        ("SERVICE".into(), "WMS".into()),
        ("REQUEST".into(), "GetMap".into()),
        ("VERSION".into(), version.clone()),
        ("LAYERS".into(), layers.to_string()),
        ("STYLES".into(), styles),
        ("FORMAT".into(), format),
        (
            "TRANSPARENT".into(),
            if transparent { "true" } else { "false" }.into(),
        ),
        ("WIDTH".into(), width.to_string()),
        ("HEIGHT".into(), height.to_string()),
    ];

    if version == "1.3.0" {
        params.push(("CRS".into(), srs.clone()));
    } else {
        params.push(("SRS".into(), srs.clone()));
    }

    let z = xyz::parse_coord(&req.z);
    let x = xyz::parse_coord(&req.x);
    let y = xyz::parse_coord(&req.y);
    let bbox = bbox_for_request(z, x, y, &srs, &version)?;
    params.push(("BBOX".into(), bbox));

    if let Some(extra) = wms.get("extraParams").filter(|v| !v.is_null()) {
        match extra {
            Value::Object(map) => {
                for (key, value) in map {
                    if key.is_empty() {
                        return Err(ProxyError::runtime(
                            "WMS extraParams keys must be non-empty strings",
                        ));
                    }
                    let encoded = match value {
                        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
                        other => php::to_string(other),
                    };
                    if let Some(slot) = params.iter_mut().find(|(k, _)| k == key) {
                        slot.1 = encoded;
                    } else {
                        params.push((key.clone(), encoded));
                    }
                }
            }
            Value::Array(arr) if !arr.is_empty() => {
                return Err(ProxyError::runtime(
                    "WMS extraParams keys must be non-empty strings",
                ));
            }
            _ => {}
        }
    }

    let query: String = params
        .iter()
        .map(|(k, v)| format!("{}={}", php::rawurlencode(k), php::rawurlencode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let sep = if base_url.contains('?') { '&' } else { '?' };
    Ok(format!("{base_url}{sep}{query}"))
}

/// `WmsUrl::expandPlaceholders()`
pub fn expand_placeholders(url: &str, req: &ReqArgs) -> ProxyResult<String> {
    xyz::expand_placeholders(url, &req.z, &req.x, &req.y, req.prefix.as_deref())
}

/// Compute the formatted `BBOX` string with version-aware axis order.
pub fn bbox_for_request(z: i64, x: i64, y: i64, srs: &str, version: &str) -> ProxyResult<String> {
    if srs == "EPSG:3857" {
        return Ok(xyz::format_bbox(&xyz::bbox3857(z, x, y)?));
    }

    if srs == "EPSG:4326" || srs == "CRS:84" {
        let [min_lon, min_lat, max_lon, max_lat] = xyz::bbox4326(z, x, y)?;
        if version == "1.3.0" && srs == "EPSG:4326" {
            return Ok(xyz::format_bbox(&[min_lat, min_lon, max_lat, max_lon]));
        }
        return Ok(xyz::format_bbox(&[min_lon, min_lat, max_lon, max_lat]));
    }

    Err(ProxyError::runtime(format!(
        "WMS srs \"{srs}\" is not supported; use EPSG:3857, EPSG:4326, or CRS:84"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn equator_tile() -> ReqArgs {
        ReqArgs {
            z: "18".into(),
            x: "131072".into(),
            y: "131072".into(),
            prefix: None,
        }
    }

    fn parse_query_map(url: &str) -> Vec<(String, String)> {
        let qs = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        qs.split('&')
            .filter(|p| !p.is_empty())
            .map(|p| match p.split_once('=') {
                Some((k, v)) => (php::rawurldecode(k), php::rawurldecode(v)),
                None => (php::rawurldecode(p), String::new()),
            })
            .collect()
    }

    fn qget<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
        q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn builds_wms_11_getmap_in_web_mercator() {
        let cfg = json!({
            "url": "https://geoportal.example.de/geoserver/luftbilder/wms",
            "layers": "Luftbild_2024",
            "format": "image/jpeg"
        });
        let url = from_config(cfg.as_object().unwrap(), &equator_tile()).unwrap();
        assert!(url.starts_with("https://geoportal.example.de/geoserver/luftbilder/wms?"));
        let q = parse_query_map(&url);
        assert_eq!(qget(&q, "SERVICE"), Some("WMS"));
        assert_eq!(qget(&q, "REQUEST"), Some("GetMap"));
        assert_eq!(qget(&q, "VERSION"), Some("1.1.1"));
        assert_eq!(qget(&q, "LAYERS"), Some("Luftbild_2024"));
        assert_eq!(qget(&q, "FORMAT"), Some("image/jpeg"));
        assert_eq!(qget(&q, "SRS"), Some("EPSG:3857"));
        assert_eq!(qget(&q, "CRS"), None);
        assert_eq!(qget(&q, "WIDTH"), Some("256"));
        assert_eq!(qget(&q, "HEIGHT"), Some("256"));
        assert_eq!(qget(&q, "TRANSPARENT"), Some("false"));
        let expected_bbox = xyz::format_bbox(&xyz::bbox3857(18, 131072, 131072).unwrap());
        assert_eq!(qget(&q, "BBOX"), Some(expected_bbox.as_str()));
        // Exact full-URL parity with PHP WmsUrl::fromConfig()
        assert_eq!(
            url,
            "https://geoportal.example.de/geoserver/luftbilder/wms?SERVICE=WMS&REQUEST=GetMap&VERSION=1.1.1&LAYERS=Luftbild_2024&STYLES=&FORMAT=image%2Fjpeg&TRANSPARENT=false&WIDTH=256&HEIGHT=256&SRS=EPSG%3A3857&BBOX=0%2C-152.874056570232%2C152.874056570232%2C0"
        );
    }

    #[test]
    fn wms_13_uses_crs_and_lat_lon_axis_order_for_epsg_4326() {
        let cfg = json!({
            "url": "https://example.de/wms",
            "layers": "ortho",
            "version": "1.3.0",
            "srs": "EPSG:4326"
        });
        let url = from_config(cfg.as_object().unwrap(), &equator_tile()).unwrap();
        let q = parse_query_map(&url);
        let [min_lon, min_lat, max_lon, max_lat] = xyz::bbox4326(18, 131072, 131072).unwrap();
        assert_eq!(qget(&q, "CRS"), Some("EPSG:4326"));
        assert_eq!(qget(&q, "SRS"), None);
        assert_eq!(
            qget(&q, "BBOX"),
            Some(xyz::format_bbox(&[min_lat, min_lon, max_lat, max_lon]).as_str())
        );
    }

    #[test]
    fn wms_11_keeps_lon_lat_axis_order_for_epsg_4326_and_crs84_in_13() {
        let cfg11 = json!({"url": "https://example.de/wms", "layers": "ortho", "srs": "EPSG:4326"});
        let url11 = from_config(cfg11.as_object().unwrap(), &equator_tile()).unwrap();
        let q11 = parse_query_map(&url11);
        let b4326 = xyz::format_bbox(&xyz::bbox4326(18, 131072, 131072).unwrap());
        assert_eq!(qget(&q11, "SRS"), Some("EPSG:4326"));
        assert_eq!(qget(&q11, "BBOX"), Some(b4326.as_str()));

        let cfg_crs84 = json!({"url": "https://example.de/wms", "layers": "ortho", "version": "1.3.0", "crs": "crs:84"});
        let url_crs84 = from_config(cfg_crs84.as_object().unwrap(), &equator_tile()).unwrap();
        let q84 = parse_query_map(&url_crs84);
        assert_eq!(qget(&q84, "CRS"), Some("CRS:84"));
        assert_eq!(qget(&q84, "BBOX"), Some(b4326.as_str()));
    }

    #[test]
    fn appends_to_existing_query_and_merges_extra_params() {
        let cfg = json!({
            "url": "https://example.de/wms?map=x",
            "layers": "ortho",
            "version": "1.3.0",
            "srs": "EPSG:4326",
            "transparent": true,
            "width": 512,
            "height": 512,
            "extraParams": {
                "BGCOLOR": "0x000000",
                "TRANSPARENT": false
            }
        });
        let url = from_config(cfg.as_object().unwrap(), &equator_tile()).unwrap();
        assert_eq!(
            url,
            "https://example.de/wms?map=x&SERVICE=WMS&REQUEST=GetMap&VERSION=1.3.0&LAYERS=ortho&STYLES=&FORMAT=image%2Fpng&TRANSPARENT=false&WIDTH=512&HEIGHT=512&CRS=EPSG%3A4326&BBOX=-0.001373291015%2C0%2C0%2C0.001373291016&BGCOLOR=0x000000"
        );
    }

    #[test]
    fn expand_placeholders_matches_wms_url_test() {
        let eq = equator_tile();
        assert_eq!(
            expand_placeholders("https://example.de/wms?BBOX={bbox}&Z={z}&X={x}&Y={y}", &eq)
                .unwrap(),
            format!(
                "https://example.de/wms?BBOX={}&Z=18&X=131072&Y=131072",
                xyz::format_bbox(&xyz::bbox3857(18, 131072, 131072).unwrap())
            )
        );
        assert_eq!(
            expand_placeholders("https://example.de/wms?BBOX={bbox4326}", &eq).unwrap(),
            format!(
                "https://example.de/wms?BBOX={}",
                xyz::format_bbox(&xyz::bbox4326(18, 131072, 131072).unwrap())
            )
        );
        let prefixed = ReqArgs {
            z: "1".into(),
            x: "0".into(),
            y: "0".into(),
            prefix: Some("muted".into()),
        };
        assert_eq!(
            expand_placeholders("https://example.de/{prefix}/{z}/{x}/{y}.png", &prefixed).unwrap(),
            "https://example.de/muted/1/0/0.png"
        );
    }

    #[test]
    fn validation_errors_match_php() {
        let eq = equator_tile();
        let bad_srs =
            json!({"url": "https://example.de/wms", "layers": "ortho", "srs": "EPSG:25832"});
        assert!(from_config(bad_srs.as_object().unwrap(), &eq)
            .unwrap_err()
            .to_string()
            .contains("WMS srs \"EPSG:25832\" is not supported"));

        let no_layers = json!({"url": "https://example.de/wms"});
        assert_eq!(
            from_config(no_layers.as_object().unwrap(), &eq)
                .unwrap_err()
                .to_string(),
            "WMS source requires `layers`"
        );

        let no_url = json!({"layers": "ortho"});
        assert_eq!(
            from_config(no_url.as_object().unwrap(), &eq)
                .unwrap_err()
                .to_string(),
            "WMS source requires `url`"
        );

        let bad_ver =
            json!({"url": "https://example.de/wms", "layers": "ortho", "version": "2.0.0"});
        assert_eq!(
            from_config(bad_ver.as_object().unwrap(), &eq)
                .unwrap_err()
                .to_string(),
            "Unsupported WMS version \"2.0.0\""
        );

        let bad_extra =
            json!({"url": "https://example.de/wms", "layers": "ortho", "extraParams": {"": "v"}});
        assert_eq!(
            from_config(bad_extra.as_object().unwrap(), &eq)
                .unwrap_err()
                .to_string(),
            "WMS extraParams keys must be non-empty strings"
        );
    }
}
