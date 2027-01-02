//! The PHP tile-proxy configuration, read from the very same JSONC file.
//!
//! Like PHP we keep the decoded document as a dynamic tree (ops, styles and
//! upstreamHttp are read lazily by the handlers), and only pre-compute the root
//! settings every request needs. Load-time validation is limited to things that
//! would make *every* request fail in PHP too, plus path-safety hardening.

use crate::access::RasterAccess;
use crate::budget::BudgetConfig;
use crate::jsonc;
use crate::php;
use serde_json::{Map, Value};
use std::fmt;
use std::path::Path;

pub const DEFAULT_CACHE_LOCK_TIMEOUT: f64 = 2.85;

#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ConfigError {}

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// The full decoded document (`$cfg`).
    pub raw: Value,
    pub cache_server_path: Option<String>,
    /// `cacheLockTimeout`, validated like `FileLock::acquire()` (finite, >= 0).
    pub cache_lock_timeout: f64,
    pub yolo_on_lock_timeout: bool,
    pub prefix_arg_name: Option<String>,
    /// `allowedPrefixes`; `None` when it is not a PHP array.
    pub allowed_prefixes: Option<Vec<Value>>,
    pub default_prefix: Option<String>,
    /// `Utils::mapAssetBasePath()` (`mapAssetBasePath` ?? `publicBasePath`, right-trimmed).
    pub map_asset_base_path: String,
    pub log_errors: bool,
    /// Rust-only `rasterAccess`: zoom and area limits for raster tiles.
    pub raster_access: Option<RasterAccess>,
    /// Rust-only `upstreamBudget`: rate, daily and disk limits for raster upstream fetches.
    pub upstream_budget: Option<BudgetConfig>,
}

impl ProxyConfig {
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            ConfigError(format!(
                "Could not read config file \"{}\": {e}",
                path.display()
            ))
        })?;
        Self::from_jsonc(&text)
    }

    pub fn from_jsonc(text: &str) -> Result<Self, ConfigError> {
        let raw = jsonc::parse(text).map_err(|e| ConfigError(e.to_string()))?;
        Self::from_value(raw)
    }

    pub fn from_value(raw: Value) -> Result<Self, ConfigError> {
        let empty = Map::new();
        let root = raw.as_object().unwrap_or(&empty);

        let cache_server_path = root.get("cacheServerPath").map(php::to_string);

        let cache_lock_timeout = match root.get("cacheLockTimeout") {
            None | Some(Value::Null) => DEFAULT_CACHE_LOCK_TIMEOUT,
            Some(v) => php::to_float(v),
        };
        if !cache_lock_timeout.is_finite() || cache_lock_timeout < 0.0 {
            return Err(ConfigError(
                "Lock timeout must be finite and non-negative".into(),
            ));
        }

        let yolo_on_lock_timeout = matches!(root.get("yoloOnLockTimeout"), Some(Value::Bool(true)));

        let prefix_arg_name = match root.get("prefixArgName") {
            v if php::is_empty(v) => None,
            Some(v) => Some(php::to_string(v)),
            None => None,
        };

        let allowed_prefixes = match root.get("allowedPrefixes") {
            Some(v) if php::is_php_array(v) => Some(
                php::array_values(v)
                    .unwrap_or_default()
                    .into_iter()
                    .cloned()
                    .collect(),
            ),
            _ => None,
        };

        let default_prefix = match root.get("defaultPrefix") {
            None | Some(Value::Null) => None,
            Some(v) => Some(php::to_string(v)),
        };

        let map_asset_base_path = {
            let v = match root.get("mapAssetBasePath") {
                Some(Value::Null) | None => root.get("publicBasePath"),
                other => other,
            };
            let s = v.map(php::to_string).unwrap_or_default();
            s.trim_end_matches('/').to_string()
        };

        let log_errors = matches!(root.get("logErrors"), Some(Value::Bool(true)));
        let raster_access = RasterAccess::from_config(root).map_err(ConfigError)?;
        let upstream_budget = BudgetConfig::from_config(root).map_err(ConfigError)?;

        let cfg = ProxyConfig {
            raw,
            cache_server_path,
            cache_lock_timeout,
            yolo_on_lock_timeout,
            prefix_arg_name,
            allowed_prefixes,
            default_prefix,
            map_asset_base_path,
            log_errors,
            raster_access,
            upstream_budget,
        };
        cfg.validate_paths()?;
        Ok(cfg)
    }

    /// Hardening (not in PHP): prefixes become directory names, so a configured
    /// prefix must be a single safe path segment.
    fn validate_paths(&self) -> Result<(), ConfigError> {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(p) = &self.default_prefix {
            candidates.push(p.clone());
        }
        for v in self.allowed_prefixes.iter().flatten() {
            if let Value::String(s) = v {
                candidates.push(s.clone());
            }
        }
        for p in candidates {
            if !is_safe_segment(&p) {
                return Err(ConfigError(format!(
                    "Prefix \"{p}\" is not a safe cache directory name"
                )));
            }
        }
        if self.has_ops()
            && self
                .cache_server_path
                .as_deref()
                .map(str::is_empty)
                .unwrap_or(true)
        {
            return Err(ConfigError(
                "Raster `ops` are configured but `cacheServerPath` is missing".into(),
            ));
        }
        Ok(())
    }

    pub fn root(&self) -> Option<&Map<String, Value>> {
        self.raw.as_object()
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.root().and_then(|r| r.get(key))
    }

    /// `!empty($cfg['ops'])`
    pub fn has_ops(&self) -> bool {
        !php::is_empty(self.get("ops"))
    }

    /// `!empty($cfg['styles'])`
    pub fn has_styles(&self) -> bool {
        !php::is_empty(self.get("styles"))
    }

    pub fn ops(&self) -> Vec<&Value> {
        self.get("ops")
            .and_then(php::array_values)
            .unwrap_or_default()
    }

    pub fn upstream_http(&self) -> Option<&Value> {
        self.get("upstreamHttp")
    }
}

