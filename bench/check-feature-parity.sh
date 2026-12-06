#!/usr/bin/env bash
# End-to-end PHP <-> tile-proxy-rs feature parity verification:
#   1. 500-tile warm corpus parity (tile-bench parity)
#   2. Live HTTP upstream + WMS 1.1.1 / 1.3.0 URL & cold->warm cache layout parity
#   3. Live HTTP Mapbox style (all transforms + layer merger + tileBounds),
#      TileJSON, vector tiles, sprites, glyphs, and Fontsource CSS/WOFF2 parity.
#
# Usage:
#   TILE_PROXY_PHP_REPO=/path/to/tile-proxy bench/check-feature-parity.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

PHP_REPO=${TILE_PROXY_PHP_REPO:-$(cd "$ROOT/../tile-proxy" 2>/dev/null && pwd || true)}
PHP_BIN=${PHP_BIN:-php}
TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target}
BIN="$TARGET_DIR/release"

[ -f "$PHP_REPO/classes/Proxy.php" ] || { echo "error: set TILE_PROXY_PHP_REPO to a tile-proxy checkout" >&2; exit 2; }
[ -f "$PHP_REPO/vendor/autoload.php" ] || { echo "error: $PHP_REPO/vendor/autoload.php missing (needed for HTTP/Guzzle parity)" >&2; exit 2; }

cargo build --release --workspace
[ -f bench/corpus/manifest.json ] || "$BIN/tile-bench" corpus --out bench/corpus

TMP=$(mktemp -d "${TMPDIR:-/tmp}/tile_proxy_feature_parity.XXXXXX")
PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null || true; done
  rm -rf "$TMP"
}
trap cleanup EXIT

