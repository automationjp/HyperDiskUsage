use std::ffi::OsStr;
use std::path::Path;

use ahash::AHashMap as HashMap;

use crate::{Stat, StatMap};

/// Propagate each directory's totals into its nearest recorded ancestor.
///
/// Each directory waits for all recorded children, so a leaf can be charged
/// immediately and a parent is charged once its final child has completed.
/// The original map retains every key and allocation. The extra index borrows
/// the paths while the nodes hold disjoint mutable references to their stats.
pub fn rollup_child_to_parent(mut map: StatMap) -> StatMap {
    if map.len() <= 1 {
        return map;
    }

    // No Vec index can equal usize::MAX. Keep the parent link one word.
    const ROOT: usize = usize::MAX;
    struct Node<'a> {
        path: &'a Path,
        stat: &'a mut Stat,
        parent: usize,
        pending: usize,
    }

    // A normal walk produces exactly the same spelling for a directory and
    // each child's parent. Hash that spelling without parsing components.
    let mut nodes = Vec::with_capacity(map.len());
    let mut index = HashMap::<&OsStr, usize>::with_capacity(map.len());
    for (path, stat) in &mut map {
        index.insert(path.as_os_str(), nodes.len());
        nodes.push(Node {
            path,
            stat,
            parent: ROOT,
            pending: 0,
        });
    }
    let mut missing = 0;
    for id in 0..nodes.len() {
        if let Some(&parent) = nodes[id]
            .path
            .parent()
            .and_then(|p| index.get(p.as_os_str()))
        {
            nodes[id].parent = parent;
            nodes[parent].pending += 1;
        } else {
            missing += 1;
        }
    }
    drop(index);
    // Every edge goes to an immediate parent, so a single unmatched node
    // must be the root of the entire tree. Multiple roots can also signal
    // gaps (e.g. read errors) or equivalent paths with different spellings.
    // Resolve only those links with Path's component-aware equality.
    if missing > 1 {
        let mut normalized: HashMap<_, _> =
            nodes.iter().enumerate().map(|(i, n)| (n.path, i)).collect();
        for id in 0..nodes.len() {
            if nodes[id].parent != ROOT {
                continue;
            }
            let Some(dir) = nodes[id].path.parent() else {
                continue;
            };
            let parent = if let Some(&parent) = normalized.get(dir) {
                parent
            } else if let Some(&parent) = dir.ancestors().skip(1).find_map(|p| normalized.get(p)) {
                // Siblings often share the same missing directory. Reuse the
                // lookup without allowing the cache to grow the table.
                if normalized.len() < normalized.capacity() {
                    normalized.insert(dir, parent);
                }
                parent
            } else {
                continue;
            };
            nodes[id].parent = parent;
            nodes[parent].pending += 1;
        }
    }
    for i in 0..nodes.len() {
        let mut child = i;
        while nodes[child].pending == 0 {
            // Consume the edge: a parent reached before its own turn in the
            // outer loop must not be counted a second time.
            let parent = std::mem::replace(&mut nodes[child].parent, ROOT);
            if parent == ROOT {
                break;
            }
            let total = *nodes[child].stat;
            nodes[parent].stat.add(&total);
            nodes[parent].pending -= 1;
            child = parent;
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn mixed_roots_and_missing_parents_match_independent_prefix_sums() {
        let mut input = StatMap::default();
        for root in ["/a", "/ab", "relative"] {
            let root = PathBuf::from(root);
            input.insert(root.clone(), stat(2));
            for i in 1..=48 {
                let branch = root.join(format!("d{}", i % 8));
                if i % 2 == 0 {
                    input.insert(branch.clone(), stat(i));
                }
                input.insert(branch.join("missing").join(i.to_string()), stat(i));
            }
        }
        input.insert(PathBuf::from(""), stat(1));
        let result = rollup_child_to_parent(input.clone());
        assert_eq!(result.len(), input.len());
        for (dir, actual) in &result {
            // Empty relative paths cannot be ancestors of absolute paths.
            let expected = input
                .iter()
                .filter(|(p, _)| p.ancestors().any(|a| a == dir.as_path()))
                .map(|(_, value)| value.files)
                .sum();
            let want = stat(expected);
            assert_eq!(
                (actual.files, actual.logical, actual.physical),
                (want.files, want.logical, want.physical),
                "{dir:?}"
            );
        }
    }

    fn stat(files: u64) -> Stat {
        Stat {
            logical: files * 10,
            physical: files * 16,
            files,
        }
    }

    #[test]
    fn totals_propagate_up_to_root_only() {
        let root = PathBuf::from("/scan/root");
        let mut m: StatMap = HashMap::default();
        m.insert(root.clone(), stat(1));
        m.insert(root.join("a"), stat(2));
        m.insert(root.join("a").join("b"), stat(4));
        m.insert(root.join("c"), stat(8));
        let out = rollup_child_to_parent(m);
        assert_eq!(out.len(), 4, "no entries above the root are created");
        assert_eq!(out[&root].files, 15);
        assert_eq!(out[&root].physical, 15 * 16);
        assert_eq!(out[&root.join("a")].files, 6);
        assert_eq!(out[&root.join("a").join("b")].files, 4);
        assert_eq!(out[&root.join("c")].files, 8);
        assert!(!out.contains_key(Path::new("/scan")));
    }

    #[test]
    fn equivalent_spellings_and_missing_siblings_keep_the_nearest_ancestor() {
        let mut input = StatMap::default();
        for (path, count) in [
            ("root/", 1),
            ("root//a/.", 2),
            ("root/a/gap/b", 4),
            ("root/./a/gap/c", 8),
            ("root/a/gap/b/leaf", 16),
            ("other", 32),
        ] {
            input.insert(PathBuf::from(path), stat(count));
        }
        let out = rollup_child_to_parent(input);
        assert_eq!(out.len(), 6);
        assert_eq!(out[Path::new("root")].files, 31);
        assert_eq!(out[Path::new("root/a")].files, 30);
        assert_eq!(out[Path::new("root/a/gap/b")].files, 20);
        assert_eq!(out[Path::new("other")].files, 32);
        assert!(!out.contains_key(Path::new("root/a/gap")));
    }

    #[test]
    fn deep_tree_rolls_up_each_edge_once() {
        let mut input = StatMap::default();
        let mut path = PathBuf::from("root");
        for _ in 0..256 {
            input.insert(path.clone(), stat(1));
            path.push("child");
        }
        let out = rollup_child_to_parent(input);
        for (depth, dir) in path.ancestors().skip(1).take(256).enumerate() {
            assert_eq!(out[dir].files, depth as u64 + 1);
        }
    }

    #[test]
    fn empty_and_single_are_untouched() {
        let empty: StatMap = HashMap::default();
        assert!(rollup_child_to_parent(empty).is_empty());
        let mut single: StatMap = HashMap::default();
        single.insert(PathBuf::from("/x"), stat(3));
        let out = rollup_child_to_parent(single);
        assert_eq!(out[&PathBuf::from("/x")].files, 3);
    }
}
