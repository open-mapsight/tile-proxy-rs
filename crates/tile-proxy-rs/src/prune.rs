//! Port of `CachePruner::prune()`: delete raster cache files whose own mtime
//! (time of the last write, i.e. upstream fetch or checkpoint) is older than
//! the retention, under each tile's lock. A tile's `-.metadata` lock file goes
//! only once no step file is left. The Mapbox asset cache is never touched
//! (its writers do not share raster tile locks); symlinks are skipped, and
//! directories that end up empty are removed.

use crate::lock::FileLock;
use regex::Regex;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static METADATA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)-\.metadata$").unwrap());
static STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)-.*-\d+$").unwrap());

/// Delete raster cache files older than `max_age_seconds` at `now`; returns the
/// number of files deleted.
pub fn prune(cache_server_path: &str, max_age_seconds: i64, now: i64) -> io::Result<u64> {
    if max_age_seconds <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cache retention must be positive",
        ));
    }
    let root = PathBuf::from(cache_server_path.trim_end_matches('/'));
    if !root.is_dir() {
        return Ok(0);
    }
    let cutoff = now - max_age_seconds;
    let mapbox = root.join("mapbox-style-proxy");
    let mut deleted = walk(&root, &mapbox, cutoff)?;
    deleted += prune_directory(&root, cutoff)?;
    Ok(deleted)
}

/// Child-first over every subdirectory: prune it, then try to remove it.
fn walk(dir: &Path, skip: &Path, cutoff: i64) -> io::Result<u64> {
    let Some(entries) = read_dir(dir)? else {
        return Ok(0);
    };
    let mut deleted = 0;
    for entry in entries {
        let path = entry.path();
        if path == skip {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            deleted += walk(&path, skip, cutoff)?;
            deleted += prune_directory(&path, cutoff)?;
            // Non-empty directories and directories in use are left in place.
            let _ = std::fs::remove_dir(&path);
        }
    }
    Ok(deleted)
}

/// `read_dir` that treats a directory removed concurrently as empty.
fn read_dir(dir: &Path) -> io::Result<Option<Vec<std::fs::DirEntry>>> {
    match std::fs::read_dir(dir) {
        Ok(it) => Ok(Some(it.filter_map(Result::ok).collect())),
        Err(_) if !dir.is_dir() => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Default)]
struct Group {
    metadata: Option<PathBuf>,
    steps: Vec<PathBuf>,
}

fn prune_directory(dir: &Path, cutoff: i64) -> io::Result<u64> {
    let Some(entries) = read_dir(dir)? else {
        return Ok(0);
    };
    let mut groups: std::collections::BTreeMap<String, Group> = Default::default();
    for entry in entries {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue; // symlinks and directories
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(c) = METADATA.captures(&name) {
            groups.entry(c[1].to_string()).or_default().metadata = Some(entry.path());
        } else if let Some(c) = STEP.captures(&name) {
            groups
                .entry(c[1].to_string())
                .or_default()
                .steps
                .push(entry.path());
        }
    }
    let mut deleted = 0;
    for group in groups.into_values() {
        if let Some(metadata) = group.metadata {
            deleted += prune_tile(&metadata, &group.steps, cutoff)?;
        }
    }
    Ok(deleted)
}

fn prune_tile(metadata: &Path, steps: &[PathBuf], cutoff: i64) -> io::Result<u64> {
    // Never wait: a tile in use is simply pruned on a later run.
    let Some(_lock) = FileLock::acquire(metadata, 0.0, false)? else {
        return Ok(0);
    };
    let mut deleted = 0;
    let mut has_steps = false;
    for step in steps {
        if is_expired(step, cutoff) {
            delete(step)?;
            deleted += 1;
        } else {
            has_steps = true;
        }
    }
    // A failed request can checkpoint a new namespace after the scan without touching
    // metadata. Recheck the directory under the lock before removing its lock file.
    if !has_steps && is_expired(metadata, cutoff) && !has_steps_on_disk(metadata)? {
        delete(metadata)?;
        deleted += 1;
    }
    Ok(deleted)
}