wait_port() {
  for _ in $(seq 100); do
    (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0
    sleep 0.1
  done
  echo "error: nothing listening on 127.0.0.1:$1" >&2
  return 1
}

# --- 1. Corpus parity (500 tiles + 500 IMS + 100 404 + style + probes + HEAD) ---
echo "== [1/3] 500-tile corpus parity (PHP vs tile-proxy-rs locked)"
PHP_CLI_SERVER_WORKERS=2 TILE_PROXY_PHP_REPO=$PHP_REPO \
  TILE_PROXY_CONFIG="$ROOT/bench/corpus/config.jsonc" \
  "$PHP_BIN" -d opcache.enable_cli=1 -d display_errors=0 -S "127.0.0.1:18181" "$ROOT/bench/php/router.php" \
  >"$TMP/php-corpus.log" 2>&1 &
PIDS+=("$!")
wait_port 18181

"$BIN/tile-proxy-rs" serve --config bench/corpus/config.jsonc --listen "127.0.0.1:18180" \
  >"$TMP/rust-corpus.log" 2>&1 &
PIDS+=("$!")
wait_port 18180

"$BIN/tile-bench" parity --corpus bench/corpus \
  --a "http://127.0.0.1:18181" --b "http://127.0.0.1:18180" \
  --out "$TMP/corpus-parity.json"

kill "${PIDS[@]}" 2>/dev/null || true
PIDS=()

# --- 2 & 3. Mock HTTP/WMS/Mapbox upstream server + PHP vs Rust live parity ---
echo "== [2/3] & [3/3] Live HTTP/WMS & Mapbox Style/TileJSON/Sprite/Glyph/Font parity"
python3 - "$TMP" "$ROOT" "$PHP_REPO" "$PHP_BIN" "$BIN/tile-proxy-rs" <<'PYEOF'
import hashlib, http.server, json, os, shutil, socket, socketserver, subprocess, sys, threading, time, urllib.request, urllib.error

tmp, root, php_repo, php_bin, rust_bin = sys.argv[1:6]

def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

def wait_port(port):
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {port} did not open")

# Generate a valid 8x8 PNG using tile-proxy-rs synth
png_path = os.path.join(tmp, "tile.png")
subprocess.run([rust_bin, "synth", "--z", "14", "--x", "8670", "--y", "5392", "--out", png_path], check=True, stdout=subprocess.DEVNULL)
with open(png_path, "rb") as f:
    PNG_BYTES = f.read()

UP_PORT = free_port()
RECORDED = []

STYLE_DOC = {
    "version": 8,
    "name": "Parity City",
    "sprite": "../sprites/city_sprite",
    "glyphs": "../fonts/{fontstack}/{range}.pbf",
    "metadata": {"custom": "kept", "ol:webfonts": "https://cdn.example/old.css"},
    "sources": {
        "fromTileJson": {
            "type": "vector",
            "attribution": "Source attribution",
            "url": "../tilejson/source.json"
        },
        "directTiles": {
            "type": "vector",
            "tiles": ["../tiles/{z}/{x}/{y}.pbf"]
        }
    },
    "layers": [
        {"id": "bg", "type": "background", "paint": {"background-color": "#eee"}},
        {"id": "remove-me", "type": "symbol"},
        {"id": "RailTrack_1", "type": "line"},
        {"id": "Symbol_Drop", "type": "symbol"},
        {"id": "Symbol_Keep", "type": "symbol", "layout": {"text-font": ["Noto Sans Regular", "sans-serif"]}},
        {"id": "road_a", "type": "line", "source": "fromTileJson", "source-layer": "roads",
         "minzoom": 10, "maxzoom": 22, "layout": {"line-cap": "round"},
         "filter": ["all", ["==", "kind", "road"], ["!has", "bridge"]],
         "paint": {"line-color": "#fff", "line-width": {"base": 2, "stops": [[10, 1], [16, 10]]}}},
        {"id": "road_b", "type": "line", "source": "fromTileJson", "source-layer": "roads",
         "minzoom": 10, "maxzoom": 22, "layout": {"line-cap": "round"},
         "filter": ["all", ["in", "kind", "path", "track"], ["!has", "bridge"]],
         "paint": {"line-color": "#ccc", "line-width": {"base": 2, "stops": [[10, 2], [16, 20]]}}},
        {"id": "Building_fill", "type": "fill", "source": "fromTileJson", "source-layer": "Buildings",
         "paint": {"fill-color": "#ddd", "fill-pattern": "hatch"}}
    ]
}

TILEJSON_DOC = {
    "tilejson": "3.0.0",
    "bounds": [5.0, 47.0, 15.0, 55.0],
    "tiles": ["../tiles/{z}/{x}/{y}.pbf"]
}

class MockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass
    def do_GET(self):
        RECORDED.append(self.path)
        if self.path.startswith("/tiles/") or self.path.startswith("/wms"):
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Content-Length", str(len(PNG_BYTES)))
            self.end_headers()
            self.wfile.write(PNG_BYTES)
        elif self.path == "/vector/styles/city.json":
            b = json.dumps(STYLE_DOC).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        elif self.path == "/vector/tilejson/source.json":
            b = json.dumps(TILEJSON_DOC).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        elif self.path == "/vector/tiles/12/2200/1340.pbf":
            b = b"parity-vector-tile-bytes"
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        elif self.path == "/vector/sprites/city_sprite.json":
            b = b'{"icon":{"width":16,"height":16}}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        elif self.path == "/vector/sprites/city_sprite.png":
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Content-Length", str(len(PNG_BYTES)))
            self.end_headers()
            self.wfile.write(PNG_BYTES)
        elif self.path == "/vector/fonts/Open%20Sans%20Regular/0-255.pbf":
            b = b"parity-glyph-bytes"
            self.send_response(200)
            # Omit Content-Type (tests laxContentTypes: ["application/octet-stream", ""])
            self.send_header("Content-Length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)
        else:
            self.send_response(404)
            self.end_headers()

class ThreadedServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True

srv = ThreadedServer(("127.0.0.1", UP_PORT), MockHandler)
threading.Thread(target=srv.serve_forever, daemon=True).start()

def make_config(cache_dir, mode):
    if mode == "http-tile":
        return {
            "cacheServerPath": cache_dir,
            "ops": [{
                "cacheServerName": "osm",
                "urls": [f"http://127.0.0.1:{UP_PORT}/tiles/{{z}}/{{x}}/{{y}}.png"],
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            }]
        }
    if mode == "wms-111":
        return {
            "cacheServerPath": cache_dir,
            "ops": [{
                "cacheServerName": "wms111",
                "wms": {
                    "url": f"http://127.0.0.1:{UP_PORT}/wms?map=ortho",
                    "layers": "Luftbild_2024",
                    "version": "1.1.1",
                    "srs": "EPSG:3857",
                    "transparent": True,
                    "extraParams": {"BGCOLOR": "0x000000"}
                },
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            }]
        }
    if mode == "wms-130-4326":
        return {
            "cacheServerPath": cache_dir,
            "ops": [{
                "cacheServerName": "wms130",
                "wms": {
                    "url": f"http://127.0.0.1:{UP_PORT}/wms",
                    "layers": "ortho",
                    "version": "1.3.0",
                    "srs": "EPSG:4326",
                    "width": 512,
                    "height": 512
                },
                "mimeType": "image/png",
                "cacheBrowserTtl": 3600,
                "cacheServerTtl": 86400
            }]
        }
    if mode == "mapbox":
        # Pre-seed Fontsource cache files identically for both PHP and Rust
        css = (
            '@import "https://external.example/drop.css";'
            "@font-face {font-family: 'Ubuntu'; font-style: normal; font-weight: 500; "
            "src: url(./files/ubuntu-latin-500-normal.woff2) format('woff2'), url(./files/ubuntu-latin-500-normal.woff) format('woff'); "
            "unicode-range: U+0000-00FF;}"
            "@font-face {font-family: 'Ubuntu'; font-style: normal; font-weight: 500; "
            "src: url(./files/ubuntu-greek-500-normal.woff2) format('woff2'); unicode-range: U+0370-03FF;}"
        )
        for ty, rel, body in [
            ("font-css", "500.css", css.encode()),
            ("font", "files/ubuntu-latin-500-normal.woff2", b"woff2-parity-bytes"),
        ]:
            d = os.path.join(cache_dir, "mapbox-style-proxy", "city-default", ty)
            os.makedirs(d, exist_ok=True)
            url = f"https://cdn.jsdelivr.net/npm/@fontsource/ubuntu@5.2.8/{rel}"
            with open(os.path.join(d, hashlib.sha1(url.encode()).hexdigest()), "wb") as f:
                f.write(body)
        return {
            "cacheServerPath": cache_dir,
            "mapAssetBasePath": "/map-assets",
            "styles": {
                "city-default": {
                    "upstreamStyleUrl": f"http://127.0.0.1:{UP_PORT}/vector/styles/city.json",
                    "allowedSchemes": ["http", "https"],
                    "allowedHosts": ["127.0.0.1", "cdn.jsdelivr.net"],
                    "allowedPathPrefixes": ["/vector/", "/npm/@fontsource/ubuntu@5.2.8/"],
                    "laxContentTypes": ["application/octet-stream", ""],
                    "tileBounds": [10.0, 52.0, 14.0, 53.0],
                    "attribution": "Parity attribution, Darstellung verandert",
                    "webfonts": {
                        "ubuntu": {"version": "5.2.8", "faces": {"600": "500"}, "subsets": ["latin"]}
                    },
                    "transforms": [
                        {"op": "removeLayersById", "ids": ["remove-me"]},
                        {"op": "removeLayersByIdContains", "contains": "RailTrack"},
                        {"op": "removeLayersByIdPrefixExcept", "prefixes": ["Symbol_"], "except": ["Symbol_Keep"]},
                        {"op": "mapFonts", "fonts": {"Noto Sans Regular": "Ubuntu Regular"}},
                        {"op": "setLayerProperties", "selector": {"prefixes": ["Building_"], "types": ["fill"]},
                         "properties": {"paint": {"fill-color": "#123456", "fill-pattern": None}, "minzoom": 13}},
                        {"op": "mergeAdjacentLayers"}
                    ]
                }
            }
        }
    raise ValueError(mode)

def fetch(port, path):
    url = f"http://127.0.0.1:{port}{path}"
    try:
        with urllib.request.urlopen(url, timeout=5) as r:
            return r.status, {k.lower(): v for k, v in r.getheaders()}, r.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()

def run_pair(mode, requests):
    php_cache = os.path.join(tmp, f"{mode}_php_cache")
    rust_cache = os.path.join(tmp, f"{mode}_rust_cache")
    os.makedirs(php_cache, exist_ok=True)
    os.makedirs(rust_cache, exist_ok=True)
    php_cfg = os.path.join(tmp, f"{mode}_php.json")
    rust_cfg = os.path.join(tmp, f"{mode}_rust.json")
    with open(php_cfg, "w") as f: json.dump(make_config(php_cache, mode), f)
    with open(rust_cfg, "w") as f: json.dump(make_config(rust_cache, mode), f)

    php_port, rust_port = free_port(), free_port()
    env = os.environ.copy()
    env["TILE_PROXY_PHP_REPO"] = php_repo
    env["TILE_PROXY_CONFIG"] = php_cfg
    p_php = subprocess.Popen([php_bin, "-d", "display_errors=0", "-S", f"127.0.0.1:{php_port}", os.path.join(root, "bench/php/router.php")],
                             env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    p_rust = subprocess.Popen([rust_bin, "serve", "--config", rust_cfg, "--listen", f"127.0.0.1:{rust_port}", "--allow-loopback-upstream"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_port(php_port)
        wait_port(rust_port)
        results = []
        for req in requests:
            RECORDED.clear()
            ps, ph, pb = fetch(php_port, req)
            php_up = list(RECORDED)
            RECORDED.clear()
            rs, rh, rb = fetch(rust_port, req)
            rust_up = list(RECORDED)

            assert ps == rs, f"[{mode}] {req} status PHP={ps} Rust={rs}"
            p_ct, r_ct = ph.get("content-type"), rh.get("content-type")
            # PHP's SAPI automatically appends `;charset=UTF-8` to `text/*` headers.
            ct_ok = (p_ct == r_ct) or (p_ct == "text/css;charset=UTF-8" and r_ct == "text/css")
            assert ct_ok, f"[{mode}] {req} CT PHP={p_ct} Rust={r_ct}"
            assert ph.get("cache-control") == rh.get("cache-control"), f"[{mode}] {req} CC PHP={ph.get('cache-control')} Rust={rh.get('cache-control')}"
            assert pb == rb, f"[{mode}] {req} body mismatch:\n  PHP : {pb[:300]!r}\n  Rust: {rb[:300]!r}"
            assert php_up == rust_up, f"[{mode}] {req} upstream requests mismatch:\n  PHP : {php_up}\n  Rust: {rust_up}"
            results.append((req, ps, len(pb), php_up))
        # Compare on-disk cache layout files (relative paths + file contents)
        def tree(d):
            out = {}
            for base, _, files in os.walk(d):
                for fn in files:
                    p = os.path.join(base, fn)
                    rel = os.path.relpath(p, d)
                    with open(p, "rb") as f:
                        out[rel] = hashlib.sha256(f.read()).hexdigest()
            return out
        pt, rt = tree(php_cache), tree(rust_cache)
        assert pt == rt, f"[{mode}] on-disk cache layout mismatch:\n  PHP : {pt}\n  Rust: {rt}"
        return results
    finally:
        p_php.terminate(); p_rust.terminate()
        p_php.wait(timeout=3); p_rust.wait(timeout=3)

checks = 0
for mode, reqs in [
    ("http-tile", ["/tile-proxy.php?z=14&x=8670&y=5392", "/tile-proxy.php?z=14&x=8670&y=5392"]),
    ("wms-111", ["/tile-proxy.php?z=18&x=131072&y=131072", "/tile-proxy.php?z=18&x=131072&y=131072"]),
    ("wms-130-4326", ["/tile-proxy.php?z=18&x=131072&y=131072", "/tile-proxy.php?z=18&x=131072&y=131072"]),
]:
    res = run_pair(mode, reqs)
    assert len(res[0][3]) == 1 and len(res[1][3]) == 0, f"[{mode}] expected cold=1 fetch, warm=0 fetches: {res}"
    print(f"  OK {mode:<14} cold+warm byte-exact, upstream URL exact ({res[0][3][0]}), on-disk cache layout exact")
    checks += 2

# First fetch style JSON to discover exact rewritten sprite/glyph URLs, then verify ALL endpoints
mb_base_reqs = [
    "/map-assets/styles/city-default.json",
    "/map-assets/tilejson/city-default/fromTileJson.json",
    "/map-assets/tiles/city-default/fromTileJson/0/12/2200/1340.pbf",
    "/map-assets/tiles/city-default/fromTileJson/0/12/2200/1340.pbf",
    "/map-assets/fonts/city-default/ubuntu/600.css",
    "/map-assets/fonts/city-default/ubuntu/latin-600-normal.woff2",
    "/map-assets/fonts/city-default/unknown/400.css",
]
# Compute exact sprite & glyph paths from upstream URLs
import base64
b64 = lambda s: base64.urlsafe_b64encode(s.encode()).decode().rstrip("=")
sprite_b64 = b64(f"http://127.0.0.1:{UP_PORT}/vector/sprites/city_sprite")
glyph_b64 = b64(f"http://127.0.0.1:{UP_PORT}/vector/fonts/{{fontstack}}/{{range}}.pbf")
mb_base_reqs.extend([
    f"/map-assets/sprites/city-default/{sprite_b64}.json",
    f"/map-assets/sprites/city-default/{sprite_b64}.png",
    f"/map-assets/glyphs/city-default/{glyph_b64}/Open%20Sans%20Regular/0-255.pbf",
])

mb_res = run_pair("mapbox", mb_base_reqs)
for req, status, nbytes, ups in mb_res:
    print(f"  OK mapbox         {status} {nbytes:>5}B  {req}")
    checks += 1

print(f"ALL {checks} LIVE PHP 8.5 <-> tile-proxy-rs FEATURE PARITY CHECKS PASSED BYTE-FOR-BYTE!")
PYEOF
