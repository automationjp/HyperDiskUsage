//! GUI transport and directory index. All filesystem policy lives in hyperdu-core.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc,
    },
};

use hyperdu_core::{self as core, ScanEvent, ScanMode, Stat, StatMap};

pub const CHUNK_NODES: usize = 256;
type Orders = [Arc<[u32]>; 4];
type Node = (u32, PathBuf, Stat, bool);
pub enum Update {
    Nodes(Vec<Node>),
    Indexed {
        nodes: Vec<Node>,
        parents: Vec<(PathBuf, Orders)>,
    },
    Direct(Stat),
    Resolved(PathBuf),
    Reset,
}
impl Update {
    pub fn work(&self) -> usize {
        match self {
            Self::Nodes(nodes) => nodes.len(),
            Self::Indexed { nodes, parents } => nodes.len() + parents.len(),
            _ => 1,
        }
    }
}
#[derive(Default)]
struct Prepared {
    nodes: Vec<Node>,
    parents: Vec<(PathBuf, Orders)>,
}
pub enum Msg {
    Update(Update),
    Core(ScanEvent),
    Failed(String),
    /// The scan thread panicked; worded by the UI.
    Crashed,
}
pub struct Handle {
    pub rx: mpsc::Receiver<Msg>,
    pub files_seen: Arc<AtomicU64>,
    pub errors: Arc<AtomicU64>,
    pub error_details: Arc<std::sync::Mutex<Vec<String>>>,
    cancel: Arc<AtomicBool>,
}
impl Handle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
pub struct Params {
    pub mode: ScanMode,
    pub exclude: String,
    pub glob: String,
    pub regex: String,
    pub min_size: String,
    pub prune_depth: u32,
    pub follow_links: bool,
    pub count_hardlinks: bool,
    pub one_file_system: bool,
    pub threads: usize,
    pub size_mode: u8,
    pub io_profile: core::IoProfile,
    pub prefetch: u8,
    pub dir_yield: usize,
    pub use_mft: bool,
}
impl Default for Params {
    fn default() -> Self {
        Self {
            mode: ScanMode::Interactive,
            exclude: String::new(),
            glob: String::new(),
            regex: String::new(),
            min_size: "0".into(),
            prune_depth: 0,
            follow_links: false,
            count_hardlinks: false,
            one_file_system: false,
            threads: 0,
            size_mode: 0,
            io_profile: core::IoProfile::Balanced,
            prefetch: 0,
            dir_yield: 0,
            use_mft: false,
        }
    }
}
fn patterns(value: &str) -> Vec<String> {
    value
        .lines()
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect()
}
/// A minimum-size entry the GUI cannot read. Typed, so the message is shown in
/// the UI's language instead of the one this module was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeError {
    Format,
    TooLarge,
}

impl std::fmt::Display for SizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SizeError::Format => "size must be an integer with B / KB / KiB / MB / MiB / GB / GiB",
            SizeError::TooLarge => "size is too large",
        })
    }
}

impl std::error::Error for SizeError {}

fn size(value: &str) -> anyhow::Result<u64> {
    let text = value.trim().to_ascii_lowercase().replace(' ', "");
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let number = text[..split]
        .parse::<u64>()
        .map_err(|_| SizeError::Format)?;
    let multiplier = match &text[split..] {
        "" | "b" => 1,
        "k" | "kb" => 1000,
        "kib" => 1024,
        "m" | "mb" => 1000000,
        "mib" => 1048576,
        "g" | "gb" => 1000000000,
        "gib" => 1073741824,
        _ => return Err(SizeError::Format.into()),
    };
    number
        .checked_mul(multiplier)
        .ok_or_else(|| SizeError::TooLarge.into())
}
impl Params {
    pub fn to_options(&self) -> anyhow::Result<core::Options> {
        let opt = core::Options {
            exclude_contains: patterns(&self.exclude),
            exclude_glob: patterns(&self.glob),
            exclude_regex: patterns(&self.regex),
            min_file_size: size(&self.min_size)?,
            prune_depth: self.prune_depth,
            follow_links: self.follow_links,
            count_hardlinks: self.count_hardlinks,
            one_file_system: self.one_file_system,
            threads: if self.threads == 0 {
                core::default_threads()
            } else {
                self.threads
            },
            compute_physical: self.size_mode == 0,
            approximate_sizes: self.size_mode == 2,
            io_profile: self.io_profile,
            prefetch: match self.prefetch {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
            dir_yield_every: Arc::new(AtomicUsize::new(self.dir_yield)),
            use_mft: self.use_mft,
            ..core::Options::default()
        };
        core::validate_options(&opt)?;
        Ok(opt)
    }
}
pub fn start(
    root: PathBuf,
    params: Params,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<Handle> {
    let mut opt = params.to_options()?;
    // Queue only bounded node chunks and already-sorted parent indices.
    // Dropping the receiver unblocks a sender when the window closes.
    let (tx, rx) = mpsc::sync_channel(2);
    let files_seen = Arc::new(AtomicU64::new(0));
    let counter = files_seen.clone();
    opt.progress_every = 256;
    opt.progress_callback = Some(Arc::new(move |n| {
        counter.fetch_max(n, Ordering::Relaxed);
    }));
    let cancel = opt.cancel.clone();
    let worker_cancel = cancel.clone();
    let errors = opt.error_count.clone();
    let error_details = Arc::new(std::sync::Mutex::new(Vec::new()));
    let details = error_details.clone();
    opt.error_report = Some(Arc::new(move |message| {
        let mut messages = details.lock().unwrap_or_else(|e| e.into_inner());
        if messages.len() < 20 {
            messages.push(message.to_string());
        }
    }));
    std::thread::Builder::new()
        .name("hyperdu-gui-scan".into())
        .spawn(move || {
            let mut model = Model::new(root.clone());
            model.cancel = Some(worker_cancel.clone());
            let send = |message| {
                let sent = tx.send(message).is_ok();
                if sent {
                    wake();
                } else {
                    worker_cancel.store(true, Ordering::Relaxed);
                }
                sent
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                core::scan_directory_mode(&root, &opt, params.mode, |event| {
                    model.publish(event, send);
                })
            }));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    send(Msg::Failed(e.to_string()));
                }
                Err(_) => {
                    send(Msg::Crashed);
                }
            }
        })?;
    Ok(Handle {
        rx,
        files_seen,
        errors,
        error_details,
        cancel,
    })
}

