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

    struct Node<'a> {
        stat: &'a mut Stat,
        parent: Option<usize>,
        pending: usize,
    }

    let mut nodes = Vec::with_capacity(map.len());
    let mut index = HashMap::<&Path, usize>::with_capacity(map.len());
    for (path, stat) in &mut map {
        index.insert(path, nodes.len());
        nodes.push(Node {
            stat,
            parent: None,
            pending: 0,
        });
    }
    for (&path, &id) in &index {
        // The immediate parent can be absent, e.g. after a read error.
        if let Some(&parent) = path.ancestors().skip(1).find_map(|p| index.get(p)) {
            nodes[id].parent = Some(parent);
            nodes[parent].pending += 1;
        }
    }
    drop(index);
    for i in 0..nodes.len() {
        let mut child = i;
        while nodes[child].pending == 0 {
            // Consume the edge: a parent reached before its own turn in the
            // outer loop must not be counted a second time.
            let Some(parent) = nodes[child].parent.take() else {
                break;
            };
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
    fn empty_and_single_are_untouched() {
        let empty: StatMap = HashMap::default();
        assert!(rollup_child_to_parent(empty).is_empty());
        let mut single: StatMap = HashMap::default();
        single.insert(PathBuf::from("/x"), stat(3));
        let out = rollup_child_to_parent(single);
        assert_eq!(out[&PathBuf::from("/x")].files, 3);
    }
}
