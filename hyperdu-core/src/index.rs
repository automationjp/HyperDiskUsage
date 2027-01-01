//! Directory-level aggregates for the persistent index (#16).
//!
//! The point of an index is to answer "how big is this tree" *without walking
//! it*. The previous attempt (`incremental.rs`) stored one record per file and
//! still walked the tree to detect changes, which measured 11x slower than
//! simply scanning -- walking in order to avoid walking. See
//! `docs/design/persistent-index.md`.
//!
//! So this stores aggregates per directory, keyed by inode:
//!
//!   * `subtree_bytes` means reading the root's single entry answers the whole
//!     question. That is what "not walking" actually means here.
//!   * The key is `(dev, ino)` rather than a path string, so a rename does not
//!     invalidate the entry and paths are not duplicated across every key.
//!   * Freshness is carried explicitly, because the worst outcome is a caller
//!     believing a stale total.
//!
//! The aggregates, their propagation and their storage are settled here. What
//! is not here is inotify: keeping an index fresh without walking needs a
//! resident process, and whether that is acceptable is a product decision the
//! design document deliberately leaves open. Until then the index is loaded,
//! updated by an explicit scan, and saved -- which is useful on its own and
//! commits to nothing.

mod atomic_save;
#[cfg(target_os = "linux")]
mod snapshot;

use ahash::AHashMap as HashMap;

/// Identity of a directory, stable across renames.
pub type DirKey = (u64, u64);

/// How much a caller may trust an entry.
///
/// Carried per entry rather than per index: a watch limit or a queue overflow
/// invalidates one subtree, not the whole tree, and dropping the rest would
/// throw away work that is still good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Watched continuously since the last scan; no events were missed.
    Fresh,
    /// Scanned once, but events may have been missed since -- the watcher was
    /// not running, hit its limit, or overflowed its queue.
    Stale,
    /// Never scanned. Distinct from `Stale`: there is no number to show.
    Unknown,
}

/// Aggregates for one directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    /// Files directly in this directory, not counting subdirectories.
    pub own_bytes: u64,
    pub own_files: u64,
    /// This directory plus everything under it. Reading the root's value
    /// answers the whole question.
    pub subtree_bytes: u64,
    pub subtree_files: u64,
    /// Bumped on every update, so a propagation pass can tell "already applied"
    /// from "not yet" and a diff is not added to an ancestor twice.
    pub generation: u64,
    pub state: Freshness,
}

impl Default for DirEntry {
    fn default() -> Self {
        Self {
            own_bytes: 0,
            own_files: 0,
            subtree_bytes: 0,
            subtree_files: 0,
            generation: 0,
            state: Freshness::Unknown,
        }
    }
}

