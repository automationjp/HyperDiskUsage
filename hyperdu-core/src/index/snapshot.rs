//! Explicit Linux snapshots backed by the existing exact scanner. No per-file
//! database writes and no watcher claim: a snapshot is always stale.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::{bail, Context, Result};

use super::{DirEntry, DirKey, Freshness, HashMap, Index};

impl Index {
    /// Scan one Linux root using the default physical-size/hardlink semantics.
    /// Refuses cancellation, scan errors, identity aliases and inconsistent
    /// rollups. The returned snapshot is Stale because the scan is not atomic.
    /// No database is changed by this function.
    pub fn scan_snapshot(root: &Path, cancel: Arc<AtomicBool>) -> Result<(DirKey, Self)> {
        let root = root.canonicalize().context("resolve snapshot root")?;
        let before = directory_key(&root)?;
        let options = crate::Options {
            cancel,
            ..Default::default()
        };
        if options.cancel.load(Ordering::Relaxed) {
            bail!("snapshot cancelled");
        }
        let totals = crate::scan_directory(&root, &options)?;
        if options.cancel.load(Ordering::Relaxed) {
            bail!("snapshot cancelled");
        }
        if options.error_count.load(Ordering::Relaxed) != 0 {
            bail!("incomplete scan; snapshot not saved");
        }
        if before != directory_key(&root)? {
            bail!("root identity changed during scan");
        }
        let mut identities = HashMap::with_capacity(totals.len());
        let mut index = Index::new();
        index.entries.reserve(totals.len());
        // Populate subtree totals directly, avoiding one O(depth) rollup per
        // directory. Move the scan's paths into the temporary identity table
        // so even a deep tree only needs one owned copy of each path.
        for (path, stat) in totals {
            if options.cancel.load(Ordering::Relaxed) {
                bail!("snapshot cancelled");
            }
            if !path.starts_with(&root) {
                bail!("scan escaped snapshot root");
            }
            let key = directory_key(&path)?;
            if index
                .entries
                .insert(
                    key,
                    DirEntry {
                        own_bytes: stat.physical,
                        own_files: stat.files,
                        subtree_bytes: stat.physical,
                        subtree_files: stat.files,
                        generation: 1,
                        state: Freshness::Stale,
                    },
                )
                .is_some()
            {
                bail!("directory identity alias; use separate roots for bind mounts");
            }
            identities.insert(path, key);
        }
        if identities.get(&root) != Some(&before) {
            bail!("root missing from scan");
        }
        // The root is present and has no parent. The scan map has now been
        // consumed, so its allocation need not overlap the parent table.
        index.parents.reserve(identities.len() - 1);
        for (path, &key) in &identities {
            if path == &root {
                continue;
            }
            let parent = path
                .parent()
                .and_then(|p| identities.get(p))
                .context("missing snapshot parent")?;
            let child = index.entries[&key];
            let entry = index
                .entries
                .get_mut(parent)
                .context("missing parent entry")?;
            entry.own_bytes = entry
                .own_bytes
                .checked_sub(child.subtree_bytes)
                .context("inconsistent byte totals")?;
            entry.own_files = entry
                .own_files
                .checked_sub(child.subtree_files)
                .context("inconsistent file totals")?;
            index.parents.insert(key, *parent);
        }
        drop(identities);
        index.generation = 1;
        index.validate_loaded()?;
        Ok((before, index))
    }
}

/// Stable directory identity within a mounted filesystem. Does not follow a
/// final symlink; callers canonicalize their explicit root first.
pub(super) fn directory_key(path: &Path) -> Result<DirKey> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !metadata.is_dir() {
        bail!("not a directory: {}", path.display());
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_separates_own_and_descendant_charges_and_keeps_empty_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let branch = root.join("branch");
        let leaf = branch.join("leaf");
        let empty = root.join("empty");
        fs::create_dir_all(&leaf).unwrap();
        fs::create_dir(&empty).unwrap();

        // Measure each file directly so the expected totals do not assume a
        // filesystem block size or reuse the scanner's parent aggregation.
        let write = |dir: &Path, size| {
            let file = dir.join("data");
            fs::write(&file, vec![0x5a; size]).unwrap();
            let metadata = fs::metadata(&file).unwrap();
            if cfg!(all(target_arch = "x86_64", target_env = "musl")) {
                metadata.len()
            } else {
                metadata.blocks() * 512
            }
        };
        let a = write(root, 1025);
        let b = write(&branch, 8193);
        let c = write(&leaf, 16385);

        let (key, index) = Index::scan_snapshot(root, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(key, directory_key(root).unwrap());
        assert_eq!(index.len(), 4);
        let branch_key = directory_key(&branch).unwrap();
        let leaf_key = directory_key(&leaf).unwrap();
        let empty_key = directory_key(&empty).unwrap();
        for (id, parent, own, subtree) in [
            (key, None, (a, 1), (a + b + c, 3)),
            (branch_key, Some(key), (b, 1), (b + c, 2)),
            (leaf_key, Some(branch_key), (c, 1), (c, 1)),
            (empty_key, Some(key), (0, 0), (0, 0)),
        ] {
            let entry = index.get(id).unwrap();
            assert_eq!(index.parent_of(id), parent);
            assert_eq!((entry.own_bytes, entry.own_files), own);
            assert_eq!((entry.subtree_bytes, entry.subtree_files), subtree);
            assert_eq!(entry.state, Freshness::Stale);
        }
    }
}