/// A single path segment without separators or dot-segments.
pub fn is_safe_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    const README_COMBINED: &str = r#"{
    "cacheServerPath": "/var/cache/mapsight-tile-proxy",
    "upstreamHttp": {
        "timeout": 30
    },
    "logErrors": true,

    "ops": [
        {
            "cacheServerName": "base-map",
            "urls": ["https://tile.openstreetmap.org/{z}/{x}/{y}.png"],
            "mimeType": "image/png",
            "cacheBrowserTtl": 3600,
            "cacheServerTtl": 86400
        }
    ],

    "mapAssetBasePath": "/map-assets",
    "styles": {
        "city-default": {
            "upstreamStyleUrl": "https://example.com/styles/base.json",
            "allowedHosts": ["example.com"],
            "allowedPathPrefixes": [
                "/styles/",
                "/tiles/",
                "/sprites/",
                "/fonts/"
            ]
        }
    }
}"#;

    #[test]
    fn parses_readme_combined_config() {
        let cfg = ProxyConfig::from_jsonc(README_COMBINED).unwrap();
        assert_eq!(
            cfg.cache_server_path.as_deref(),
            Some("/var/cache/mapsight-tile-proxy")
        );
        assert_eq!(cfg.cache_lock_timeout, DEFAULT_CACHE_LOCK_TIMEOUT);
        assert!(cfg.log_errors);
        assert!(cfg.has_ops() && cfg.has_styles());
        assert_eq!(cfg.map_asset_base_path, "/map-assets");
        assert_eq!(cfg.ops().len(), 1);
    }

    #[test]
    fn lock_timeout_and_aliases() {
        let cfg = ProxyConfig::from_jsonc(r#"{"cacheServerPath":"/c","cacheLockTimeout":"15","publicBasePath":"/map-assets/","ops":[{}]}"#).unwrap();
        assert_eq!(cfg.cache_lock_timeout, 15.0);
        assert_eq!(cfg.map_asset_base_path, "/map-assets");
        assert!(ProxyConfig::from_jsonc(r#"{"cacheLockTimeout": -1}"#).is_err());
    }

    #[test]
    fn rejects_traversal_prefixes() {
        assert!(ProxyConfig::from_jsonc(r#"{"defaultPrefix": "../evil"}"#).is_err());
        assert!(ProxyConfig::from_jsonc(r#"{"allowedPrefixes": ["ok", "a/b"]}"#).is_err());
        assert!(ProxyConfig::from_jsonc(
            r#"{"allowedPrefixes": ["ok", "style-a"], "defaultPrefix": "ok"}"#
        )
        .is_ok());
    }

    #[test]
    fn empty_prefix_arg_name_is_ignored_like_php_empty() {
        let cfg = ProxyConfig::from_jsonc(r#"{"prefixArgName": "0"}"#).unwrap();
        assert_eq!(cfg.prefix_arg_name, None);
    }
}