/// Directory aggregates plus the parent links needed to propagate a change.
#[derive(Debug, Default)]
pub struct Index {
    entries: HashMap<DirKey, DirEntry>,
    /// Child -> parent. Held separately from `DirEntry` so an entry can be
    /// updated without touching the tree shape.
    parents: HashMap<DirKey, DirKey>,
    generation: u64,
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: DirKey) -> Option<&DirEntry> {
        self.entries.get(&key)
    }

    pub fn parent_of(&self, key: DirKey) -> Option<DirKey> {
        self.parents.get(&key).copied()
    }

    /// Record a directory's own contents, and propagate the change upwards.
    ///
    /// Propagation applies the *difference* rather than recomputing, so an
    /// update costs the depth of the directory instead of the size of the tree.
    /// That is the whole point: without it, one changed file would mean
    /// re-summing everything above it.
    pub fn set_own(&mut self, key: DirKey, own_bytes: u64, own_files: u64) {
        self.generation = self.generation.saturating_add(1);
        let gen = self.generation;

        let entry = self.entries.entry(key).or_default();
        let d_bytes = own_bytes as i128 - entry.own_bytes as i128;
        let d_files = own_files as i128 - entry.own_files as i128;

        // With no descendant charges, a replacement needs no signed
        // accumulator or clamping. This includes newly measured entries.
        if entry.subtree_bytes == entry.own_bytes && entry.subtree_files == entry.own_files {
            entry.subtree_bytes = own_bytes;
            entry.subtree_files = own_files;
        } else {
            entry.subtree_bytes = apply_delta(entry.subtree_bytes, d_bytes);
            entry.subtree_files = apply_delta(entry.subtree_files, d_files);
        }
        entry.own_bytes = own_bytes;
        entry.own_files = own_files;
        entry.generation = gen;
        // Measuring own files cannot recover changes lost in descendants. A
        // stale subtree is restored only by rebuilding it, not by one delta.
        if entry.state != Freshness::Stale {
            entry.state = Freshness::Fresh;
        }

        self.propagate(key, d_bytes, d_files);
    }

    /// Attach `child` under `parent`, moving the child's subtree totals with it.
    ///
    /// Used both when a directory is first seen and when it is renamed into a
    /// different parent. A rename must not lose the subtree's bytes, and must
    /// not leave them counted under the old parent.
    pub fn link(&mut self, child: DirKey, parent: DirKey) {
        let old_parent = self.parents.get(&child).copied();
        if old_parent == Some(parent) {
            return;
        }
        let (bytes, files) = match self.entries.get(&child) {
            Some(e) => (e.subtree_bytes as i128, e.subtree_files as i128),
            None => (0, 0),
        };

        self.generation = self.generation.saturating_add(1);

        // Take the subtree away from the old parent before giving it to the new
        // one, or the bytes exist in two places at once.
        if let Some(old) = old_parent {
            self.propagate_from(child, old, -bytes, -files, false);
        }
        self.parents.insert(child, parent);
        self.entries.entry(parent).or_default();
        self.propagate_from(child, parent, bytes, files, old_parent.is_some());
        if self.entries.get(&child).map(|e| e.state) != Some(Freshness::Fresh) {
            self.invalidate_ancestors(child);
        }
    }

    /// Remove a directory and take its subtree out of its ancestors' totals.
    pub fn remove(&mut self, key: DirKey) {
        let Some(entry) = self.entries.remove(&key) else {
            return;
        };
        self.generation = self.generation.saturating_add(1);
        let bytes = entry.subtree_bytes as i128;
        let files = entry.subtree_files as i128;
        self.propagate(key, -bytes, -files);
        self.parents.remove(&key);
    }

    /// Mark a subtree as no longer trustworthy.
    ///
    /// Called when a watch could not be established, or when the kernel dropped
    /// events. The numbers are kept -- a stale total is more useful than none,
    /// as long as the caller is told which it is.
    pub fn mark_stale(&mut self, key: DirKey) {
        use std::collections::hash_map::Entry;

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.state = Freshness::Stale;
        }
        self.invalidate_ancestors(key);
        // A leaf (or an unlinked, missing key) needs no scratch storage.
        if !self.parents.values().any(|&parent| parent == key) {
            return;
        }

        // A child's parent chain is unique. Cache whether it reaches key,
        // borrowing only internal nodes instead of building lists of children.
        // Freshness itself cannot answer this: an ancestor or unrelated branch
        // can already be stale.
        let mut in_subtree = HashMap::default();
        in_subtree.insert(&key, true);
        let mut path = Vec::new();
        for (child, parent) in &self.parents {
            path.clear();
            let mut cursor = parent;
            let reaches_key = loop {
                match in_subtree.entry(cursor) {
                    Entry::Occupied(entry) => break *entry.get(),
                    Entry::Vacant(entry) => {
                        // Revisiting this node before finding key means a
                        // disjoint cycle. Leave the whole path false then.
                        entry.insert(false);
                        path.push(cursor);
                        let Some(next) = self.parents.get(cursor) else {
                            break false;
                        };
                        cursor = next;
                    }
                }
            };
            if reaches_key {
                for &ancestor in &path {
                    in_subtree.insert(ancestor, true);
                }
                if let Some(entry) = self.entries.get_mut(child) {
                    entry.state = Freshness::Stale;
                }
            }
        }
    }

    /// Ancestors contain the invalidated total; siblings themselves do not.
    fn invalidate_ancestors(&mut self, key: DirKey) {
        let mut current = key;
        for _ in 0..=self.parents.len() {
            let Some(&parent) = self.parents.get(&current) else {
                break;
            };
            if let Some(entry) = self.entries.get_mut(&parent) {
                entry.state = Freshness::Stale;
            }
            current = parent;
        }
    }

    /// Total for a subtree, with the freshness the caller must respect.
    ///
    /// Returns `None` for a directory the index has never seen, so a missing
    /// entry cannot be mistaken for an empty one.
    pub fn subtree_total(&self, key: DirKey) -> Option<(u64, u64, Freshness)> {
        self.entries
            .get(&key)
            .map(|e| (e.subtree_bytes, e.subtree_files, e.state))
    }

    /// Add a delta to every ancestor of `from`, excluding `from` itself.
    fn propagate(&mut self, from: DirKey, d_bytes: i128, d_files: i128) {
        if d_bytes == 0 && d_files == 0 {
            return;
        }
        if let Some(&parent) = self.parents.get(&from) {
            self.propagate_from(from, parent, d_bytes, d_files, false);
        }
    }

    /// Apply a delta once per ancestor, even if the input contains a cycle.
    /// A new generation identifies visited entries without allocating a set.
    /// A move's second pass must also update shared ancestors already touched
    /// by the subtraction. Use independent marks then and after saturation.
    #[inline]
    fn propagate_from(
        &mut self,
        from: DirKey,
        current: DirKey,
        d_bytes: i128,
        d_files: i128,
        second_pass: bool,
    ) {
        if d_bytes == 0 && d_files == 0 {
            return;
        }
        let gen = self.generation;
        if second_pass || gen == u64::MAX {
            let mut seen = ahash::AHashSet::default();
            self.walk_delta(from, current, d_bytes, d_files, |key, _| seen.insert(key));
        } else {
            self.walk_delta(from, current, d_bytes, d_files, |_, last| last != gen);
        }
    }

    #[inline]
    fn walk_delta(
        &mut self,
        from: DirKey,
        mut current: DirKey,
        d_bytes: i128,
        d_files: i128,
        mut first_visit: impl FnMut(DirKey, u64) -> bool,
    ) {
        let gen = self.generation;
        while current != from {
            let entry = self.entries.entry(current).or_default();
            if !first_visit(current, entry.generation) {
                break;
            }
            entry.subtree_bytes = apply_delta(entry.subtree_bytes, d_bytes);
            entry.subtree_files = apply_delta(entry.subtree_files, d_files);
            entry.generation = gen;

            let Some(&parent) = self.parents.get(&current) else {
                break;
            };
            current = parent;
        }
    }
}

