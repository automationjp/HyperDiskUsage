//! Aggregate bytes by parent record before materializing directory paths.
//! Production rejects ambiguous/incomplete namespaces instead of silently losing
//! bytes. The legacy conversion is retained only for historical regression tests.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use super::{mft::ROOT_RECORD, mft_reader::Entry};

#[cfg(test)]
struct Paths<'a> {
    records: HashMap<u64, &'a Entry>,
    resolved: HashMap<u64, Option<(String, usize)>>,
}

#[cfg(test)]
impl<'a> Paths<'a> {
    fn new(entries: &'a [Entry]) -> Self {
        Self {
            // Match paths_for: the last entry for an ID supplies its name/parent.
            records: entries.iter().map(|entry| (entry.record, entry)).collect(),
            resolved: HashMap::from([(ROOT_RECORD, Some((String::new(), 0)))]),
        }
    }

    fn valid(&mut self, record: u64) -> bool {
        if let Some(path) = self.resolved.get(&record) {
            return path.is_some();
        }
        let mut chain: Vec<&Entry> = Vec::new();
        let mut current = record;
        let (mut path, mut depth) = loop {
            if let Some(cached) = self.resolved.get(&current) {
                if let Some(path) = cached {
                    break path.clone();
                }
                for entry in chain {
                    self.resolved.insert(entry.record, None);
                }
                return false;
            }
            // Do not poison ancestors when only this requested path is too
            // deep: a shallower ancestor can still fit the legacy depth bound.
            if chain.len() == 256 {
                self.resolved.insert(record, None);
                return false;
            }
            if chain.iter().any(|entry| entry.record == current) {
                for entry in chain {
                    self.resolved.insert(entry.record, None);
                }
                return false;
            }
            let Some(entry) = self.records.get(&current).copied() else {
                self.resolved.insert(current, None);
                for entry in chain {
                    self.resolved.insert(entry.record, None);
                }
                return false;
            };
            chain.push(entry);
            current = entry.parent;
        };
        for entry in chain.into_iter().rev() {
            if depth > 0 {
                path.push('\\');
            }
            path.push_str(&entry.name);
            depth += 1;
            self.resolved
                .insert(entry.record, (depth < 256).then(|| (path.clone(), depth)));
        }
        self.resolved.get(&record).is_some_and(Option::is_some)
    }

    fn get(&self, record: u64) -> &str {
        &self.resolved[&record]
            .as_ref()
            .expect("validated parent path")
            .0
    }
}

#[cfg(test)]
fn join_path(prefix: &str, rest: &str) -> PathBuf {
    if rest.is_empty() {
        return PathBuf::from(prefix);
    }
    let mut path = String::with_capacity(prefix.len() + rest.len() + 1);
    path.push_str(prefix);
    if !prefix.ends_with('\\') && !prefix.ends_with('/') {
        path.push('\\');
    }
    path.push_str(rest);
    PathBuf::from(path)
}

#[cfg(test)]
pub(crate) fn to_stat_map(
    entries: &[Entry],
    root_prefix: &str,
    count_hardlinks: bool,
    compute_physical: bool,
) -> crate::StatMap {
    let mut paths = Paths::new(entries);
    let mut totals: HashMap<u64, crate::Stat> = HashMap::new();
    let mut counted = HashSet::new();
    totals.insert(ROOT_RECORD, crate::Stat::default());
    for entry in entries.iter().filter(|entry| entry.is_directory) {
        if paths.valid(entry.record) {
            totals.entry(entry.record).or_default();
        }
    }
    for entry in entries.iter().filter(|entry| !entry.is_directory) {
        if !paths.valid(entry.parent) {
            continue;
        }
        // An orphan must not consume an ID that a later valid hardlink uses.
        if !count_hardlinks && entry.hard_link_count > 1 && !counted.insert(entry.record) {
            continue;
        }
        let total = totals.entry(entry.parent).or_default();
        total.files += 1;
        total.logical += entry.sizes.real_size;
        total.physical += if compute_physical {
            entry.sizes.allocated_size
        } else {
            entry.sizes.real_size
        };
    }
    let mut map = crate::StatMap::default();
    for (record, total) in totals {
        // Distinct IDs can have equal paths; preserve the legacy merged total.
        let dest = map
            .entry(join_path(root_prefix, paths.get(record)))
            .or_default();
        dest.logical += total.logical;
        dest.physical += total.physical;
        dest.files += total.files;
    }
    map
}