fn has_steps_on_disk(metadata: &Path) -> io::Result<bool> {
    let name = metadata.file_name().unwrap_or_default().to_string_lossy();
    let y = name.trim_end_matches("-.metadata");
    let dir = metadata.parent().unwrap_or(Path::new("."));
    let Some(entries) = read_dir(dir)? else {
        return Ok(false);
    };
    Ok(entries.iter().any(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        e.file_type().is_ok_and(|t| t.is_file()) && STEP.captures(&n).is_some_and(|c| &c[1] == y)
    }))
}

fn is_expired(path: &Path, cutoff: i64) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() => m.mtime() < cutoff,
        _ => false,
    }
}

fn delete(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("Could not delete cache file \"{}\"", path.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::set_file_times;

    const NOW: i64 = 1_797_000_000;
    const DAY: i64 = 86_400;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("tile_proxy_rs_prune_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn file(&self, rel: &str, age_days: i64) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            let t = NOW - age_days * DAY;
            set_file_times(&p, t, t).unwrap();
            p
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prunes_expired_tiles_and_keeps_fresh_ones() {
        let t = Tmp::new("main");
        // Expired tile: step and metadata go, then the empty directories.
        let old_step = t.file("osm/14/1/2-osm-0", 40);
        let old_meta = t.file("osm/14/1/2-.metadata", 40);
        // Fresh step keeps its (old) metadata lock file.
        let fresh_step = t.file("osm/14/3/4-osm-0", 2);
        let kept_meta = t.file("osm/14/3/4-.metadata", 40);
        // Mixed steps: only the expired one goes.
        let mixed_old = t.file("osm/14/3/5-osm-0", 40);
        let mixed_new = t.file("osm/14/3/5-osm-1", 1);
        t.file("osm/14/3/5-.metadata", 40);
        // Steps without metadata are not a tile group; Mapbox assets are never pruned.
        let orphan = t.file("osm/14/3/6-osm-0", 40);
        let mapbox = t.file("mapbox-style-proxy/base/style/abc", 400);
        let root_old = t.file("7-osm-0", 40);
        t.file("7-.metadata", 40);

        let n = prune(t.0.to_str().unwrap(), 30 * DAY, NOW).unwrap();
        assert_eq!(n, 5);
        assert!(!old_step.exists() && !old_meta.exists());
        assert!(!t.0.join("osm/14/1").exists(), "empty directory removed");
        assert!(fresh_step.exists() && kept_meta.exists());
        assert!(!mixed_old.exists() && mixed_new.exists());
        assert!(orphan.exists() && mapbox.exists());
        assert!(!root_old.exists());
    }

    #[test]
    fn locked_tiles_and_symlinks_are_skipped() {
        let t = Tmp::new("locked");
        let step = t.file("osm/1/1/1-osm-0", 40);
        let meta = t.file("osm/1/1/1-.metadata", 40);
        let target = t.file("target", 40);
        let link = t.0.join("osm/1/1/2-osm-0");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        t.file("osm/1/1/2-.metadata", 40);
        let lock = FileLock::acquire(&meta, 0.0, false).unwrap().unwrap();
        let n = prune(t.0.to_str().unwrap(), 30 * DAY, NOW).unwrap();
        assert!(step.exists() && meta.exists(), "tile in use");
        assert!(link.symlink_metadata().is_ok() && target.exists());
        assert!(
            !t.0.join("osm/1/1/2-.metadata").exists(),
            "no regular step left"
        );
        assert_eq!(n, 1);
        drop(lock);
        assert_eq!(prune(t.0.to_str().unwrap(), 30 * DAY, NOW).unwrap(), 2);
    }

    #[test]
    fn rejects_non_positive_retention_and_ignores_missing_root() {
        assert!(prune("/nonexistent", 0, NOW).is_err());
        assert_eq!(prune("/nonexistent/tile-proxy-rs-test", 1, NOW).unwrap(), 0);
    }
}
