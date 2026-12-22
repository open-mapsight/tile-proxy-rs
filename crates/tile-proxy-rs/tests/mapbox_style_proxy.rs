//! Full port of `MapboxStyleProxyTest.php` + real-socket loopback HTTP
//! end-to-end tests for style rewriting, TileJSON, vector tiles, sprites,
//! glyphs, Fontsource web-fonts, redirect policy enforcement, and stampedes.

mod common;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use common::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tile_proxy_rs::config::ProxyConfig;
use tile_proxy_rs::error::ProxyError;
use tile_proxy_rs::mapbox::{self, MapboxOptions};
use tile_proxy_rs::xyz;

struct MapboxFixture {
    dir: TempDir,
    asset_dir: String,
    cache_dir: String,
    cfg: Value,
}

impl MapboxFixture {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let asset_dir = dir.s("assets");
        let cache_dir = dir.s("cache");

        for sub in [
            "assets/styles",
            "assets/tilejson",
            "assets/tiles/12/2200",
            "assets/sprites",
            "assets/fonts/Open Sans Regular",
        ] {
            std::fs::create_dir_all(dir.path(sub)).unwrap();
        }

        std::fs::write(
            dir.path("assets/tiles/12/2200/1340.pbf"),
            b"vector tile bytes",
        )
        .unwrap();
        std::fs::write(
            dir.path("assets/sprites/city_sprite.json"),
            br#"{"sprite":true}"#,
        )
        .unwrap();
        std::fs::write(dir.path("assets/sprites/city_sprite.png"), b"png bytes").unwrap();
        std::fs::write(
            dir.path("assets/fonts/Open Sans Regular/0-255.pbf"),
            b"glyph bytes",
        )
        .unwrap();
        std::fs::write(
            dir.path("assets/tilejson/source.json"),
            serde_json::to_vec(&json!({
                "tilejson": "3.0.0",
                "tiles": ["../tiles/{z}/{x}/{y}.pbf"]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path("assets/styles/city.json"),
            serde_json::to_vec(&json!({
                "version": 8,
                "name": "City map",
                "sprite": "../sprites/city_sprite",
                "glyphs": "../fonts/{fontstack}/{range}.pbf",
                "sources": {
                    "fromTileJson": {
                        "type": "vector",
                        "attribution": "Source-specific attribution",
                        "url": "../tilejson/source.json"
                    },
                    "directTiles": {
                        "type": "vector",
                        "tiles": ["../tiles/{z}/{x}/{y}.pbf"]
                    }
                },
                "layers": [
                    {"id": "keep-layer", "type": "background"},
                    {"id": "remove-by-id", "type": "symbol"},
                    {"id": "RailTrack_Main", "type": "line"},
                    {"id": "Symbol_Remove", "type": "symbol"},
                    {"id": "Gebaeudepunkt_Remove", "type": "symbol"},
                    {"id": "Symbol_Keep", "type": "symbol"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let cfg = json!({
            "cacheServerPath": cache_dir,
            "mapAssetBasePath": "/map-assets",
            "styles": {
                "city-default": {
                    "upstreamStyleUrl": format!("file://{asset_dir}/styles/city.json"),
                    "allowedSchemes": ["file", "https"],
                    "allowedHosts": ["tiles.example.test"],
                    "allowedPathPrefixes": [
                        format!("{asset_dir}/styles/"),
                        format!("{asset_dir}/tilejson/"),
                        format!("{asset_dir}/tiles/"),
                        format!("{asset_dir}/sprites/"),
                        format!("{asset_dir}/fonts/"),
                        "/vector/"
                    ],
                    "cacheTtls": {
                        "style": 86400,
                        "tilejson": 86400,
                        "tile": 604800,
                        "sprite": 2592000,
                        "glyph": 2592000
                    },
                    "transforms": [
                        {"op": "removeLayersById", "ids": ["remove-by-id"]},
                        {"op": "removeLayersByIdContains", "contains": "RailTrack"},
                        {
                            "op": "removeLayersByIdPrefixExcept",
                            "prefixes": ["Symbol_", "Gebaeudepunkt_"],
                            "except": ["Symbol_Keep"]
                        }
                    ],
                    "attribution": "City map attribution, Darstellung verandert"
                }
            }
        });

        MapboxFixture {
            dir,
            asset_dir,
            cache_dir,
            cfg,
        }
    }

    fn proxy_cfg(&self) -> ProxyConfig {
        ProxyConfig::from_value(self.cfg.clone()).unwrap()
    }
}

fn sha1_hex(s: &str) -> String {
    sha1_smol::Sha1::from(s).digest().to_string()
}

#[test]
fn style_response_rewrites_urls_and_applies_transforms() {
    let f = MapboxFixture::new("mb_style");
    let resp = mapbox::handle_request(
        &f.proxy_cfg(),
        "/map-assets/styles/city-default.json",
        now(),
    )
    .unwrap();
    assert_eq!(resp.mime_type.as_deref(), Some("application/json"));
    let style: Value = serde_json::from_slice(resp.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        style["sources"]["fromTileJson"]["url"],
        "/map-assets/tilejson/city-default/fromTileJson.json"
    );
    assert_eq!(
        style["sources"]["directTiles"]["tiles"],
        json!(["/map-assets/tiles/city-default/directTiles/0/{z}/{x}/{y}.pbf"])
    );
    assert!(style["sprite"]
        .as_str()
        .unwrap()
        .starts_with("/map-assets/sprites/city-default/"));
    assert!(style["glyphs"]
        .as_str()
        .unwrap()
        .starts_with("/map-assets/glyphs/city-default/"));
    assert!(style["glyphs"]
        .as_str()
        .unwrap()
        .ends_with("/{fontstack}/{range}.pbf"));
    assert_eq!(
        style["metadata"]["mapsight:attribution"],
        "City map attribution, Darstellung verandert"
    );
    let ids: Vec<&str> = style["layers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["keep-layer", "Symbol_Keep"]);
}

#[test]
fn tilejson_response_rewrites_tile_templates() {
    let f = MapboxFixture::new("mb_tj");
    let resp = mapbox::handle_request(
        &f.proxy_cfg(),
        "/map-assets/tilejson/city-default/fromTileJson.json",
        now(),
    )
    .unwrap();
    assert_eq!(resp.mime_type.as_deref(), Some("application/json"));
    let tj: Value = serde_json::from_slice(resp.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        tj["tiles"],
        json!(["/map-assets/tiles/city-default/fromTileJson/0/{z}/{x}/{y}.pbf"])
    );
    assert_eq!(tj["attribution"], "Source-specific attribution");
}

#[test]
fn font_metadata_overrides_upstream_and_unknown_fonts_stay_local() {
    let f = MapboxFixture::new("mb_font_meta");
    let path = f.dir.path("assets/styles/city.json");
    let mut upstream: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    upstream["metadata"] = json!({"ol:webfonts": "https://external.example/{font-family}.css"});
    std::fs::write(&path, serde_json::to_vec(&upstream).unwrap()).unwrap();

    let cfg = f.proxy_cfg();
    let style: Value = serde_json::from_slice(
        mapbox::handle_request(&cfg, "/map-assets/styles/city-default.json", now())
            .unwrap()
            .body
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        style["metadata"]["ol:webfonts"],
        "/map-assets/fonts/city-default/{font-family}/{fontweight}{-fontstyle}.css"
    );

    let css = mapbox::handle_request(
        &cfg,
        "/map-assets/fonts/city-default/unknown-font/400.css",
        now(),
    )
    .unwrap();
    assert_eq!(css.mime_type.as_deref(), Some("text/css"));
    assert_eq!(css.body.as_deref(), Some(&b""[..]));
}

#[test]
fn font_css_and_bytes_use_pinned_cached_assets_and_selected_subsets() {
    let mut f = MapboxFixture::new("mb_fonts");
    f.cfg["styles"]["city-default"]["webfonts"] = json!({
        "ubuntu": {"version": "5.2.8", "faces": {"600": "500"}, "subsets": ["latin", "latin-ext"]}
    });
    f.cfg["styles"]["city-default"]["allowedHosts"]
        .as_array_mut()
        .unwrap()
        .push(json!("cdn.jsdelivr.net"));
    f.cfg["styles"]["city-default"]["allowedPathPrefixes"]
        .as_array_mut()
        .unwrap()
        .push(json!("/npm/@fontsource/ubuntu@5.2.8/"));

    let mut css = String::from("@import \"https://external.example/unwanted.css\";");
    for subset in ["latin", "latin-ext", "greek"] {
        css.push_str(&format!(
            "@font-face {{font-family: 'Ubuntu'; font-style: normal; font-weight: 500; src: url(./files/ubuntu-{subset}-500-normal.woff2) format('woff2'), url(./files/ubuntu-{subset}-500-normal.woff) format('woff'); unicode-range: U+0000-00FF;}}"
        ));
    }
    for (ty, file, body) in [
        ("font-css", "500.css", css.as_bytes()),
        (
            "font",
            "files/ubuntu-latin-500-normal.woff2",
            b"font bytes".as_slice(),
        ),
    ] {
        let dir = format!("{}/mapbox-style-proxy/city-default/{ty}", f.cache_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("https://cdn.jsdelivr.net/npm/@fontsource/ubuntu@5.2.8/{file}");
        std::fs::write(format!("{dir}/{}", sha1_hex(&url)), body).unwrap();
    }

    let cfg = f.proxy_cfg();
    let t = now();
    let resp =
        mapbox::handle_request(&cfg, "/map-assets/fonts/city-default/ubuntu/600.css", t).unwrap();
    let body = String::from_utf8(resp.body.unwrap()).unwrap();
    assert_eq!(body.matches("@font-face").count(), 2);
    assert_eq!(body.matches("font-weight: 600;").count(), 2);
    assert!(body.contains("unicode-range: U+0000-00FF;"));
    assert!(body.contains("/map-assets/fonts/city-default/ubuntu/latin-ext-600-normal.woff2"));
    assert!(!body.contains("https:"));
    assert!(!body.contains("greek"));
    assert!(!body.contains("format('woff')"));

    let unconfigured =
        mapbox::handle_request(&cfg, "/map-assets/fonts/city-default/ubuntu/500.css", t).unwrap();
    assert_eq!(unconfigured.body.as_deref(), Some(&b""[..]));

    let font = mapbox::handle_request(
        &cfg,
        "/map-assets/fonts/city-default/ubuntu/latin-600-normal.woff2",
        t,
    )
    .unwrap();
    assert_eq!(font.mime_type.as_deref(), Some("font/woff2"));
    assert_eq!(font.body.as_deref(), Some(&b"font bytes"[..]));

    let err = mapbox::handle_request(
        &cfg,
        "/map-assets/fonts/city-default/ubuntu/greek-600-normal.woff2",
        t,
    )
    .unwrap_err();
    assert!(matches!(err, ProxyError::User(_)));
}

#[test]
fn font_fetching_still_enforces_upstream_allow_list() {
    let mut f = MapboxFixture::new("mb_font_allow");
    f.cfg["styles"]["city-default"]["webfonts"] =
        json!({"ubuntu": {"version": "5.2.8", "faces": ["400"]}});
    let err = mapbox::handle_request(
        &f.proxy_cfg(),
        "/map-assets/fonts/city-default/ubuntu/400.css",
        now(),
    )
    .unwrap_err();
    assert_eq!(err, ProxyError::user("Upstream URL is not allowed"));
}

#[test]
fn italic_weight_alias_and_disabled_weight_are_independent() {
    let mut f = MapboxFixture::new("mb_font_italic");
    f.cfg["styles"]["city-default"]["webfonts"] = json!({
        "ubuntu": {"version": "5.2.8", "faces": {"600-italic": "500-italic", "700": false}, "subsets": ["latin"]}
    });
    f.cfg["styles"]["city-default"]["allowedHosts"]
        .as_array_mut()
        .unwrap()
        .push(json!("cdn.jsdelivr.net"));
    f.cfg["styles"]["city-default"]["allowedPathPrefixes"]
        .as_array_mut()
        .unwrap()
        .push(json!("/npm/@fontsource/ubuntu@5.2.8/"));

    let css = "@font-face {font-family: 'Ubuntu'; font-style: italic; font-weight: 500; src: url('./files/ubuntu-latin-500-italic.woff2') format('woff2'); unicode-range: U+0000-00FF;}";
    for (ty, file, body) in [
        ("font-css", "500-italic.css", css.as_bytes()),
        (
            "font",
            "files/ubuntu-latin-500-italic.woff2",
            b"italic bytes".as_slice(),
        ),
    ] {
        let dir = format!("{}/mapbox-style-proxy/city-default/{ty}", f.cache_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("https://cdn.jsdelivr.net/npm/@fontsource/ubuntu@5.2.8/{file}");
        std::fs::write(format!("{dir}/{}", sha1_hex(&url)), body).unwrap();
    }

    let cfg = f.proxy_cfg();
    let t = now();
    let resp = mapbox::handle_request(
        &cfg,
        "/map-assets/fonts/city-default/ubuntu/600-italic.css",
        t,
    )
    .unwrap();
    let body = String::from_utf8(resp.body.unwrap()).unwrap();
    assert!(body.contains("font-weight: 600;"));
    assert!(body.contains("font-style: italic;"));
    assert!(body.contains("/map-assets/fonts/city-default/ubuntu/latin-600-italic.woff2"));

    let font = mapbox::handle_request(
        &cfg,
        "/map-assets/fonts/city-default/ubuntu/latin-600-italic.woff2",
        t,
    )
    .unwrap();
    assert_eq!(font.body.as_deref(), Some(&b"italic bytes"[..]));

    for variant in ["600", "700"] {
        let r = mapbox::handle_request(
            &cfg,
            &format!("/map-assets/fonts/city-default/ubuntu/{variant}.css"),
            t,
        )
        .unwrap();
        assert_eq!(r.body.as_deref(), Some(&b""[..]));
    }
}

#[test]
fn disabled_fonts_keep_local_metadata_and_cannot_fetch_assets() {
    for webfonts in [
        json!(false),
        json!({"ubuntu": false}),
        json!({"ubuntu": {"version": "5.2.8", "faces": {"400": "400", "700": false}}}),
        json!({"ubuntu": {"version": "5.2.8", "faces": ["400"]}}),
    ] {
        let mut f = MapboxFixture::new("mb_font_disabled");
        f.cfg["styles"]["city-default"]["webfonts"] = webfonts;
        let cfg = f.proxy_cfg();
        let t = now();
        let style: Value = serde_json::from_slice(
            mapbox::handle_request(&cfg, "/map-assets/styles/city-default.json", t)
                .unwrap()
                .body
                .as_ref()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            style["metadata"]["ol:webfonts"],
            "/map-assets/fonts/city-default/{font-family}/{fontweight}{-fontstyle}.css"
        );
        let css = mapbox::handle_request(&cfg, "/map-assets/fonts/city-default/ubuntu/700.css", t)
            .unwrap();
        assert_eq!(css.mime_type.as_deref(), Some("text/css"));
        assert_eq!(css.body.as_deref(), Some(&b""[..]));
        let err = mapbox::handle_request(
            &cfg,
            "/map-assets/fonts/city-default/ubuntu/latin-700-normal.woff2",
            t,
        )
        .unwrap_err();
        assert_eq!(err, ProxyError::user("Font face is not configured"));
    }
}

#[test]
fn font_mapping_and_metadata_use_transformed_style_and_configured_base_path() {
    let mut f = MapboxFixture::new("mb_font_map");
    let path = f.dir.path("assets/styles/city.json");
    let mut upstream: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    upstream["metadata"] =
        json!({"custom": "retained", "ol:webfonts": "https://external.example/fonts.css"});
    upstream["layers"][5]["layout"] = json!({"text-font": ["Noto Sans Regular", "sans-serif"]});
    std::fs::write(&path, serde_json::to_vec(&upstream).unwrap()).unwrap();

    f.cfg["mapAssetBasePath"] = json!("/assets/maps");
    f.cfg["styles"]["city-default"]["transforms"]
        .as_array_mut()
        .unwrap()
        .push(json!({"op": "mapFonts", "fonts": {"Noto Sans Regular": "Ubuntu Regular"}}));

    let style: Value = serde_json::from_slice(
        mapbox::handle_request(
            &f.proxy_cfg(),
            "/assets/maps/styles/city-default.json",
            now(),
        )
        .unwrap()
        .body
        .as_ref()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        style["metadata"]["ol:webfonts"],
        "/assets/maps/fonts/city-default/{font-family}/{fontweight}{-fontstyle}.css"
    );
    assert_eq!(style["metadata"]["custom"], "retained");
    assert_eq!(
        style["layers"][1]["layout"]["text-font"],
        json!(["Ubuntu Regular", "sans-serif"])
    );
}

#[test]
fn vector_tile_sprite_glyph_bounds_and_disallowed_urls() {
    let mut f = MapboxFixture::new("mb_misc");
    let cfg = f.proxy_cfg();
    let t = now();

    // Vector tile proxied and cached
    let p = "/map-assets/tiles/city-default/directTiles/0/12/2200/1340.pbf";
    let r = mapbox::handle_request(&cfg, p, t).unwrap();
    assert_eq!(r.mime_type.as_deref(), Some("application/x-protobuf"));
    assert_eq!(r.body.as_deref(), Some(&b"vector tile bytes"[..]));
    std::fs::remove_file(f.dir.path("assets/tiles/12/2200/1340.pbf")).unwrap();
    let cached = mapbox::handle_request(&cfg, p, t + 1).unwrap();
    assert_eq!(cached.body.as_deref(), Some(&b"vector tile bytes"[..]));

    // Sprite & glyph proxied
    let style: Value = serde_json::from_slice(
        mapbox::handle_request(&cfg, "/map-assets/styles/city-default.json", t)
            .unwrap()
            .body
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    let sj = mapbox::handle_request(
        &cfg,
        &format!("{}.json", style["sprite"].as_str().unwrap()),
        t,
    )
    .unwrap();
    assert_eq!(sj.mime_type.as_deref(), Some("application/json"));
    assert_eq!(sj.body.as_deref(), Some(&br#"{"sprite":true}"#[..]));
    let sp = mapbox::handle_request(
        &cfg,
        &format!("{}.png", style["sprite"].as_str().unwrap()),
        t,
    )
    .unwrap();
    assert_eq!(sp.mime_type.as_deref(), Some("image/png"));
    assert_eq!(sp.body.as_deref(), Some(&b"png bytes"[..]));
    let gpath = style["glyphs"]
        .as_str()
        .unwrap()
        .replace("{fontstack}", "Open%20Sans%20Regular")
        .replace("{range}", "0-255");
    let gr = mapbox::handle_request(&cfg, &gpath, t).unwrap();
    assert_eq!(gr.mime_type.as_deref(), Some("application/x-protobuf"));
    assert_eq!(gr.body.as_deref(), Some(&b"glyph bytes"[..]));

    // tileBounds: rejects outside tile, advertises restricted bounds on TileJSON & inline style source
    f.cfg["styles"]["city-default"]["tileBounds"] = json!([10.50, 52.25, 10.55, 52.28]);
    let bcfg = f.proxy_cfg();
    let out_err = mapbox::handle_request(&bcfg, p, t).unwrap_err();
    assert!(out_err
        .to_string()
        .contains("outside the configured tileBounds"));

    let tj: Value = serde_json::from_slice(
        mapbox::handle_request(
            &bcfg,
            "/map-assets/tilejson/city-default/fromTileJson.json",
            t,
        )
        .unwrap()
        .body
        .as_ref()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(tj["bounds"], json!([10.50, 52.25, 10.55, 52.28]));

    let st_b: Value = serde_json::from_slice(
        mapbox::handle_request(&bcfg, "/map-assets/styles/city-default.json", t)
            .unwrap()
            .body
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        st_b["sources"]["directTiles"]["bounds"],
        json!([10.50, 52.25, 10.55, 52.28])
    );
    assert!(st_b["sources"]["fromTileJson"].get("bounds").is_none());

    // Intersecting tile succeeds
    let tb = xyz::bbox4326(12, 2200, 1340).unwrap();
    f.cfg["styles"]["city-default"]["tileBounds"] =
        json!([tb[0] + 0.001, tb[1] + 0.001, tb[2] - 0.001, tb[3] - 0.001]);
    assert_eq!(
        mapbox::handle_request(&f.proxy_cfg(), p, t)
            .unwrap()
            .body
            .as_deref(),
        Some(&b"vector tile bytes"[..])
    );

    // Malformed tileBounds → 500
    f.cfg["styles"]["city-default"]["tileBounds"] = json!([10.55, 52.25, 10.50, 52.28]);
    let cfg_err = mapbox::handle_request(&f.proxy_cfg(), p, t).unwrap_err();
    assert_eq!(cfg_err.status(), 500);
    assert!(cfg_err.to_string().contains("Invalid tileBounds"));

    // Out-of-range zoom → 400
    let z_err = mapbox::handle_request(
        &cfg,
        "/map-assets/tiles/city-default/directTiles/0/31/0/0.pbf",
        t,
    )
    .unwrap_err();
    assert_eq!(z_err.status(), 400);
    assert!(z_err.to_string().contains("out of range"));

    // Disallowed upstream URL inside style → 400
    let blocked_path = format!("{}/blocked-style.json", f.asset_dir);
    std::fs::write(
        &blocked_path,
        serde_json::to_vec(&json!({
            "version": 8,
            "sources": {"blocked": {"type": "vector", "url": "https://evil.example.test/tilejson.json"}},
            "layers": []
        }))
        .unwrap(),
    )
    .unwrap();
    let mut blocked_style = f.cfg["styles"]["city-default"].clone();
    blocked_style["upstreamStyleUrl"] = json!(format!("file://{blocked_path}"));
    blocked_style["allowedPathPrefixes"]
        .as_array_mut()
        .unwrap()
        .push(json!(format!("{}/", f.asset_dir)));
    blocked_style.as_object_mut().unwrap().remove("tileBounds");
    f.cfg["styles"]["blocked"] = blocked_style;
    let b_err =
        mapbox::handle_request(&f.proxy_cfg(), "/map-assets/styles/blocked.json", t).unwrap_err();
    assert_eq!(b_err, ProxyError::user("Upstream URL is not allowed"));
}

// ---- Real-socket HTTP Mapbox upstream tests -------------------------------

struct HttpMapboxState {
    style_hits: AtomicUsize,
    tile_hits: AtomicUsize,
    tile_delay_ms: u64,
}

#[test]
fn http_mapbox_full_flow_style_tilejson_tiles_sprites_glyphs_and_redirects() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let st = Arc::new(HttpMapboxState {
        style_hits: AtomicUsize::new(0),
        tile_hits: AtomicUsize::new(0),
        tile_delay_ms: 80,
    });

    let app = Router::new()
        .route(
            "/vector/styles/city.json",
            get(|State(st): State<Arc<HttpMapboxState>>| async move {
                st.style_hits.fetch_add(1, Ordering::SeqCst);
                let body = json!({
                    "version": 8,
                    "name": "HTTP City",
                    "sprite": "../sprites/city_sprite",
                    "glyphs": "../fonts/{fontstack}/{range}.pbf",
                    "sources": {
                        "smarttiles": {
                            "type": "vector",
                            "attribution": "HTTP Attribution",
                            "url": "../tilejson/smart.json"
                        }
                    },
                    "layers": [
                        {"id": "road_a", "type": "line", "source": "smarttiles", "source-layer": "roads",
                         "filter": ["==", "kind", "primary"], "paint": {"line-color": "#fff"}},
                        {"id": "road_b", "type": "line", "source": "smarttiles", "source-layer": "roads",
                         "filter": ["==", "kind", "secondary"], "paint": {"line-color": "#ccc"}},
                        {"id": "remove_me", "type": "symbol"}
                    ]
                });
                (StatusCode::OK, [(header::CONTENT_TYPE, "application/json; charset=utf-8")], body.to_string())
            }),
        )
        .route(
            "/vector/tilejson/smart.json",
            get(|| async move {
                let body = json!({
                    "tilejson": "3.0.0",
                    "tiles": ["../tiles/{z}/{x}/{y}.pbf"]
                });
                (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], body.to_string())
            }),
        )
        .route(
            "/vector/tiles/12/2200/1340.pbf",
            get(|State(st): State<Arc<HttpMapboxState>>| async move {
                st.tile_hits.fetch_add(1, Ordering::SeqCst);
                if st.tile_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(st.tile_delay_ms)).await;
                }
                // application/octet-stream requires laxContentTypes!
                (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], b"mvt-http-bytes".to_vec())
            }),
        )
        .route(
            "/vector/sprites/city_sprite.json",
            get(|| async move { (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], br#"{"ok":1}"#.to_vec()) }),
        )
        .route(
            "/vector/sprites/city_sprite.png",
            get(|| async move { (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], b"sprite-png".to_vec()) }),
        )
        .route(
            "/vector/fonts/Open%20Sans%20Regular/0-255.pbf",
            get(|| async move {
                // Intentionally omit Content-Type (like BKG basemap.de glyphs)
                Response::builder().status(StatusCode::OK).body(axum::body::Body::from(b"glyph-http".to_vec())).unwrap()
            }),
        )
        .route(
            "/vector/tiles/redir-disallowed.pbf",
            get(|| async move { (StatusCode::FOUND, [(header::LOCATION, "/secret/leak.pbf")]).into_response() }),
        )
        .route(
            "/secret/leak.pbf",
            get(|| async move { (StatusCode::OK, [(header::CONTENT_TYPE, "application/x-protobuf")], b"SECRET".to_vec()) }),
        )
        .with_state(st.clone());

    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    rt.spawn(async move { axum::serve(listener, app).await.unwrap() });

    let d = TempDir::new("mb_http");
    let cfg = ProxyConfig::from_value(json!({
        "cacheServerPath": d.s("cache"),
        "mapAssetBasePath": "/map-assets",
        "styles": {
            "city": {
                "upstreamStyleUrl": format!("http://127.0.0.1:{port}/vector/styles/city.json"),
                "allowedSchemes": ["http"],
                "allowedHosts": ["127.0.0.1"],
                "allowedPathPrefixes": ["/vector/"],
                "laxContentTypes": ["application/octet-stream", ""],
                "transforms": [
                    {"op": "removeLayersById", "ids": ["remove_me"]},
                    {"op": "mergeAdjacentLayers"}
                ],
                "attribution": "HTTP Style Attribution"
            }
        }
    }))
    .unwrap();

    let opts = MapboxOptions {
        allow_loopback_upstream: true,
    };
    let t = now();

    // 1. Style JSON (transforms + layer merge + URL rewrites)
    let style_resp =
        mapbox::handle_request_with_options(&cfg, "/map-assets/styles/city.json", t, opts).unwrap();
    assert_eq!(style_resp.mime_type.as_deref(), Some("application/json"));
    let style: Value = serde_json::from_slice(style_resp.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        style["sources"]["smarttiles"]["url"],
        "/map-assets/tilejson/city/smarttiles.json"
    );
    assert_eq!(
        style["metadata"]["mapsight:attribution"],
        "HTTP Style Attribution"
    );
    // road_a + road_b merged into 1 layer, remove_me removed
    assert_eq!(style["layers"].as_array().unwrap().len(), 1);
    assert_eq!(
        style["layers"][0]["metadata"]["mapsight:merged-layer-ids"],
        json!(["road_a", "road_b"])
    );
    assert_eq!(st.style_hits.load(Ordering::SeqCst), 1);

    // 2. TileJSON
    let tj_resp = mapbox::handle_request_with_options(
        &cfg,
        "/map-assets/tilejson/city/smarttiles.json",
        t,
        opts,
    )
    .unwrap();
    let tj: Value = serde_json::from_slice(tj_resp.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        tj["tiles"],
        json!(["/map-assets/tiles/city/smarttiles/0/{z}/{x}/{y}.pbf"])
    );
    assert_eq!(tj["attribution"], "HTTP Attribution");
    // Style came from cache!
    assert_eq!(st.style_hits.load(Ordering::SeqCst), 1);

    // 3. Concurrent cold vector tile requests (stampede -> 1 upstream fetch!)
    let tile_path = "/map-assets/tiles/city/smarttiles/0/12/2200/1340.pbf";
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let cfg_arc = Arc::new(cfg.clone());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let b = barrier.clone();
            let c = cfg_arc.clone();
            std::thread::spawn(move || {
                b.wait();
                let r = mapbox::handle_request_with_options(&c, tile_path, t, opts).unwrap();
                assert_eq!(r.mime_type.as_deref(), Some("application/x-protobuf"));
                assert_eq!(r.body.as_deref(), Some(&b"mvt-http-bytes"[..]));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(
        st.tile_hits.load(Ordering::SeqCst),
        1,
        "8 concurrent cold tile misses must fetch once"
    );

    // 4. Sprites (.json and .png)
    let sj = mapbox::handle_request_with_options(
        &cfg,
        &format!("{}.json", style["sprite"].as_str().unwrap()),
        t,
        opts,
    )
    .unwrap();
    assert_eq!(sj.body.as_deref(), Some(&br#"{"ok":1}"#[..]));
    let sp = mapbox::handle_request_with_options(
        &cfg,
        &format!("{}.png", style["sprite"].as_str().unwrap()),
        t,
        opts,
    )
    .unwrap();
    assert_eq!(sp.body.as_deref(), Some(&b"sprite-png"[..]));

    // 5. Glyph with omitted Content-Type allowed via laxContentTypes: ["application/octet-stream", ""]
    let gpath = style["glyphs"]
        .as_str()
        .unwrap()
        .replace("{fontstack}", "Open%20Sans%20Regular")
        .replace("{range}", "0-255");
    let gr = mapbox::handle_request_with_options(&cfg, &gpath, t, opts).unwrap();
    assert_eq!(gr.mime_type.as_deref(), Some("application/x-protobuf"));
    assert_eq!(gr.body.as_deref(), Some(&b"glyph-http"[..]));

    // 6. Redirect from allowed path prefix (/vector/) to disallowed prefix (/secret/) MUST be blocked!
    let scfg = cfg.get("styles").unwrap()["city"].as_object().unwrap();
    let redir_err = mapbox::fetch_with_cache_opts(
        &cfg,
        "city",
        scfg,
        "tile",
        &format!("http://127.0.0.1:{port}/vector/tiles/redir-disallowed.pbf"),
        t,
        opts,
    )
    .unwrap_err();
    assert_eq!(
        redir_err,
        ProxyError::user("Could not fetch upstream map asset")
    );
}

#[test]
fn hidpi_sprites_and_array_sprite_rewriting() {
    let d = TempDir::new("mb_hidpi_sprites");
    let assets = d.0.join("assets");
    std::fs::create_dir_all(assets.join("styles")).unwrap();
    std::fs::create_dir_all(assets.join("sprites")).unwrap();
    std::fs::write(
        assets.join("styles/city.json"),
        json!({
            "version": 8,
            "sprite": [
                {"id": "default", "url": "../sprites/city_sprite"},
                {"id": "secondary", "url": "../sprites/secondary"}
            ],
            "sources": {},
            "layers": []
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(assets.join("sprites/city_sprite@2x.json"), r#"{"scale":2}"#).unwrap();
    std::fs::write(assets.join("sprites/city_sprite@3x.png"), b"png3x").unwrap();
    std::fs::write(
        assets.join("sprites/secondary@2x.json"),
        r#"{"secondary":true}"#,
    )
    .unwrap();

    let cfg = ProxyConfig::from_value(json!({
        "cacheServerPath": d.s("cache"),
        "mapAssetBasePath": "/map-assets",
        "styles": {
            "city-default": {
                "upstreamStyleUrl": format!("file://{}/styles/city.json", assets.display()),
                "allowedSchemes": ["file"],
                "allowedPathPrefixes": [format!("{}/", assets.display())]
            }
        }
    }))
    .unwrap();

    let t = now();
    let style_resp =
        mapbox::handle_request(&cfg, "/map-assets/styles/city-default.json", t).unwrap();
    let style: Value = serde_json::from_slice(style_resp.body.as_ref().unwrap()).unwrap();
    let sprites = style["sprite"].as_array().unwrap();
    assert_eq!(sprites.len(), 2);
    let primary = sprites[0]["url"].as_str().unwrap();
    let secondary = sprites[1]["url"].as_str().unwrap();
    assert!(primary.starts_with("/map-assets/sprites/city-default/"));
    assert!(secondary.starts_with("/map-assets/sprites/city-default/"));

    let j2 = mapbox::handle_request(&cfg, &format!("{primary}@2x.json"), t).unwrap();
    assert_eq!(j2.mime_type.as_deref(), Some("application/json"));
    assert_eq!(j2.body.as_deref(), Some(&br#"{"scale":2}"#[..]));

    let p3 = mapbox::handle_request(&cfg, &format!("{primary}@3x.png"), t).unwrap();
    assert_eq!(p3.mime_type.as_deref(), Some("image/png"));
    assert_eq!(p3.body.as_deref(), Some(&b"png3x"[..]));

    let s2 = mapbox::handle_request(&cfg, &format!("{secondary}@2x.json"), t).unwrap();
    assert_eq!(s2.body.as_deref(), Some(&br#"{"secondary":true}"#[..]));

    let bad = mapbox::handle_request(&cfg, &format!("{primary}@5x.png"), t).unwrap_err();
    assert_eq!(bad, ProxyError::user("Unsupported map asset route"));
}

#[test]
fn glyphs_reverse_map_fonts_glyph_font_map_and_local_glyphs_override() {
    let d = TempDir::new("mb_glyphs_both");
    let assets = d.0.join("assets");
    let local_glyphs = d.0.join("local_glyphs");
    std::fs::create_dir_all(assets.join("styles")).unwrap();
    std::fs::create_dir_all(assets.join("fonts/Roboto Regular")).unwrap();
    std::fs::create_dir_all(assets.join("fonts/Noto Sans Regular")).unwrap();
    std::fs::create_dir_all(local_glyphs.join("Ubuntu Regular")).unwrap();

    std::fs::write(
        assets.join("styles/city.json"),
        json!({
            "version": 8,
            "glyphs": "../fonts/{fontstack}/{range}.pbf",
            "sources": {},
            "layers": [
                {"id": "lbl", "type": "symbol", "layout": {"text-font": ["Roboto Regular"]}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        assets.join("fonts/Roboto Regular/0-255.pbf"),
        b"roboto-0-255",
    )
    .unwrap();
    std::fs::write(
        assets.join("fonts/Roboto Regular/256-511.pbf"),
        b"roboto-256-511",
    )
    .unwrap();
    std::fs::write(
        assets.join("fonts/Noto Sans Regular/256-511.pbf"),
        b"noto-256-511",
    )
    .unwrap();
    std::fs::write(
        local_glyphs.join("Ubuntu Regular/0-255.pbf"),
        b"ubuntu-local-0-255",
    )
    .unwrap();

    let cfg = ProxyConfig::from_value(json!({
        "cacheServerPath": d.s("cache"),
        "mapAssetBasePath": "/map-assets",
        "styles": {
            "city-default": {
                "upstreamStyleUrl": format!("file://{}/styles/city.json", assets.display()),
                "allowedSchemes": ["file"],
                "allowedPathPrefixes": [
                    format!("{}/", assets.display()),
                    format!("{}/", local_glyphs.display())
                ],
                "localGlyphs": format!("file://{}/{{fontstack}}/{{range}}.pbf", local_glyphs.display()),
                "glyphFontMap": {
                    "Ubuntu Regular": "Roboto Regular"
                },
                "transforms": [
                    {
                        "op": "mapFonts",
                        "fonts": {
                            "Missing Font": "Ubuntu Regular",
                            "Noto Sans Regular": "Ubuntu Regular",
                            "Roboto Regular": "Ubuntu Regular"
                        }
                    }
                ]
            }
        }
    }))
    .unwrap();

    let t = now();
    let style_resp =
        mapbox::handle_request(&cfg, "/map-assets/styles/city-default.json", t).unwrap();
    let style: Value = serde_json::from_slice(style_resp.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        style["layers"][0]["layout"]["text-font"],
        json!(["Ubuntu Regular"])
    );
    let glyphs_tpl = style["glyphs"].as_str().unwrap();

    // 1. Range present locally -> genuine Ubuntu SDF PBF wins over upstream.
    let local_url = glyphs_tpl
        .replace("{fontstack}", "Ubuntu%20Regular")
        .replace("{range}", "0-255");
    let r_local = mapbox::handle_request(&cfg, &local_url, t).unwrap();
    assert_eq!(r_local.mime_type.as_deref(), Some("application/x-protobuf"));
    assert_eq!(r_local.body.as_deref(), Some(&b"ubuntu-local-0-255"[..]));

    // 2. Range missing locally (256-511) -> seamlessly falls back via glyphFontMap ("Roboto Regular")
    //    ahead of reverse mapFonts order ("Missing Font", "Noto Sans Regular").
    let fallback_url = glyphs_tpl
        .replace("{fontstack}", "Ubuntu%20Regular")
        .replace("{range}", "256-511");
    let r_fallback = mapbox::handle_request(&cfg, &fallback_url, t).unwrap();
    assert_eq!(
        r_fallback.mime_type.as_deref(),
        Some("application/x-protobuf")
    );
    assert_eq!(r_fallback.body.as_deref(), Some(&b"roboto-256-511"[..]));

    // 3. Comma-separated stack still hits local Ubuntu Regular for 0-255.
    let multi_url = glyphs_tpl
        .replace("{fontstack}", "Ubuntu%20Regular,Fallback")
        .replace("{range}", "0-255");
    let r_multi = mapbox::handle_request(&cfg, &multi_url, t).unwrap();
    assert_eq!(r_multi.body.as_deref(), Some(&b"ubuntu-local-0-255"[..]));

    // 4. Traversal in fontstack is still rejected.
    let evil_url = glyphs_tpl
        .replace("{fontstack}", "..%2F..%2Fetc")
        .replace("{range}", "0-255");
    let r_evil = mapbox::handle_request(&cfg, &evil_url, t).unwrap_err();
    assert_eq!(r_evil, ProxyError::user("Upstream URL is not allowed"));
}