/// Build only a complete mounted-namespace map. An unexplained orphan, cycle,
/// duplicate identity/path or overflow rejects the whole raw result. Metadata
/// descendants are intentionally excluded; deep valid user trees are not truncated.
pub(crate) fn try_to_stat_map(
    entries: &[Entry],
    root_prefix: &str,
    compute_physical: bool,
) -> Option<crate::StatMap> {
    // The reader emits strictly increasing record IDs (possibly with gaps).
    // In that order a scalar comparison proves uniqueness even for files.
    // Other callers can supply arbitrary order and still get full validation.
    let mut pending = HashMap::new();
    let mut previous = 0;
    let mut ordered = true;
    for entry in entries {
        if entry.record < 16
            || entry.name.is_empty()
            || matches!(entry.name.as_str(), "." | "..")
            || entry
                .name
                .as_bytes()
                .iter()
                .any(|b| matches!(b, b'\\' | b'/' | 0))
        {
            return None;
        }
        ordered &= entry.record > previous;
        previous = entry.record;
        if entry.is_directory {
            pending.insert(entry.record, entry);
        }
    }
    if !ordered {
        let mut seen = HashSet::with_capacity(entries.len());
        if entries.iter().any(|entry| !seen.insert(entry.record)) {
            return None;
        }
    }

    // Only directory IDs can own bytes. None denotes known NTFS metadata.
    // Store the final path and the relative UTF-16 length separately to
    // preserve the existing conservative prefix/separator allowance.
    struct Directory {
        path: String,
        units: usize,
        stat: crate::Stat,
    }
    let mut directories = HashMap::with_capacity(pending.len() + 1);
    directories.insert(
        ROOT_RECORD,
        Some(Directory {
            path: root_prefix.to_owned(),
            units: 0,
            stat: crate::Stat::default(),
        }),
    );
    let prefix_units = root_prefix.encode_utf16().count();
    let mut chain = Vec::new();
    for directory in entries.iter().filter(|entry| entry.is_directory) {
        let mut current = directory.record;
        while current >= 16 && !directories.contains_key(&current) {
            // Removing before descent also detects cycles: revisiting a node
            // on this chain finds it in neither pending nor resolved.
            let entry = pending.remove(&current)?;
            chain.push(entry);
            current = entry.parent;
        }
        for entry in chain.drain(..).rev() {
            let parent = directories.get(&entry.parent).and_then(Option::as_ref);
            let resolved = if let Some(parent) = parent {
                let units = parent.units
                    + usize::from(parent.units != 0)
                    + entry.name.encode_utf16().count();
                if units + prefix_units + 1 > 32767 {
                    return None;
                }
                let mut path = String::with_capacity(parent.path.len() + entry.name.len() + 1);
                path.push_str(&parent.path);
                if !path.ends_with('\\') && !path.ends_with('/') {
                    path.push('\\');
                }
                path.push_str(&entry.name);
                Some(Directory {
                    path,
                    units,
                    stat: crate::Stat::default(),
                })
            } else {
                // The walk above only stops at a resolved ID or a metadata
                // record below 16. A missing user parent has already failed.
                None
            };
            directories.insert(entry.record, resolved);
        }
    }
    drop(pending);
    let mut total = crate::Stat::default();
    for file in entries.iter().filter(|entry| !entry.is_directory) {
        if file.parent < 16 && file.parent != ROOT_RECORD {
            continue;
        }
        let Some(Directory { stat, .. }) = directories.get_mut(&file.parent)? else {
            continue;
        };
        let physical = if compute_physical {
            file.sizes.allocated_size
        } else {
            file.sizes.real_size
        };
        // Checking the complete sum also prevents overflow during later rollup.
        total.files = total.files.checked_add(1)?;
        total.logical = total.logical.checked_add(file.sizes.real_size)?;
        total.physical = total.physical.checked_add(physical)?;
        stat.files = stat.files.checked_add(1)?;
        stat.logical = stat.logical.checked_add(file.sizes.real_size)?;
        stat.physical = stat.physical.checked_add(physical)?;
    }
    // Materialize and hash each output path once, including empty directories
    // and the volume root. Do not merge two distinct IDs with the same path.
    let mut map = crate::StatMap::default();
    map.reserve(directories.len());
    for Directory { path, stat, .. } in directories.into_values().flatten() {
        if map.insert(PathBuf::from(path), stat).is_some() {
            return None;
        }
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    include!("mft_reader/aggregate_safety_tests.rs");
    use std::collections::BTreeMap;

    use super::{
        super::{
            mft::DataSizes,
            mft_reader::{self, SizeSource},
        },
        *,
    };

    fn entry(id: u64, parent: u64, name: &str, directory: bool) -> Entry {
        Entry {
            record: id,
            parent,
            name: name.into(),
            is_directory: directory,
            sizes: DataSizes {
                real_size: id + 1,
                allocated_size: id * 4096,
            },
            hard_link_count: 1,
            data_flags: 0,
            size_source: SizeSource::default(),
        }
    }

    fn values(map: crate::StatMap) -> BTreeMap<PathBuf, (u64, u64, u64)> {
        map.into_iter()
            .map(|(path, stat)| (path, (stat.files, stat.logical, stat.physical)))
            .collect()
    }

    fn oracle(entries: &[Entry], prefix: &str, links: bool, physical: bool) -> crate::StatMap {
        mft_reader::to_stat_map(
            entries,
            &mft_reader::paths_for(entries),
            prefix,
            links,
            physical,
        )
    }

    fn compare(entries: &[Entry]) {
        for prefix in ["C:", "C:\\", "C:/", ""] {
            for links in [false, true] {
                for physical in [false, true] {
                    assert_eq!(
                        values(to_stat_map(entries, prefix, links, physical)),
                        values(oracle(entries, prefix, links, physical))
                    );
                }
            }
        }
    }

    #[test]
    fn root_empty_unordered_and_wide_trees_match_legacy() {
        compare(&[]);
        let mut entries = vec![entry(16, ROOT_RECORD, "empty", true)];
        entries.extend((100..1100).map(|id| entry(id, 17, "file", false)));
        entries.push(entry(17, ROOT_RECORD, "directory", true));
        entries.push(entry(18, ROOT_RECORD, "root-file", false));
        compare(&entries);
    }

    #[test]
    fn checked_aggregation_keeps_direct_totals_by_parent_in_both_size_modes() {
        let mut entries = vec![
            entry(18, 17, "same-name", false),
            entry(19, ROOT_RECORD, "same-name", false),
            entry(20, 16, "same-name", false),
            entry(21, 17, "second", false),
            entry(22, ROOT_RECORD, "empty", true),
            entry(17, 16, "nested", true),
            entry(16, ROOT_RECORD, "dir", true),
        ];
        for _ in 0..2 {
            for physical in [false, true] {
                let map = values(try_to_stat_map(&entries, "C:\\", physical).unwrap());
                assert_eq!(map.len(), 4);
                let bytes = |n: u64, logical: u64| if physical { n * 4096 } else { logical };
                assert_eq!(map[&PathBuf::from("C:\\")], (1, 20, bytes(19, 20)));
                assert_eq!(map[&PathBuf::from("C:\\dir")], (1, 21, bytes(20, 21)));
                assert_eq!(
                    map[&PathBuf::from("C:\\dir\\nested")],
                    (2, 41, bytes(39, 41))
                );
                assert_eq!(map[&PathBuf::from("C:\\empty")], (0, 0, 0));
            }
            entries.reverse();
        }
    }

    #[test]
    fn record_order_is_optional_but_file_and_directory_ids_must_be_unique() {
        let mut records = vec![
            entry(19, 50, "child", false),
            entry(35, ROOT_RECORD, "root-file", false),
            entry(50, ROOT_RECORD, "dir", true),
        ];
        let expected = values(try_to_stat_map(&records, "C:", true).unwrap());
        records.reverse();
        assert_eq!(
            values(try_to_stat_map(&records, "C:", true).unwrap()),
            expected
        );
        for id in [19, 35, 50] {
            records.push(entry(id, ROOT_RECORD, "other", false));
            assert!(try_to_stat_map(&records, "C:", true).is_none());
            records.pop();
        }
    }

    #[test]
    fn cached_utf16_budget_includes_each_separator_and_surrogate_pair() {
        let mut entries = vec![
            entry(16, 99, "𠮷", true),
            entry(99, ROOT_RECORD, "親", true),
        ];
        // "C:" + conservative separator + 親 + separator + 2 UTF-16 units.
        entries[0].name.push_str(&"x".repeat(32767 - 7));
        for _ in 0..2 {
            let map = try_to_stat_map(&entries, "C:", true).unwrap();
            assert_eq!(map.len(), 3);
            assert!(map.contains_key(&PathBuf::from(format!(
                "C:\\親\\𠮷{}",
                "x".repeat(32767 - 7)
            ))));
            let index = entries.iter().position(|e| e.record == 16).unwrap();
            entries[index].name.push('x');
            assert!(try_to_stat_map(&entries, "C:", true).is_none());
            entries[index].name.pop();
            entries.reverse();
        }
    }

    #[test]
    fn checked_aggregation_rejects_overflow_across_different_parents() {
        let mut entries = vec![
            entry(16, ROOT_RECORD, "dir", true),
            entry(17, ROOT_RECORD, "a", false),
            entry(18, 16, "b", false),
        ];
        entries[1].sizes.allocated_size = u64::MAX;
        assert!(try_to_stat_map(&entries, "C:\\", true).is_none());
        assert!(try_to_stat_map(&entries, "C:\\", false).is_some());
        entries[1].sizes.real_size = u64::MAX;
        assert!(try_to_stat_map(&entries, "C:\\", false).is_none());
    }

    #[test]
    fn duplicate_ids_path_collisions_and_nondirectory_parents_match_legacy() {
        let entries = vec![
            entry(16, ROOT_RECORD, "old-name", true),
            entry(17, ROOT_RECORD, "same", true),
            entry(18, 16, "a", false),
            entry(19, 17, "b", false),
            entry(16, ROOT_RECORD, "same", false),
            entry(20, ROOT_RECORD, "", true),
            entry(21, 20, "nested", true),
            entry(22, 21, "c", false),
            entry(23, ROOT_RECORD, "\\nested", true),
            entry(24, 23, "d", false),
        ];
        compare(&entries);
    }

    #[test]
    fn orphan_cycles_and_invalid_first_hardlink_do_not_lose_valid_bytes() {
        let mut entries = vec![
            entry(16, 9999, "orphan", true),
            entry(17, 18, "cycle-a", true),
            entry(18, 17, "cycle-b", true),
            entry(19, 19, "self", true),
            entry(20, 16, "lost", false),
            entry(21, 17, "cycle-file", false),
            entry(22, 19, "self-file", false),
            entry(23, 16, "invalid-link", false),
            entry(23, ROOT_RECORD, "valid-link", false),
            entry(23, ROOT_RECORD, "second-link", false),
        ];
        for entry in entries.iter_mut().filter(|entry| entry.record == 23) {
            entry.hard_link_count = 2;
        }
        compare(&entries);
    }

    #[test]
    fn memoization_preserves_the_255_component_limit_in_both_orders() {
        let mut entries = Vec::new();
        let mut parent = ROOT_RECORD;
        for depth in 1..=258 {
            let record = 1000 + depth;
            entries.push(entry(record, parent, "d", true));
            entries.push(entry(2000 + depth, record, "f", false));
            parent = record;
        }
        compare(&entries);
        entries.reverse();
        compare(&entries);
    }

    #[test]
    #[ignore = "CPU aggregation benchmark; run in release separately from other workloads"]
    fn benchmark_parent_id_aggregation() {
        let mut entries = Vec::new();
        let mut parent = ROOT_RECORD;
        for id in 16..48 {
            entries.push(entry(id, parent, "directory", true));
            parent = id;
        }
        entries.extend((1000..101000).map(|id| entry(id, parent, "file-name", false)));
        let expected = values(oracle(&entries, "C:\\", false, true));
        for round in 0..6 {
            for optimized in if round % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let start = std::time::Instant::now();
                let result = if optimized {
                    try_to_stat_map(&entries, "C:\\", true).unwrap()
                } else {
                    oracle(&entries, "C:\\", false, true)
                };
                let elapsed = start.elapsed();
                assert_eq!(values(result), expected);
                eprintln!("mft_aggregate round={round} optimized={optimized} files=100000 depth=32 elapsed_ns={}", elapsed.as_nanos());
            }
        }
    }
}