#[derive(Default)]
pub struct Model {
    pub root: PathBuf,
    cancel: Option<Arc<AtomicBool>>,
    entries: Arc<Vec<(PathBuf, Stat)>>,
    paths: HashMap<PathBuf, u32>,
    children: HashMap<PathBuf, Orders>,
    child_sums: HashMap<PathBuf, Stat>,
    pending: HashSet<PathBuf>,
    pub direct_files: Stat,
}

fn metric(sort: usize, stat: &Stat) -> u64 {
    match sort {
        1 => stat.logical,
        2 => stat.files,
        _ => stat.physical,
    }
}

fn sibling_order(
    sort: usize,
    (pa, sa): (&Path, &Stat),
    (pb, sb): (&Path, &Stat),
) -> std::cmp::Ordering {
    match sort {
        1 => sb.logical.cmp(&sa.logical),
        2 => sb.files.cmp(&sa.files),
        3 => return pa.cmp(pb),
        _ => sb.physical.cmp(&sa.physical),
    }
    .then_with(|| pa.cmp(pb))
}

impl Model {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }
    fn publish(&mut self, event: ScanEvent, mut send: impl FnMut(Msg) -> bool) {
        let (prepared, resolved) = match event {
            ScanEvent::RootListed {
                directories,
                direct_files,
                ..
            } => {
                self.direct_files = direct_files;
                if !send(Msg::Update(Update::Direct(direct_files))) {
                    return;
                }
                (self.expect(directories), None)
            }
            ScanEvent::ChildCompleted { root, map } => {
                // A normal child row clears its own pending marker. A skipped
                // or unreadable child may have no row, so resolve it explicitly.
                let missing = !map.contains_key(&root);
                (self.absorb(&root, map), missing.then_some(root))
            }
            ScanEvent::BatchCompleted { map } => {
                let prepared = self.replace_batch(map);
                if !send(Msg::Update(Update::Reset))
                    || !send(Msg::Update(Update::Direct(self.direct_files)))
                {
                    return;
                }
                (prepared, None)
            }
            other => {
                send(Msg::Core(other));
                return;
            }
        };
        // The common case is a small child. Move its two buffers directly
        // into one message without a second allocation or repaint.
        let Prepared { nodes, parents } = prepared;
        let work = nodes.len() + parents.len();
        if work <= CHUNK_NODES {
            if work > 0
                && (self.cancelled() || !send(Msg::Update(Update::Indexed { nodes, parents })))
            {
                return;
            }
        } else {
            let mut nodes = nodes.into_iter();
            let mut parents = parents.into_iter();
            while nodes.len() != 0 || parents.len() != 0 {
                if self.cancelled() {
                    return;
                }
                let chunk: Vec<_> = nodes.by_ref().take(CHUNK_NODES).collect();
                let room = CHUNK_NODES - chunk.len();
                // Only the final node chunk may share space with parent
                // orders. Every referenced ID must exist before publication.
                let update = if room == 0 || parents.len() == 0 {
                    Update::Nodes(chunk)
                } else {
                    Update::Indexed {
                        nodes: chunk,
                        parents: parents.by_ref().take(room).collect(),
                    }
                };
                if !send(Msg::Update(update)) {
                    return;
                }
            }
        }
        if let Some(root) = resolved {
            if !self.cancelled() {
                send(Msg::Update(Update::Resolved(root)));
            }
        }
    }
    fn expect(&mut self, dirs: Vec<PathBuf>) -> Prepared {
        self.pending = dirs.iter().cloned().collect();
        self.insert_all(dirs.into_iter().map(|p| (p, Stat::default())))
    }
    pub fn is_pending(&self, path: &Path) -> bool {
        self.pending.contains(path)
    }
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
    // ChildCompleted changes exactly one entry in the root's orders. Search before
    // replacing its old stat, while every order is still sorted. The UI may still
    // be reading these slices, so only copy an order if the position changes.
    fn reordered_child(&self, path: &Path, stat: &Stat) -> Option<(u32, Orders)> {
        if path.parent() != Some(&self.root) {
            return None;
        }
        let &id = self.paths.get(path)?;
        let mut orders = self.children.get(&self.root)?.clone();
        let old = self.entry(id);
        for (sort, ids) in orders[..3].iter_mut().enumerate() {
            if self.cancelled() {
                return None;
            }
            if sibling_order(sort, old, (path, stat)).is_eq() {
                continue;
            }
            let from = ids
                .binary_search_by(|&i| sibling_order(sort, self.entry(i), old))
                .ok()?;
            let slot =
                ids.partition_point(|&i| sibling_order(sort, self.entry(i), (path, stat)).is_lt());
            // The insertion slot includes the old entry if it sorts before the new one.
            let to = slot - usize::from(slot > from);
            if to < from {
                Arc::make_mut(ids)[to..=from].rotate_right(1);
            } else if to > from {
                Arc::make_mut(ids)[from..=to].rotate_left(1);
            }
        }
        Some((id, orders))
    }
    fn absorb(&mut self, root: &Path, mut map: StatMap) -> Prepared {
        let updated = map
            .get(root)
            .and_then(|stat| self.reordered_child(root, stat));
        if self.cancelled() {
            return Prepared::default();
        }
        self.pending.remove(root);
        let Some((id, orders)) = updated else {
            return self.insert_all(map.into_iter());
        };
        let (path, stat) = map.remove_entry(root).expect("child stat just looked up");
        // Descendants still need their own new sibling orders. Keep the placeholder
        // out of this pass so it never triggers a second sort of the entire root.
        let mut prepared = self.insert_all(map.into_iter());
        if self.cancelled() {
            return Prepared::default();
        }
        self.store_node(id, path.as_path(), stat, false);
        prepared.nodes.push((id, path, stat, false));
        self.children.insert(self.root.clone(), orders.clone());
        prepared.parents.push((self.root.clone(), orders));
        prepared
    }
    fn replace_batch(&mut self, mut map: StatMap) -> Prepared {
        let total = map.remove(&self.root).unwrap_or_default();
        let children = map
            .iter()
            .filter(|(p, _)| p.parent() == Some(self.root.as_path()))
            .fold(Stat::default(), |mut a, (_, s)| {
                a.logical += s.logical;
                a.physical += s.physical;
                a.files += s.files;
                a
            });
        Arc::make_mut(&mut self.entries).clear();
        self.paths.clear();
        self.children.clear();
        self.child_sums.clear();
        self.pending.clear();
        self.direct_files = Stat {
            logical: total.logical.saturating_sub(children.logical),
            physical: total.physical.saturating_sub(children.physical),
            files: total.files.saturating_sub(children.files),
        };
        self.insert_all(map.into_iter())
    }
    fn insert_all(&mut self, items: impl Iterator<Item = (PathBuf, Stat)>) -> Prepared {
        let mut touched: HashMap<PathBuf, Vec<u32>> = HashMap::new();
        let mut nodes = Vec::new();
        for (path, stat) in items {
            if nodes.len() % CHUNK_NODES == 0 && self.cancelled() {
                break;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            // Most siblings share a parent. Only allocate its key when
            // opening the group, not for each lookup in the same group.
            let indices = if let Some(ids) = touched.get_mut(parent) {
                ids
            } else {
                touched
                    .entry(parent.to_path_buf())
                    .or_insert_with(|| self.children_of(parent).to_vec())
            };
            let existing = self.paths.get(&path).copied();
            let index = existing.unwrap_or(self.entries.len() as u32);
            let pending = self.pending.contains(&path);
            self.store_node(index, path.as_path(), stat, pending);
            if existing.is_none() {
                indices.push(index);
            }
            nodes.push((index, path, stat, pending));
        }
        let mut parents = Vec::with_capacity(touched.len());
        for (parent, indices) in touched {
            let Some(orders) = self.sibling_orders(indices) else {
                break;
            };
            if self.cancelled() {
                break;
            }
            self.children.insert(parent.clone(), orders.clone());
            parents.push((parent, orders));
        }
        Prepared { nodes, parents }
    }
    // Sort names once. For placeholders, single children and many small
    // directories this already satisfies every sort option. Keep sharing
    // until a completed child actually moves and Arc::make_mut splits it.
    fn sibling_orders(&self, mut indices: Vec<u32>) -> Option<Orders> {
        if self.cancelled() {
            return None;
        }
        indices.sort_unstable_by(|&a, &b| self.entry(a).0.cmp(self.entry(b).0));
        let names: Arc<[u32]> = indices.into();
        let mut orders: Orders = std::array::from_fn(|_| names.clone());
        for sort in 0..3 {
            if self.cancelled() {
                return None;
            }
            // Ties are already in path order, so this check needs no path
            // comparisons even for thousands of zero-sized placeholders.
            if names.is_sorted_by(|&a, &b| {
                metric(sort, self.entry(a).1) >= metric(sort, self.entry(b).1)
            }) {
                continue;
            }
            let compare = |&a: &u32, &b: &u32| sibling_order(sort, self.entry(a), self.entry(b));
            // Physical and logical size can yield identical rankings. Check
            // the full tie break before sharing a non-alphabetical order.
            if let Some(previous) = orders[..sort].iter().find(|order| {
                !Arc::ptr_eq(order, &names) && order.is_sorted_by(|a, b| !compare(a, b).is_gt())
            }) {
                orders[sort] = previous.clone();
            } else {
                // Numeric sorts need only an integer tie break: the position
                // in the name order is exactly the original path comparison.
                // Build keys for one metric at a time and retain only the
                // final display IDs once the sort is complete.
                let mut keys: Vec<_> = names
                    .iter()
                    .enumerate()
                    .map(|(rank, &id)| {
                        (
                            std::cmp::Reverse(metric(sort, self.entry(id).1)),
                            rank as u32,
                            id,
                        )
                    })
                    .collect();
                keys.sort_unstable();
                orders[sort] = keys
                    .into_iter()
                    .map(|(_, _, id)| id)
                    .collect::<Vec<_>>()
                    .into();
            }
        }
        Some(orders)
    }
    fn set_node(&mut self, index: u32, path: PathBuf, stat: Stat, pending: bool) {
        // The UI owns the queued path and can transfer it into the new entry.
        self.store_node(index, path, stat, pending);
    }
    // Workers borrow the path they still need to send. Updating a known row
    // by ID does not materialize another owned path on either side.
    fn store_node(&mut self, index: u32, path: impl Into<PathBuf>, stat: Stat, pending: bool) {
        let old = if (index as usize) < self.entries.len() {
            std::mem::replace(
                &mut Arc::make_mut(&mut self.entries)[index as usize].1,
                stat,
            )
        } else {
            assert_eq!(
                index as usize,
                self.entries.len(),
                "ordered display node IDs"
            );
            let path = path.into();
            self.paths.insert(path.clone(), index);
            Arc::make_mut(&mut self.entries).push((path, stat));
            Stat::default()
        };
        let path = &self.entries[index as usize].0;
        if let Some(parent) = path.parent() {
            let sum = if let Some(sum) = self.child_sums.get_mut(parent) {
                sum
            } else {
                self.child_sums.entry(parent.to_path_buf()).or_default()
            };
            sum.files = sum.files.saturating_sub(old.files) + stat.files;
            sum.logical = sum.logical.saturating_sub(old.logical) + stat.logical;
            sum.physical = sum.physical.saturating_sub(old.physical) + stat.physical;
        }
        if !pending {
            self.pending.remove(path);
        } else if !self.pending.contains(path) {
            self.pending.insert(path.clone());
        }
    }
    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Nodes(nodes) => {
                for (index, path, stat, pending) in nodes {
                    self.set_node(index, path, stat, pending);
                }
            }
            Update::Indexed { nodes, parents } => {
                for (index, path, stat, pending) in nodes {
                    self.set_node(index, path, stat, pending);
                }
                self.children.extend(parents);
            }
            Update::Direct(stat) => self.direct_files = stat,
            Update::Resolved(path) => {
                self.pending.remove(&path);
            }
            Update::Reset => *self = Self::new(self.root.clone()),
        }
    }
    pub fn children_sorted(&self, dir: &Path, sort: u8) -> &[u32] {
        self.children
            .get(dir)
            .map(|orders| orders[usize::from(sort.min(3))].as_ref())
            .unwrap_or(&[])
    }
    pub fn children_of(&self, dir: &Path) -> &[u32] {
        self.children_sorted(dir, 0)
    }
    pub fn entry(&self, index: u32) -> (&Path, &Stat) {
        let (p, s) = &self.entries[index as usize];
        (p, s)
    }
    pub fn has_children(&self, dir: &Path) -> bool {
        !self.children_of(dir).is_empty()
    }
    pub fn total_of(&self, dir: &Path) -> Stat {
        if dir == self.root {
            let mut total = self.child_sums.get(dir).copied().unwrap_or_default();
            total.files += self.direct_files.files;
            total.logical += self.direct_files.logical;
            total.physical += self.direct_files.physical;
            return total;
        }
        self.paths
            .get(dir)
            .map(|&i| self.entries[i as usize].1)
            .unwrap_or_default()
    }
    pub fn direct_files_of(&self, dir: &Path) -> Stat {
        if dir == self.root {
            return self.direct_files;
        }
        let mut total = self.total_of(dir);
        let children = self.child_sums.get(dir).copied().unwrap_or_default();
        total.logical = total.logical.saturating_sub(children.logical);
        total.physical = total.physical.saturating_sub(children.physical);
        total.files = total.files.saturating_sub(children.files);
        total
    }
    /// Share the entries immediately. The export worker builds the sorted view.
    pub fn export_snapshot(&self) -> ExportSnapshot {
        ExportSnapshot {
            entries: Arc::clone(&self.entries),
            root: (self.root.clone(), self.total_of(&self.root)),
        }
    }
    #[cfg(test)]
    pub fn rows(&self) -> Vec<(PathBuf, Stat)> {
        // Keep the original owned export as a reference for the borrowed view.
        let mut rows = self.entries.as_ref().clone();
        rows.push((self.root.clone(), self.total_of(&self.root)));
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }
}

