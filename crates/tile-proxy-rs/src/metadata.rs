//! Port of `Metadata.php` + `MetadataScope.php`.
//!
//! The metadata file doubles as the per-tile lock file. It is a PHP
//! `json_encode`d associative array whose keys are built by nested scopes:
//! `Base` wraps everything in scope `''` and `Processor` adds the source's
//! `cacheServerName`, so the 4xx timestamp of source `basemap` is stored under
//! `"|basemap|last4xx"` (and `"|basemap|overlay|last4xx"` inside a merge).

use crate::php;
use serde_json::{Map, Value};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct Metadata {
    path: PathBuf,
    data: Option<Map<String, Value>>,
    dirty: bool,
    loads: u32,
}

impl Metadata {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Metadata {
            path: path.into(),
            data: None,
            dirty: false,
            loads: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How many times the file was read (tests assert the warm path reads it once).
    pub fn load_count(&self) -> u32 {
        self.loads
    }

    /// `Metadata::forceLoadData()`: unreadable or non-array JSON means "empty".
    pub fn force_load(&mut self) {
        self.loads += 1;
        let data = match std::fs::read(&self.path) {
            Err(_) => Map::new(),
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(m)) => m,
                Ok(Value::Array(a)) => {
                    // PHP lists are arrays too; keep their integer keys.
                    a.into_iter()
                        .enumerate()
                        .map(|(i, v)| (i.to_string(), v))
                        .collect()
                }
                _ => Map::new(),
            },
        };
        self.data = Some(data);
    }

    fn data(&mut self) -> &mut Map<String, Value> {
        if self.data.is_none() {
            self.force_load();
        }
        self.data.as_mut().unwrap()
    }

    pub fn get(&mut self, key: &str) -> Option<Value> {
        self.data().get(key).cloned()
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.data().insert(key.to_string(), value);
        self.dirty = true;
    }

    pub fn unset(&mut self, key: &str) {
        self.data().remove(key);
        self.dirty = true;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// `Metadata::save()`: rewrite in place (never rename: this file is the
    /// lock and its inode must stay stable for `FileLock::isCurrentFile()`).
    pub fn save(&mut self) -> io::Result<()> {
        if self.dirty {
            if let Some(data) = &self.data {
                let json = php::json_encode(&Value::Object(data.clone()));
                std::fs::write(&self.path, json)?;
                self.dirty = false;
            }
        }
        Ok(())
    }
}

/// A `MetadataScope`: the fully-qualified key prefix (`"|basemap"`, …).
#[derive(Debug, Clone, PartialEq)]
pub struct Scope(String);

impl Scope {
    /// `new MetadataScope($meta, '')` as created by `Base`.
    pub fn root() -> Self {
        Scope(String::new())
    }

    /// `new MetadataScope($parent, $keyPrefix)`.
    pub fn child(&self, key_prefix: &str) -> Self {
        Scope(format!("{}|{}", self.0, key_prefix))
    }

    pub fn key(&self, key: &str) -> String {
        format!("{}|{}", self.0, key)
    }

    /// `MetadataScope::getLast4xx()` / `getLast5xx()` – only PHP ints count.
    pub fn get_int(&self, meta: &mut Metadata, key: &str) -> Option<i64> {
        match meta.get(&self.key(key)) {
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.as_i64(),
            _ => None,
        }
    }

    pub fn set_int(&self, meta: &mut Metadata, key: &str, value: i64) {
        meta.set(&self.key(key), Value::from(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_keys_match_php_nesting() {
        let base = Scope::root();
        let src = base.child("basemap");
        assert_eq!(src.key("last4xx"), "|basemap|last4xx");
        assert_eq!(
            src.child("overlay").key("last5xx"),
            "|basemap|overlay|last5xx"
        );
    }

    #[test]
    fn missing_or_garbage_metadata_is_empty_and_save_is_lazy() {
        let dir = std::env::temp_dir().join(format!("tp-meta-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("0-.metadata");
        std::fs::write(&path, b"").unwrap();
        let mut m = Metadata::new(&path);
        let s = Scope::root().child("src");
        assert_eq!(s.get_int(&mut m, "last4xx"), None);
        m.save().unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"",
            "clean metadata must not be rewritten"
        );
        s.set_int(&mut m, "last4xx", 1793577600);
        m.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"|src|last4xx":1793577600}"#
        );
        let mut again = Metadata::new(&path);
        assert_eq!(s.get_int(&mut again, "last4xx"), Some(1793577600));
        std::fs::write(&path, b"{not json").unwrap();
        let mut broken = Metadata::new(&path);
        assert_eq!(s.get_int(&mut broken, "last4xx"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