// --- persistence -------------------------------------------------------------

/// Identifies the file and its layout. A future format bumps the version rather
/// than reusing this, so an old index is refused instead of misread.
const MAGIC: &[u8; 8] = b"HDUIDX01";
const FORMAT_VERSION: u32 = 1;

/// Bytes per entry on disk, excluding the parent key that follows it: seven u64
/// fields, then the state byte padded out to keep the next field 8-byte
/// aligned. The parent adds 16 more, so an entry occupies 80 bytes in total.
const ENTRY_BYTES: usize = 8 * 7 + 8;
/// Bound the encoder to 80 KiB of records plus the 20-byte version 1 header.
const SAVE_BLOCK_ENTRIES: usize = 1024;

impl Freshness {
    fn to_byte(self) -> u8 {
        match self {
            Freshness::Fresh => 0,
            Freshness::Stale => 1,
            Freshness::Unknown => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Freshness::Fresh),
            1 => Some(Freshness::Stale),
            2 => Some(Freshness::Unknown),
            _ => None,
        }
    }
}

impl Index {
    /// Write the index to `path`.
    ///
    /// Written to a temporary file and renamed, so a crash midway leaves the
    /// previous index intact rather than a half-written one. A truncated index
    /// would be read as "these directories are smaller than they are", which is
    /// worse than having no index at all.
    ///
    /// Returns [`std::io::ErrorKind::InvalidData`] without replacing the file
    /// if a stored directory still points to a removed parent. Reparent or
    /// remove the remaining children before saving.
    ///
    /// Where the file belongs is a product decision the design document leaves
    /// open, so the caller supplies the path.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        use std::io::Write;
        atomic_save::write(path, |file| {
            self.write_blocks(|block| file.write_all(block))
        })
    }

    fn write_blocks(
        &self,
        mut write: impl FnMut(&[u8]) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let rows = self.entries.len().min(SAVE_BLOCK_ENTRIES);
        let mut buf = Vec::with_capacity(20 + rows * (ENTRY_BYTES + 16));
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        buf.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());

        // The first block includes the header even when there are no entries.
        // Further blocks are just records, with no framing on disk.
        let mut entries = self.entries.iter();
        loop {
            for (key, e) in entries.by_ref().take(SAVE_BLOCK_ENTRIES) {
                buf.extend_from_slice(&key.0.to_le_bytes());
                buf.extend_from_slice(&key.1.to_le_bytes());
                buf.extend_from_slice(&e.own_bytes.to_le_bytes());
                buf.extend_from_slice(&e.own_files.to_le_bytes());
                buf.extend_from_slice(&e.subtree_bytes.to_le_bytes());
                buf.extend_from_slice(&e.subtree_files.to_le_bytes());
                buf.extend_from_slice(&e.generation.to_le_bytes());
                // Check only links that reach disk. A child can be linked
                // before its first measurement and have no row to serialize.
                let (pdev, pino) = match self.parents.get(key) {
                    Some(parent) if !self.entries.contains_key(parent) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "cannot save hyperdu index with a missing parent",
                        ));
                    }
                    Some(&parent) => parent,
                    None => (0, 0),
                };
                buf.push(e.state.to_byte());
                buf.extend_from_slice(&[0u8; 7]); // padding
                buf.extend_from_slice(&pdev.to_le_bytes());
                buf.extend_from_slice(&pino.to_le_bytes());
            }
            write(&buf)?;
            if entries.len() == 0 {
                return Ok(());
            }
            buf.clear();
        }
    }

    /// Read an index written by [`Index::save`].
    ///
    /// Refuses anything it does not recognise -- wrong magic, wrong version,
    /// truncated, or an entry count that does not match the bytes present --
    /// rather than returning what it managed to read. A partial index reports
    /// directories as smaller than they are while looking complete.
    pub fn load(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        Self::read_from(file, meta.is_file().then_some(meta.len()))
    }

    fn read_from(mut reader: impl std::io::Read, len: Option<u64>) -> std::io::Result<Self> {
        use std::io::{Error, ErrorKind};

        let bad = |msg: &str| Error::new(ErrorKind::InvalidData, msg.to_string());
        let truncated = |e: Error| match e.kind() {
            ErrorKind::UnexpectedEof => bad("truncated hyperdu index"),
            _ => e,
        };
        let mut bytes = [0; 20];
        reader.read_exact(&mut bytes).map_err(truncated)?;
        if &bytes[0..8] != MAGIC {
            return Err(bad("not a hyperdu index"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(bad(&format!(
                "index format version {version}, expected {FORMAT_VERSION}"
            )));
        }
        let count = usize::try_from(u64::from_le_bytes(bytes[12..20].try_into().unwrap()))
            .map_err(|_| bad("entry count overflows"))?;

        let want = 20usize
            .checked_add(
                count
                    .checked_mul(ENTRY_BYTES + 16)
                    .ok_or_else(|| bad("entry count overflows"))?,
            )
            .ok_or_else(|| bad("entry count overflows"))?;
        if let Some(actual) = len {
            if actual != want as u64 {
                return Err(bad(&format!(
                    "index is {actual} bytes, expected {want} for {count} entries"
                )));
            }
        }

        let mut ix = Index::new();
        // Bound the initial reservation even for sparse files; a stream
        // without a known length may only claim space as records arrive.
        if len.is_some() {
            let initial = count.min(1 << 20);
            ix.entries.reserve(initial);
            ix.parents.reserve(initial.saturating_sub(1));
        }
        let mut max_generation = 0u64;
        const ROW: usize = ENTRY_BYTES + 16;
        let mut block = vec![0; count.min(SAVE_BLOCK_ENTRIES) * ROW];
        let mut remaining = count;
        while remaining > 0 {
            let rows = remaining.min(SAVE_BLOCK_ENTRIES);
            let chunk = &mut block[..rows * ROW];
            reader.read_exact(chunk).map_err(truncated)?;
            remaining -= rows;
            for row in chunk.chunks_exact(ROW) {
                let u = |off: usize| -> u64 {
                    u64::from_le_bytes(row[off..off + 8].try_into().unwrap())
                };
                // Layout, in the order `save` writes it: dev, ino, own_bytes,
                // own_files, subtree_bytes, subtree_files, generation (7 u64s),
                // then the state byte with padding, then the parent's dev and ino.
                let key = (u(0), u(8));
                let state =
                    Freshness::from_byte(row[56]).ok_or_else(|| bad("unknown freshness value"))?;
                let entry = DirEntry {
                    own_bytes: u(16),
                    own_files: u(24),
                    subtree_bytes: u(32),
                    subtree_files: u(40),
                    generation: u(48),
                    // No watcher covered the time between save and reload.
                    state: match state {
                        Freshness::Fresh => Freshness::Stale,
                        other => other,
                    },
                };
                max_generation = max_generation.max(entry.generation);
                if key == (0, 0) || ix.entries.insert(key, entry).is_some() {
                    return Err(bad("invalid or duplicate directory identity"));
                }

                let parent = (u(64), u(72));
                // (0, 0) is the sentinel for "no parent recorded"; a real inode
                // pair never has both halves zero.
                if parent != (0, 0) {
                    ix.parents.insert(key, parent);
                }
            }
        }
        drop(block);
        // A writer could have appended data after metadata() or the source
        // could be a stream. Do not accept an extra record or trailing byte.
        match reader.read_exact(&mut [0]) {
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => {}
            Err(err) => return Err(err),
            Ok(()) => return Err(bad("trailing bytes in hyperdu index")),
        }
        // Continue numbering above anything already stored, so an update after
        // a reload cannot reuse a generation.
        ix.generation = max_generation;
        ix.validate_loaded()?;
        Ok(ix)
    }

    fn validate_loaded(&mut self) -> std::io::Result<()> {
        self.resolve_totals::<false>()
    }

    // A snapshot starts with direct charges in both fields. On load the
    // saved totals must instead be verified, never silently recomputed.
    fn resolve_totals<const POPULATE: bool>(&mut self) -> std::io::Result<()> {
        let bad =
            || std::io::Error::new(std::io::ErrorKind::InvalidData, "inconsistent index tree");
        // Only internal nodes need scratch space. A completed child can walk
        // straight up the tree until it encounters an unfinished sibling.
        #[derive(Default)]
        struct Pending {
            children: usize,
            bytes: u64,
            files: u64,
        }
        let mut pending = HashMap::<DirKey, Pending>::default();
        for (&child, &parent) in &self.parents {
            if child == parent || !self.entries.contains_key(&child) {
                return Err(bad());
            }
            pending.entry(parent).or_default().children += 1;
        }

        let mut visited = 0;
        for (&leaf, entry) in &self.entries {
            // Keep completed nodes in the table: they must not become new
            // leaves if iteration reaches them after their last child.
            if pending.contains_key(&leaf) {
                continue;
            }
            let mut key = leaf;
            let mut entry = entry;
            let mut bytes = entry.own_bytes;
            let mut files = entry.own_files;
            loop {
                if !POPULATE && (bytes, files) != (entry.subtree_bytes, entry.subtree_files) {
                    return Err(bad());
                }
                visited += 1;
                let Some(&parent) = self.parents.get(&key) else {
                    break;
                };
                let p = pending.get_mut(&parent).ok_or_else(bad)?;
                p.bytes = p.bytes.checked_add(bytes).ok_or_else(bad)?;
                p.files = p.files.checked_add(files).ok_or_else(bad)?;
                p.children -= 1;
                if p.children != 0 {
                    break;
                }
                key = parent;
                entry = self.entries.get(&key).ok_or_else(bad)?;
                bytes = p.bytes.checked_add(entry.own_bytes).ok_or_else(bad)?;
                files = p.files.checked_add(entry.own_files).ok_or_else(bad)?;
                if POPULATE {
                    p.bytes = bytes;
                    p.files = files;
                }
            }
        }
        // A cycle, including a zero-byte cycle with valid local totals,
        // cannot finish all its children.
        if visited != self.entries.len() {
            return Err(bad());
        }
        if POPULATE {
            for (key, node) in pending {
                let entry = self.entries.get_mut(&key).ok_or_else(bad)?;
                entry.subtree_bytes = node.bytes;
                entry.subtree_files = node.files;
            }
        }
        Ok(())
    }
}

/// Apply a signed delta to an unsigned total, clamping at zero.
///
/// A negative result means the index and the filesystem disagree -- a file
/// removed twice, or an entry rebuilt without its ancestors. Clamping keeps a
/// wrong total from becoming an absurd one: a u64 wrapping to 18 exabytes is
/// harder to recognise as a bug than a number that is merely too small.
fn apply_delta(total: u64, delta: i128) -> u64 {
    let next = total as i128 + delta;
    if next < 0 {
        0
    } else {
        next.min(u64::MAX as i128) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: DirKey = (1, 1);
    const A: DirKey = (1, 10);
    const B: DirKey = (1, 11);
    const C: DirKey = (1, 12);

    /// root -> a -> b, plus root -> c
    fn tree() -> Index {
        let mut ix = Index::new();
        ix.link(A, ROOT);
        ix.link(B, A);
        ix.link(C, ROOT);
        ix
    }

    #[test]
    fn a_directorys_own_bytes_reach_the_root() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        assert_eq!(ix.get(B).unwrap().subtree_bytes, 1000);
        assert_eq!(ix.get(A).unwrap().subtree_bytes, 1000);
        assert_eq!(
            ix.get(ROOT).unwrap().subtree_bytes,
            1000,
            "reading the root alone must answer the whole question"
        );
    }

    #[test]
    fn siblings_both_count_towards_the_root() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.set_own(C, 500, 1);
        assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 1500);
        assert_eq!(ix.get(ROOT).unwrap().subtree_files, 3);
        assert_eq!(
            ix.get(A).unwrap().subtree_bytes,
            1000,
            "C is not under A, so it must not appear there"
        );
    }

    #[test]
    fn an_update_applies_the_difference_not_the_new_value() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.set_own(B, 1500, 3);
        assert_eq!(
            ix.get(ROOT).unwrap().subtree_bytes,
            1500,
            "adding the new value again would give 2500"
        );
        assert_eq!(ix.get(ROOT).unwrap().subtree_files, 3);
    }

    #[test]
    fn a_shrinking_directory_reduces_its_ancestors() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.set_own(B, 400, 1);
        assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 400);
    }

    #[test]
    fn setting_the_same_value_twice_changes_nothing() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        let before = ix.get(ROOT).unwrap().subtree_bytes;
        ix.set_own(B, 1000, 2);
        assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, before);
    }

    #[test]
    fn removing_a_directory_takes_its_bytes_with_it() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.set_own(C, 500, 1);
        ix.remove(B);
        assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 500);
        assert!(ix.get(B).is_none());
    }

    #[test]
    fn a_rename_moves_the_subtree_rather_than_duplicating_it() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        assert_eq!(ix.get(A).unwrap().subtree_bytes, 1000);

        // mv a/b c/b
        ix.link(B, C);

        assert_eq!(ix.get(A).unwrap().subtree_bytes, 0, "left the old parent");
        assert_eq!(ix.get(C).unwrap().subtree_bytes, 1000, "arrived at the new");
        assert_eq!(
            ix.get(ROOT).unwrap().subtree_bytes,
            1000,
            "the total is unchanged: the bytes moved, they did not multiply"
        );
    }

    #[test]
    fn relinking_to_the_same_parent_is_a_no_op() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.link(B, A);
        assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 1000);
    }

    #[test]
    fn a_new_directory_starts_unknown_not_empty() {
        let ix = Index::new();
        assert_eq!(
            ix.subtree_total(A),
            None,
            "a missing entry must not read as zero bytes"
        );
    }

    #[test]
    fn a_measured_directory_is_fresh() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        assert_eq!(ix.get(B).unwrap().state, Freshness::Fresh);
    }

    #[test]
    fn marking_stale_covers_the_whole_subtree() {
        let mut ix = tree();
        ix.set_own(A, 10, 1);
        ix.set_own(B, 1000, 2);
        ix.set_own(C, 500, 1);
        ix.mark_stale(A);
        assert_eq!(ix.get(A).unwrap().state, Freshness::Stale);
        assert_eq!(
            ix.get(B).unwrap().state,
            Freshness::Stale,
            "a dropped event under A invalidates B too"
        );
        assert_eq!(
            ix.get(C).unwrap().state,
            Freshness::Fresh,
            "C is not under A and stays usable"
        );
    }

    #[test]
    fn a_stale_total_is_still_returned_with_its_state() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.mark_stale(B);
        let (bytes, _, state) = ix.subtree_total(B).expect("entry exists");
        assert_eq!(bytes, 1000, "a stale number beats no number");
        assert_eq!(state, Freshness::Stale, "as long as the caller is told");
    }

    fn assert_mark_stale(mut ix: Index, key: DirKey, affected: &[DirKey]) {
        let mut expected = ix.entries.clone();
        for dir in affected {
            expected.get_mut(dir).unwrap().state = Freshness::Stale;
        }
        let parents = ix.parents.clone();
        let generation = ix.generation;
        for _ in 0..2 {
            ix.mark_stale(key);
            assert_eq!(ix.entries, expected);
            assert_eq!(ix.parents, parents);
            assert_eq!(ix.generation, generation);
        }
    }

    #[test]
    fn marking_a_leaf_keeps_siblings_and_preserves_totals() {
        let mut ix = Index::new();
        for key in [ROOT, A, B, C] {
            ix.set_own(key, key.1, 1);
        }
        ix.link(A, ROOT);
        ix.link(B, A);
        ix.link(C, A);
        assert_mark_stale(ix, B, &[B, A, ROOT]);
    }

    #[test]
    fn missing_keys_are_not_inserted_but_their_children_are_reached() {
        let mut ix = wide_index(2);
        let missing = (2, 1);
        ix.set_own(B, 100, 1);
        ix.link(B, missing);
        ix.remove(missing);
        assert_eq!(ix.parent_of(B), Some(missing));
        assert_mark_stale(ix, missing, &[B]);
        assert_mark_stale(wide_index(2), A, &[]);
    }

    #[test]
    fn cycles_with_branches_distinguish_ancestors_from_descendants() {
        let branch = (2, 1);
        let sibling = (2, 2);
        let unrelated = (2, 3);
        for (key, affected) in [
            (A, &[ROOT, A, B, C, branch, sibling][..]),
            (C, &[ROOT, A, B, C, branch][..]),
        ] {
            let mut ix = Index::new();
            for dir in [ROOT, A, B, C, branch, sibling, unrelated] {
                ix.set_own(dir, 0, 0);
            }
            ix.link(ROOT, A);
            ix.link(A, B);
            ix.link(B, ROOT);
            ix.link(C, B);
            ix.link(branch, C);
            ix.link(sibling, A);
            ix.link(unrelated, unrelated);
            assert_mark_stale(ix, key, affected);
        }
    }

    #[test]
    fn marking_a_self_parent_reaches_its_descendants_only() {
        let mut ix = Index::new();
        for dir in [ROOT, A, B, C] {
            ix.set_own(dir, 0, 0);
        }
        ix.link(A, A);
        ix.link(B, A);
        ix.link(C, B);
        assert_mark_stale(ix, A, &[A, B, C]);
    }

    #[test]
    fn a_parent_cycle_does_not_hang() {
        let mut ix = Index::new();
        ix.link(A, B);
        ix.link(B, A);
        ix.set_own(A, 100, 1);
        assert_eq!(ix.get(A).unwrap().subtree_bytes, 100);
        assert_eq!(ix.get(B).unwrap().subtree_bytes, 100);
        ix.link(C, A);
        ix.set_own(C, 25, 2);
        for key in [A, B] {
            let row = ix.get(key).unwrap();
            assert_eq!((row.subtree_bytes, row.subtree_files), (125, 3));
        }
    }

    #[test]
    fn a_self_parent_does_not_hang() {
        let mut ix = Index::new();
        ix.link(A, A);
        ix.set_own(A, 100, 1);
        assert_eq!(ix.get(A).unwrap().subtree_bytes, 100);
    }

    #[test]
    fn a_delta_below_zero_clamps_rather_than_wrapping() {
        assert_eq!(apply_delta(100, -500), 0, "18 exabytes would be worse");
        assert_eq!(apply_delta(100, -100), 0);
        assert_eq!(apply_delta(100, 50), 150);
    }

    #[test]
    fn deep_nesting_still_reaches_the_root() {
        let mut ix = Index::new();
        let depth = 1024u64;
        for i in 1..=depth {
            ix.link((1, i + 1), (1, i));
        }
        ix.set_own((1, depth + 1), 777, 1);
        assert_eq!(
            ix.get((1, 1)).unwrap().subtree_bytes,
            777,
            "propagation must cover realistic nesting"
        );
    }

    #[test]
    fn moving_a_subtree_updates_shared_ancestors_even_at_saturation() {
        for initial in [0, u64::MAX - 1] {
            let mut ix = Index::new();
            ix.generation = initial;
            ix.link(A, ROOT);
            ix.link(B, ROOT);
            ix.set_own(C, 500, 1);
            ix.link(C, A);
            ix.link(C, B);
            assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 500);
            assert_eq!(ix.get(A).unwrap().subtree_bytes, 0);
            assert_eq!(ix.get(B).unwrap().subtree_bytes, 500);
            ix.set_own(C, 42, 1);
            assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 42);
            ix.remove(C);
            assert_eq!(ix.get(ROOT).unwrap().subtree_bytes, 0);
        }
    }

    // --- persistence ---------------------------------------------------------

    fn temp_index_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("index.bin");
        (dir, path)
    }

    fn wide_index(children: usize) -> Index {
        let mut ix = Index::new();
        ix.set_own(ROOT, 17, 1);
        for ino in 1..=children as u64 {
            ix.set_own((2, ino), 4096 * ino, 1);
            ix.link((2, ino), ROOT);
        }
        ix
    }

    #[test]
    fn snapshot_blocks_keep_the_v1_layout_and_round_trip_across_boundaries() {
        let full = 80 * SAVE_BLOCK_ENTRIES;
        for (ix, expected) in [
            (Index::new(), vec![20]),
            (wide_index(SAVE_BLOCK_ENTRIES - 1), vec![20 + full]),
            (
                wide_index(2 * SAVE_BLOCK_ENTRIES),
                vec![20 + full, full, 80],
            ),
        ] {
            let mut sizes = Vec::new();
            ix.write_blocks(|block| {
                sizes.push(block.len());
                Ok(())
            })
            .unwrap();
            assert_eq!(sizes, expected);

            let (_dir, path) = temp_index_path();
            ix.save(&path).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(&bytes[..8], b"HDUIDX01");
            assert_eq!(&bytes[8..12], &1u32.to_le_bytes());
            assert_eq!(&bytes[12..20], &(ix.len() as u64).to_le_bytes());
            assert_eq!(bytes.len(), 20 + ix.len() * 80);
            for row in bytes[20..].chunks_exact(80) {
                assert_eq!(&row[57..64], &[0; 7]);
            }
            let loaded = Index::load(&path).unwrap();
            assert_eq!(loaded.len(), ix.len());
            for (&key, &entry) in &ix.entries {
                assert_eq!(loaded.parent_of(key), ix.parent_of(key));
                let expected = DirEntry {
                    state: Freshness::Stale,
                    ..entry
                };
                assert_eq!(loaded.get(key), Some(&expected));
            }
        }
    }

    #[test]
    fn removing_a_parent_cannot_replace_a_readable_snapshot_with_an_orphan() {
        let (dir, path) = temp_index_path();
        let mut ix = tree();
        ix.set_own(B, 7, 1);
        ix.save(&path).unwrap();
        let previous = std::fs::read(&path).unwrap();

        ix.remove(A);
        let err = ix.save(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let back = Index::load(&path).unwrap();
        assert_eq!(back.parent_of(B), Some(A));
        assert_eq!(back.get(ROOT).unwrap().subtree_bytes, 7);

        ix.remove(B);
        ix.save(&path).unwrap();
        assert_eq!(
            Index::load(&path).unwrap().get(ROOT).unwrap().subtree_bytes,
            0
        );
    }

    #[test]
    fn unmeasured_children_do_not_require_parent_records_on_disk() {
        let (_dir, path) = temp_index_path();
        let mut ix = tree();
        ix.remove(A);
        assert_eq!(ix.parent_of(B), Some(A));
        assert!(ix.get(B).is_none());
        ix.save(&path).unwrap();
        let back = Index::load(&path).unwrap();
        assert_eq!(back.len(), 1);
        assert!(back.get(ROOT).is_some());
    }

    #[test]
    fn a_late_block_error_preserves_the_previous_snapshot_and_removes_the_temp() {
        use std::io::{Error, ErrorKind, Write};
        let (dir, path) = temp_index_path();
        wide_index(1).save(&path).unwrap();
        let previous = std::fs::read(&path).unwrap();
        let ix = wide_index(2 * SAVE_BLOCK_ENTRIES);
        let mut blocks = 0;
        let error = atomic_save::write(&path, |file| {
            ix.write_blocks(|block| {
                blocks += 1;
                if blocks == 2 {
                    file.write_all(&block[..17])?;
                    return Err(Error::new(ErrorKind::WriteZero, "injected block failure"));
                }
                file.write_all(block)
            })
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WriteZero);
        assert_eq!(blocks, 2);
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn validation_walks_a_deep_branch_once_and_accepts_multiple_roots() {
        let mut index = Index::new();
        let last = 4096;
        for i in 1..=last {
            let value = index.entries.entry((2, i)).or_default();
            value.own_files = 1;
            value.subtree_files = last + 1 - i;
            if i > 1 {
                index.parents.insert((2, i), (2, i - 1));
            }
        }
        index.entries.insert(ROOT, DirEntry::default());
        index.validate_loaded().unwrap();
        index.entries.get_mut(&(2, last / 2)).unwrap().subtree_files -= 1;
        assert!(index.validate_loaded().is_err());
    }

    #[test]
    fn validation_rejects_cycles_even_with_zero_totals_and_a_feeder_leaf() {
        let mut index = tree();
        index.entries.entry(B).or_default();
        index.entries.entry(C).or_default();
        index.validate_loaded().unwrap();
        index.parents.insert(A, B);
        index.parents.insert(C, A);
        assert!(index.validate_loaded().is_err());
        index.parents.insert(A, A);
        assert!(index.validate_loaded().is_err());
        index.parents.insert(A, (2, 1));
        assert!(index.validate_loaded().is_err());
        index.parents.insert(A, ROOT);
        index.parents.insert((2, 1), ROOT);
        assert!(index.validate_loaded().is_err());
    }

    #[test]
    fn validation_rejects_overflow_in_children_and_parent_charges() {
        for bytes in [false, true] {
            for second in [A, ROOT] {
                let mut index = Index::new();
                index.link(A, ROOT);
                index.link(B, ROOT);
                index.entries.entry(A).or_default();
                for (key, charge) in [(B, u64::MAX), (second, 1)] {
                    let e = index.entries.entry(key).or_default();
                    if bytes {
                        e.own_bytes = charge;
                        e.subtree_bytes = charge;
                    } else {
                        e.own_files = charge;
                        e.subtree_files = charge;
                    }
                }
                // A wrapping sum would match these incorrect zero totals.
                let root = index.entries.entry(ROOT).or_default();
                root.subtree_bytes = 0;
                root.subtree_files = 0;
                assert!(index.validate_loaded().is_err());
            }
        }
    }

    #[test]
    fn an_index_survives_a_round_trip() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        ix.set_own(C, 500, 1);
        ix.mark_stale(C);

        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");
        let back = Index::load(&path).expect("load");

        assert_eq!(back.len(), ix.len());
        assert_eq!(
            back.get(ROOT).unwrap().subtree_bytes,
            1500,
            "the total must survive, or the index is pointless"
        );
        assert_eq!(back.get(B).unwrap().state, Freshness::Stale);
        assert_eq!(back.get(C).unwrap().state, Freshness::Stale);
    }

    #[test]
    fn the_tree_shape_survives_so_updates_still_propagate() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);

        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");
        let mut back = Index::load(&path).expect("load");

        assert_eq!(back.parent_of(B), Some(A));
        // An update after reloading must still reach the root; without the
        // parent links the index would be a snapshot that cannot be maintained.
        back.set_own(B, 1500, 3);
        assert_eq!(back.get(ROOT).unwrap().subtree_bytes, 1500);
    }

    #[test]
    fn an_empty_index_round_trips() {
        let (_dir, path) = temp_index_path();
        Index::new().save(&path).expect("save");
        assert!(Index::load(&path).expect("load").is_empty());
    }

    #[test]
    fn a_file_that_is_not_an_index_is_refused() {
        let (_dir, path) = temp_index_path();
        std::fs::write(&path, b"this is not an index at all").expect("write");
        assert!(Index::load(&path).is_err());
    }

    #[test]
    fn a_future_format_version_is_refused_rather_than_misread() {
        let mut ix = Index::new();
        ix.link(A, ROOT);
        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");

        let mut bytes = std::fs::read(&path).expect("read");
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&path, &bytes).expect("write");

        let err = Index::load(&path).expect_err("must refuse");
        assert!(err.to_string().contains("version"));
    }

    #[test]
    fn reader_bounds_each_request_and_handles_short_reads_across_block_edges() {
        use std::io::{self, Read};

        struct Short<'a>(&'a [u8]);
        impl Read for Short<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(buf.len() <= SAVE_BLOCK_ENTRIES * 80);
                let n = buf.len().min(113);
                self.0.read(&mut buf[..n])
            }
        }

        let ix = wide_index(SAVE_BLOCK_ENTRIES * 2);
        let mut data = Vec::new();
        ix.write_blocks(|bytes| {
            data.extend_from_slice(bytes);
            Ok(())
        })
        .unwrap();
        let len = data.len() as u64;
        for advertised in [Some(len), None] {
            let read = Index::read_from(Short(&data), advertised).unwrap();
            assert_eq!(read.len(), ix.len());
            assert_eq!(read.parents, ix.parents);
            assert!(Index::read_from(Short(&data[..data.len() - 1]), advertised).is_err());
            data.push(0);
            assert!(Index::read_from(Short(&data), advertised).is_err());
            data.pop();
        }
    }

    #[test]
    fn reader_rejects_a_duplicate_identity_in_a_later_block() {
        let ix = wide_index(SAVE_BLOCK_ENTRIES);
        let mut data = Vec::new();
        ix.write_blocks(|bytes| {
            data.extend_from_slice(bytes);
            Ok(())
        })
        .unwrap();
        data.copy_within(20..36, 20 + SAVE_BLOCK_ENTRIES * 80);
        let err = Index::read_from(data.as_slice(), Some(data.len() as u64)).unwrap_err();
        assert!(err.to_string().contains("duplicate"));
    }

    #[test]
    fn a_truncated_index_is_refused_rather_than_partially_loaded() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");

        let mut bytes = std::fs::read(&path).expect("read");
        bytes.truncate(bytes.len() - 20);
        std::fs::write(&path, &bytes).expect("write");

        assert!(
            Index::load(&path).is_err(),
            "a partial index reports directories as smaller than they are, \
             while looking complete"
        );
    }

    #[test]
    fn an_unknown_freshness_value_is_refused() {
        let mut ix = Index::new();
        ix.link(A, ROOT);
        ix.set_own(A, 10, 1);
        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");

        let mut bytes = std::fs::read(&path).expect("read");
        // The state byte of the first entry.
        bytes[20 + 56] = 200;
        std::fs::write(&path, &bytes).expect("write");

        assert!(Index::load(&path).is_err());
    }

    #[test]
    fn saving_over_an_existing_index_replaces_it() {
        let (_dir, path) = temp_index_path();
        let mut first = tree();
        first.set_own(B, 1000, 2);
        first.save(&path).expect("save");

        let mut second = tree();
        second.set_own(B, 42, 1);
        second.save(&path).expect("save again");

        assert_eq!(
            Index::load(&path)
                .expect("load")
                .get(ROOT)
                .unwrap()
                .subtree_bytes,
            42
        );
    }

    #[test]
    fn generations_continue_after_a_reload() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        let before = ix.get(B).unwrap().generation;

        let (_dir, path) = temp_index_path();
        ix.save(&path).expect("save");
        let mut back = Index::load(&path).expect("load");

        back.set_own(C, 1, 1);
        assert!(
            back.get(C).unwrap().generation > before,
            "reusing a generation would make a later update look already applied"
        );
    }

    #[test]
    fn each_update_advances_the_generation() {
        let mut ix = tree();
        ix.set_own(B, 1000, 2);
        let g1 = ix.get(ROOT).unwrap().generation;
        ix.set_own(C, 1, 1);
        let g2 = ix.get(ROOT).unwrap().generation;
        assert!(
            g2 > g1,
            "the root was touched again, so its generation moves"
        );
    }
}