/// Immutable ownership of completed rows. Later scans cannot change an export.
pub struct ExportSnapshot {
    entries: Arc<Vec<(PathBuf, Stat)>>,
    root: (PathBuf, Stat),
}
impl ExportSnapshot {
    /// Sort one pointer per row on the worker, leaving all paths and stats in place.
    pub fn rows(&self) -> Vec<&(PathBuf, Stat)> {
        let mut rows = Vec::with_capacity(self.entries.len() + 1);
        rows.extend(self.entries.iter());
        rows.push(&self.root);
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }
}

#[cfg(test)]
pub fn test_handle(capacity: usize) -> (mpsc::SyncSender<Msg>, Handle) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    (
        tx,
        Handle {
            rx,
            files_seen: Arc::default(),
            errors: Arc::default(),
            error_details: Arc::default(),
            cancel: Arc::default(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_borrows_the_root_and_stably_sorts_shared_rows() {
        let mut model = Model::new(PathBuf::from("root"));
        let empty = model.export_snapshot();
        assert!(std::ptr::eq(empty.rows()[0], &empty.root));
        model.apply(Update::Nodes(vec![
            (0, PathBuf::from("root/z"), Stat::default(), false),
            (1, PathBuf::from("root/a"), Stat::default(), false),
            (
                2,
                PathBuf::from("root/a"),
                Stat {
                    files: 1,
                    ..Stat::default()
                },
                false,
            ),
        ]));
        let snapshot = model.export_snapshot();
        assert!(Arc::ptr_eq(&snapshot.entries, &model.entries));
        let rows = snapshot.rows();
        assert_eq!(rows.len(), 4);
        assert!(std::ptr::eq(rows[0], &snapshot.root));
        for (actual, index) in rows[1..].iter().zip([1, 2, 0]) {
            assert!(std::ptr::eq(*actual, &snapshot.entries[index]));
        }
    }

    #[test]
    fn options_and_invalid_patterns() {
        let p = Params {
            min_size: "2 MiB".into(),
            regex: "[".into(),
            ..Params::default()
        };
        assert!(p.to_options().is_err());
        let p = Params {
            regex: "ignored$".into(),
            threads: 3,
            prune_depth: 2,
            follow_links: true,
            count_hardlinks: true,
            one_file_system: true,
            size_mode: 1,
            io_profile: core::IoProfile::Gentle,
            prefetch: 2,
            ..p
        };
        let o = p.to_options().unwrap();
        assert_eq!(o.min_file_size, 2097152);
        assert_eq!(o.threads, 3);
        assert_eq!(o.prune_depth, 2);
        assert!(o.follow_links && o.count_hardlinks && o.one_file_system);
        assert!(!o.compute_physical);
        assert_eq!(o.prefetch, Some(false));
    }
    #[test]
    fn received_paths_move_into_rows_and_replacements_keep_their_identity() {
        let root = PathBuf::from("root");
        let path = root.join("資料");
        let pointer = path.as_os_str().as_encoded_bytes().as_ptr();
        let mut model = Model::new(root.clone());
        model.apply(Update::Nodes(vec![(0, path, Stat::default(), true)]));
        let child = root.join("資料");
        assert!(model.is_pending(&child));
        assert_eq!(
            model.entry(0).0.as_os_str().as_encoded_bytes().as_ptr(),
            pointer
        );

        // Existing rows already have both a display path and a lookup key.
        // Replacing a stat should not materialize another owned path.
        struct UnusedPath;
        impl From<UnusedPath> for PathBuf {
            fn from(_: UnusedPath) -> Self {
                panic!("allocated a replacement path");
            }
        }
        model.store_node(
            0,
            UnusedPath,
            Stat {
                logical: 7,
                physical: 11,
                files: 3,
            },
            false,
        );
        assert_eq!(
            model.entry(0).0.as_os_str().as_encoded_bytes().as_ptr(),
            pointer
        );
        assert!(!model.is_pending(&child));
        assert_eq!(model.paths[&child], 0);
        assert_eq!(model.total_of(&root).files, 3);

        let snapshot = model.export_snapshot();
        let sibling = root.join("sibling");
        model.store_node(
            1,
            sibling.as_path(),
            Stat {
                files: 4,
                ..Stat::default()
            },
            false,
        );
        model.store_node(
            0,
            child.as_path(),
            Stat {
                files: 2,
                ..Stat::default()
            },
            false,
        );
        assert_eq!(model.paths[&sibling], 1);
        assert_eq!(model.total_of(&root).files, 6);
        assert_eq!(model.total_of(&root).physical, 0);
        assert_eq!(model.child_sums.len(), 1);
        assert_eq!(snapshot.rows().len(), 2);
        assert_eq!(snapshot.entries[0].1.files, 3);
    }

    #[test]
    fn placeholders_are_replaced_and_direct_files_have_no_fake_path() {
        let root = PathBuf::from("root");
        let child = root.join("a");
        let mut m = Model::new(root.clone());
        let pending = root.join("pending");
        m.expect(vec![child.clone(), pending]);
        m.direct_files = Stat {
            logical: 7,
            physical: 8,
            files: 1,
        };
        let mut map = StatMap::default();
        map.insert(
            child.clone(),
            Stat {
                logical: 3,
                physical: 4,
                files: 1,
            },
        );
        m.absorb(&child, map);
        assert_eq!(m.entry_count(), 2);
        assert_eq!(m.pending_count(), 1);
        assert_eq!(m.total_of(&root).logical, 10);
        assert_eq!(m.rows().len(), 3);
    }

    #[test]
    fn completed_children_match_full_sort_and_share_unchanged_orders() {
        fn publish(ui: &mut Model, prepared: Prepared) {
            ui.apply(Update::Indexed {
                nodes: prepared.nodes,
                parents: prepared.parents,
            });
        }
        let root = PathBuf::from("root");
        let mut worker = Model::new(root.clone());
        let mut ui = Model::new(root.clone());
        let mut reference = Model::new(root.clone());
        let paths: Vec<_> = ["c", "a", "d", "b"].map(|name| root.join(name)).into();
        reference.expect(paths.clone());
        publish(&mut ui, worker.expect(paths));
        let names = ui.children[&root][3].clone();
        // Different completion order, ties on each metric, a zero-sized child
        // and an existing row moving back down after a smaller replacement.
        for (name, logical, physical, files) in [
            ("c", 2, 6, 1),
            ("b", 9, 6, 3),
            ("a", 2, 1, 3),
            ("d", 0, 0, 0),
            ("b", 1, 0, 1),
        ] {
            let path = root.join(name);
            let id = ui.paths[&path];
            let mut map = StatMap::default();
            map.insert(
                path.clone(),
                Stat {
                    logical,
                    physical,
                    files,
                },
            );
            if name == "c" {
                map.insert(
                    path.join("nested"),
                    Stat {
                        logical: 1,
                        physical: 1,
                        files: 1,
                    },
                );
            }
            let before = ui.children[&root].clone();
            reference.pending.remove(&path);
            reference.insert_all(map.clone().into_iter());
            publish(&mut ui, worker.absorb(&path, map));
            assert_eq!(ui.paths[&path], id);
            assert_eq!(ui.children, reference.children);
            assert_eq!(ui.pending, reference.pending);
            assert_eq!(
                ui.total_of(&root).physical,
                reference.total_of(&root).physical
            );
            assert!(Arc::ptr_eq(&names, &ui.children[&root][3]));
            for (old, new) in before.iter().zip(&ui.children[&root]) {
                if old == new {
                    assert!(Arc::ptr_eq(old, new));
                }
            }
        }
        assert_eq!(ui.pending_count(), 0);
        assert_eq!(ui.entry_count(), 5);
        assert_eq!(ui.direct_files_of(&root.join("c")).physical, 5);
    }

    #[test]
    fn bounded_messages_publish_all_node_ids_before_their_parent_orders() {
        let root = PathBuf::from("root");
        let mut worker = Model::new(root.clone());
        let mut ui = Model::new(root.clone());
        let mut map = StatMap::default();
        // Exceed both one node chunk and one parent chunk.
        let n = 2 * CHUNK_NODES + 7;
        for i in 0..n {
            let path = root.join(format!("dir{i}"));
            map.insert(path.join("leaf"), Stat::default());
            map.insert(path, Stat::default());
        }
        let mut costs = Vec::new();
        worker.publish(ScanEvent::BatchCompleted { map }, |message| {
            let Msg::Update(update) = message else {
                panic!("expected a display update")
            };
            costs.push(update.work());
            ui.apply(update);
            assert!(ui
                .children
                .values()
                .flatten()
                .all(|order| { order.iter().all(|&id| (id as usize) < ui.entry_count()) }));
            true
        });
        let rows = 2 * n + n + 1; // nodes, nested parent orders and the root order
        assert_eq!(costs.len(), 2 + rows.div_ceil(CHUNK_NODES)); // reset and direct files
        assert_eq!(costs.iter().sum::<usize>(), 2 + rows);
        assert!(costs.iter().all(|&n| (1..=CHUNK_NODES).contains(&n)));
        assert_eq!(ui.children, worker.children);
        assert_eq!(ui.entry_count(), 2 * n);
    }

    #[test]
    fn one_message_resolves_a_small_child_or_an_unreadable_placeholder() {
        let root = PathBuf::from("root");
        let mut worker = Model::new(root.clone());
        let mut ui = Model::new(root.clone());
        let direct = Stat {
            files: 3,
            ..Stat::default()
        };
        let child = root.join("child");
        let skipped = root.join("skipped");
        let mut publish = |worker: &mut Model, event| {
            let mut costs = Vec::new();
            worker.publish(event, |message| {
                let Msg::Update(update) = message else {
                    panic!("expected a display update")
                };
                costs.push(update.work());
                ui.apply(update);
                true
            });
            costs
        };
        let listed = ScanEvent::RootListed {
            root: root.clone(),
            directories: vec![child.clone(), skipped.clone()],
            direct_files: direct,
        };
        assert_eq!(publish(&mut worker, listed), [1, 3]);
        let mut map = StatMap::default();
        map.insert(
            child.clone(),
            Stat {
                files: 5,
                ..Stat::default()
            },
        );
        assert_eq!(
            publish(&mut worker, ScanEvent::ChildCompleted { root: child, map }),
            [2]
        );
        let missed = ScanEvent::ChildCompleted {
            root: skipped,
            map: StatMap::default(),
        };
        assert_eq!(publish(&mut worker, missed), [1]);
        assert_eq!(ui.pending_count(), 0);
        assert_eq!(ui.total_of(&root).files, 8);
        assert_eq!(ui.children, worker.children);
    }

    #[test]
    fn cancellation_or_disconnect_stops_publication_between_chunks() {
        for disconnect in [false, true] {
            let root = PathBuf::from("root");
            let mut worker = Model::new(root.clone());
            let cancel = Arc::new(AtomicBool::new(false));
            worker.cancel = Some(cancel.clone());
            let dirs = (0..(CHUNK_NODES + 2))
                .map(|i| root.join(i.to_string()))
                .collect();
            let listed = ScanEvent::RootListed {
                root,
                directories: dirs,
                direct_files: Stat::default(),
            };
            let mut sends = 0;
            worker.publish(listed, |message| {
                sends += 1;
                if matches!(message, Msg::Update(Update::Nodes(_))) {
                    cancel.store(!disconnect, Ordering::Relaxed);
                    return !disconnect;
                }
                true
            });
            assert_eq!(sends, 2, "direct and the first node chunk");
        }
    }

    #[test]
    fn cancelled_child_keeps_the_pending_row_and_publishes_nothing() {
        let root = PathBuf::from("root");
        let path = root.join("b");
        let mut worker = Model::new(root.clone());
        worker.expect(vec![root.join("a"), path.clone()]);
        let before = worker.children[&root].clone();
        worker.cancel = Some(Arc::new(AtomicBool::new(true)));
        let mut map = StatMap::default();
        map.insert(
            path.clone(),
            Stat {
                files: 1,
                ..Stat::default()
            },
        );
        map.insert(path.join("nested"), Stat::default());
        let prepared = worker.absorb(&path, map);
        assert!(prepared.nodes.is_empty() && prepared.parents.is_empty());
        assert!(worker.is_pending(&path));
        assert_eq!(worker.entry_count(), 2);
        assert_eq!(worker.children[&root], before);
    }

    #[test]
    fn both_gui_modes_match_core_total_and_exports() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("a")).unwrap();
        std::fs::write(temp.path().join("root"), [1; 17]).unwrap();
        std::fs::write(temp.path().join("a/data"), [2; 9]).unwrap();
        std::fs::create_dir(temp.path().join("empty")).unwrap();
        std::fs::create_dir(temp.path().join("b")).unwrap();
        std::fs::hard_link(temp.path().join("a/data"), temp.path().join("b/link")).unwrap();
        std::fs::create_dir(temp.path().join("a/deep")).unwrap();
        std::fs::write(temp.path().join("a/deep/ignored"), [3; 25]).unwrap();
        for mode in [ScanMode::Interactive, ScanMode::Batch] {
            for filtered in [false, true] {
                let params = Params {
                    mode,
                    min_size: if filtered { "10" } else { "0" }.into(),
                    prune_depth: if filtered { 1 } else { 0 },
                    regex: if filtered { "ignored$" } else { "" }.into(),
                    follow_links: true,
                    ..Params::default()
                };
                let expected =
                    core::scan_directory(temp.path(), &params.to_options().unwrap()).unwrap();
                let wakes = Arc::new(AtomicUsize::new(0));
                let observed = wakes.clone();
                let handle = start(
                    temp.path().to_path_buf(),
                    params,
                    Arc::new(move || {
                        observed.fetch_add(1, Ordering::Relaxed);
                    }),
                )
                .unwrap();
                let mut model = Model::new(temp.path().to_path_buf());
                loop {
                    match handle
                        .rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap()
                    {
                        Msg::Update(update) => model.apply(update),
                        Msg::Core(ScanEvent::Finished) => break,
                        _ => panic!("unexpected scan event"),
                    }
                }
                assert!(
                    wakes.load(Ordering::Relaxed) > 0,
                    "event arrival requests repaint"
                );
                let total = model.total_of(temp.path());
                let expected = expected.get(temp.path()).unwrap();
                assert_eq!(
                    (total.logical, total.physical, total.files),
                    (expected.logical, expected.physical, expected.files)
                );
                let mut json = Vec::new();
                core::report::write_json(&mut json, &model.rows()).unwrap();
                assert!(!json.is_empty());
            }
        }
    }

    #[test]
    fn placeholders_share_one_order_until_a_metric_moves() {
        let root = PathBuf::from("root");
        let mut model = Model::new(root.clone());
        let paths: Vec<_> = (0..1024)
            .rev()
            .map(|i| root.join(format!("d{i:04}")))
            .collect();
        model.expect(paths);
        let shared = model.children[&root][3].clone();
        assert!(model.children[&root]
            .iter()
            .all(|order| Arc::ptr_eq(order, &shared)));
        assert_eq!(model.entry(shared[0]).0, root.join("d0000"));

        let child = root.join("d1023");
        let mut map = StatMap::default();
        map.insert(
            child.clone(),
            Stat {
                logical: 10,
                ..Stat::default()
            },
        );
        model.absorb(&child, map);
        let updated = &model.children[&root];
        assert_eq!(model.entry(updated[1][0]).0, child);
        assert!(!Arc::ptr_eq(&updated[1], &shared));
        for sort in [0, 2, 3] {
            assert!(Arc::ptr_eq(&updated[sort], &shared));
        }
        assert_eq!(model.entry(shared[0]).0, root.join("d0000"));
    }

    #[test]
    fn equal_rankings_share_but_new_ties_still_use_name_order() {
        let root = PathBuf::from("root");
        let mut model = Model::new(root.clone());
        model.insert_all(
            [("c", 3, 5, 9), ("b", 2, 3, 9), ("a", 1, 1, 1)]
                .into_iter()
                .map(|(name, physical, logical, files)| {
                    (
                        root.join(name),
                        Stat {
                            physical,
                            logical,
                            files,
                        },
                    )
                }),
        );
        let orders = &model.children[&root];
        assert!(Arc::ptr_eq(&orders[0], &orders[1]));
        // The file-count tie between b and c must be ordered by path.
        assert_eq!(&*orders[0], &[0, 1, 2]);
        assert_eq!(&*orders[2], &[1, 0, 2]);
        assert_eq!(&*orders[3], &[2, 1, 0]);
    }

    #[test]
    fn mixed_numeric_keys_match_the_original_path_comparator() {
        let root = PathBuf::from("root");
        let mut model = Model::new(root.clone());
        model.insert_all((0..1024u64).map(|i| {
            let path = root.join(format!("資料{:04}", (i * 313) % 1024));
            let stat = Stat {
                logical: (i * 7) % 61,
                physical: (i * 23) % 19,
                files: i % 3,
            };
            (path, stat)
        }));
        for (sort, ids) in model.children[&root].iter().enumerate() {
            let mut expected: Vec<_> = (0..1024).collect();
            expected.sort_unstable_by(|&a, &b| sibling_order(sort, model.entry(a), model.entry(b)));
            assert_eq!(ids.as_ref(), expected);
        }
    }

    #[test]
    fn worker_orders_and_cached_totals_match_after_bounded_updates() {
        let root = PathBuf::from("root");
        let mut worker = Model::new(root.clone());
        let mut ui = Model::new(root.clone());
        let prepared = worker.insert_all(
            [("a", 10, 1, 3), ("b", 3, 9, 1), ("c", 6, 5, 2)]
                .into_iter()
                .map(|(name, logical, physical, files)| {
                    (
                        root.join(name),
                        Stat {
                            logical,
                            physical,
                            files,
                        },
                    )
                }),
        );
        for node in prepared.nodes {
            ui.apply(Update::Nodes(vec![node]));
        }
        ui.apply(Update::Indexed {
            nodes: vec![],
            parents: prepared.parents,
        });
        for (sort, names) in ["bca", "acb", "acb", "abc"].into_iter().enumerate() {
            let actual: String = ui
                .children_sorted(&root, sort as u8)
                .iter()
                .map(|id| {
                    ui.entry(*id)
                        .0
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            assert_eq!(actual, names);
        }
        assert_eq!(ui.total_of(&root).files, 6);
        assert_eq!(ui.total_of(&root).physical, 15);
        let unchanged = ui.children[&root][0].clone();
        let other = worker.insert_all(std::iter::once((root.join("a/deep"), Stat::default())));
        for node in other.nodes {
            ui.apply(Update::Nodes(vec![node]));
        }
        ui.apply(Update::Indexed {
            nodes: vec![],
            parents: other.parents,
        });
        assert!(
            Arc::ptr_eq(&unchanged, &ui.children[&root][0]),
            "unrelated parent order remains shared"
        );
    }

    #[test]
    fn disconnect_releases_a_blocked_sender_and_cancels_its_handle() {
        let (tx, handle) = test_handle(0);
        let flag = handle.cancel.clone();
        let (done, rx) = mpsc::channel();
        std::thread::spawn(move || {
            done.send(tx.send(Msg::Core(ScanEvent::Finished)).is_err())
                .unwrap();
        });
        drop(handle);
        assert!(flag.load(Ordering::Relaxed));
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
    }
}
