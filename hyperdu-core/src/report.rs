//! Shared directory-report formats for CLI and GUI.
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

use serde::{
    ser::{SerializeSeq, Serializer},
    Serialize,
};

use crate::{
    classify::{CategoryStats, TypeStatistics},
    Stat,
};

#[derive(Serialize)]
struct Row<'a> {
    path: &'a Path,
    logical: u64,
    physical: u64,
    files: u64,
}

/// Write a JSON array without materializing a second copy of the rows.
pub fn write_json(writer: impl Write, rows: &[(PathBuf, Stat)]) -> anyhow::Result<()> {
    write_json_iter(writer, rows.iter())
}

/// Write borrowed rows in iterator order, including views sorted independently
/// of the original storage.
pub fn write_json_iter<'a>(
    writer: impl Write,
    rows: impl ExactSizeIterator<Item = &'a (PathBuf, Stat)>,
) -> anyhow::Result<()> {
    let mut serializer = serde_json::Serializer::pretty(writer);
    let mut sequence = serializer.serialize_seq(Some(rows.len()))?;
    for (path, s) in rows {
        sequence.serialize_element(&Row {
            path,
            logical: s.logical,
            physical: s.physical,
            files: s.files,
        })?;
    }
    sequence.end()?;
    Ok(())
}

// The CLI used to pass a serde_json::Value to to_string_pretty. Keep its
// lexicographic object keys without building a tree or cloning paths.
#[derive(Serialize)]
struct ClassificationReport<'a> {
    #[serde(serialize_with = "ordered_counts")]
    by_category: &'a HashMap<String, CategoryStats>,
    #[serde(serialize_with = "ordered_counts")]
    by_extension: &'a HashMap<String, CategoryStats>,
    #[serde(serialize_with = "largest_groups")]
    top_consumers: &'a BTreeMap<u64, Vec<PathBuf>>,
}

fn ordered_counts<S: Serializer>(
    counts: &HashMap<String, CategoryStats>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Counts {
        bytes: u64,
        files: u64,
    }
    let mut rows: Vec<_> = counts.iter().collect();
    rows.sort_unstable_by_key(|(key, _)| *key);
    serializer.collect_map(rows.into_iter().map(|(key, count)| {
        (
            key,
            Counts {
                bytes: count.bytes,
                files: count.files,
            },
        )
    }))
}

fn largest_groups<S: Serializer>(
    groups: &BTreeMap<u64, Vec<PathBuf>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Group<'a> {
        paths: &'a [PathBuf],
        size: u64,
    }
    serializer.collect_seq(
        groups
            .iter()
            .rev()
            .take(200)
            .map(|(&size, paths)| Group { paths, size }),
    )
}

fn write_classification_json(writer: impl Write, stats: &TypeStatistics) -> io::Result<()> {
    let mut writer = BufWriter::with_capacity(64 * 1024, writer);
    serde_json::to_writer_pretty(
        &mut writer,
        &ClassificationReport {
            by_category: &stats.by_category,
            by_extension: &stats.by_extension,
            top_consumers: &stats.top_consumers,
        },
    )?;
    writer.flush()
}

/// Save the classification report with all paths in the 200 largest size groups.
/// Validate the selected paths before opening the destination. Keep the
/// CLI's original file permissions and support for symlinks and pipes.
pub fn save_classification_json(path: &Path, stats: &TypeStatistics) -> io::Result<()> {
    for paths in stats.top_consumers.values().rev().take(200) {
        if paths.iter().any(|path| path.to_str().is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "classification report path is not valid UTF-8",
            ));
        }
    }
    write_classification_json(std::fs::File::create(path)?, stats)
}

/// Write path/logical/physical/files columns, prefixing formula-like CSV paths
/// with an apostrophe for spreadsheet safety. JSON preserves the original path.
pub fn write_csv(writer: impl Write, rows: &[(PathBuf, Stat)]) -> anyhow::Result<()> {
    write_csv_iter(writer, rows.iter())
}

/// Write borrowed rows in iterator order with the same header, quoting and
/// spreadsheet protection as [`write_csv`].
pub fn write_csv_iter<'a>(
    writer: impl Write,
    rows: impl Iterator<Item = &'a (PathBuf, Stat)>,
) -> anyhow::Result<()> {
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(writer);
    writer.write_record(["path", "logical", "physical", "files"])?;
    for (path, s) in rows {
        let path = spreadsheet_text(path.to_string_lossy());
        // Let csv format the integers directly, avoiding three Strings per row.
        writer.serialize((path.as_ref(), s.logical, s.physical, s.files))?;
    }
    writer.flush()?;
    Ok(())
}

fn spreadsheet_text(value: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    // Importers may ignore whitespace before a formula; control prefixes also
    // need protection. Preserve the original text after the apostrophe.
    let trimmed = value.trim_start_matches(char::is_whitespace);
    if matches!(trimmed.chars().next(), Some('=' | '+' | '-' | '@'))
        || matches!(value.chars().next(), Some('\t' | '\r' | '\n'))
    {
        std::borrow::Cow::Owned(format!("'{value}"))
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn legacy_classification(stats: &TypeStatistics) -> Vec<u8> {
        serde_json::to_vec_pretty(&serde_json::json!({
            "by_category": stats.by_category,
            "by_extension": stats.by_extension,
            "top_consumers": stats.top_consumers.iter().rev().take(200)
                .map(|(size, paths)| serde_json::json!({"size": size, "paths": paths}))
                .collect::<Vec<_>>()
        }))
        .unwrap()
    }

    #[test]
    fn classification_preserves_pretty_bytes_and_all_ties_at_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        let mut stats = TypeStatistics::default();
        save_classification_json(&path, &stats).unwrap();
        assert_eq!(fs::read(&path).unwrap(), legacy_classification(&stats));

        for size in 1..=205 {
            stats.add(Path::new("z\\\"name\n"), "zip", "archive", size);
        }
        for i in (0..4096).rev() {
            stats.add(Path::new(&format!("同サイズ-{i}.a")), "a", "文書", 6);
        }
        stats.add(Path::new("other"), "", "other", 205);
        let expected = legacy_classification(&stats);
        assert!(expected.len() > 64 * 1024);
        save_classification_json(&path, &stats).unwrap();
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn classification_invalid_path_after_a_full_buffer_keeps_previous_file() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        fs::write(&path, b"previous").unwrap();
        let mut stats = TypeStatistics::default();
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        stats.top_consumers.insert(
            1,
            vec![PathBuf::from("a".repeat(70_000)), PathBuf::from(invalid)],
        );
        assert!(save_classification_json(&path, &stats).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn classification_propagates_final_flush_errors() {
        struct FailFlush<'a>(&'a mut fs::File);
        impl Write for FailFlush<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("injected flush error"))
            }
        }
        let mut file = tempfile::tempfile().unwrap();
        let error = write_classification_json(FailFlush(&mut file), &TypeStatistics::default())
            .unwrap_err();
        assert_eq!(error.to_string(), "injected flush error");
    }

    #[cfg(unix)]
    #[test]
    fn classification_does_not_replace_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, b"previous").unwrap();
        let link = dir.path().join("report.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let stats = TypeStatistics::default();
        save_classification_json(&link, &stats).unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read(&target).unwrap(), legacy_classification(&stats));
    }

    #[test]
    fn borrowed_views_match_slice_bytes_including_quotes_and_formula_prefixes() {
        let rows = [
            (PathBuf::from("=SUM(1,2)"), Stat::default()),
            (
                PathBuf::from("日本語,\"quoted\"\nline"),
                Stat {
                    logical: 7,
                    physical: 16,
                    files: 2,
                },
            ),
        ];
        let expected = [rows[1].clone(), rows[0].clone()];
        let mut json = Vec::new();
        let mut csv = Vec::new();
        write_json(&mut json, &expected).unwrap();
        write_csv(&mut csv, &expected).unwrap();
        let mut borrowed_json = Vec::new();
        let mut borrowed_csv = Vec::new();
        write_json_iter(&mut borrowed_json, rows.iter().rev()).unwrap();
        write_csv_iter(&mut borrowed_csv, rows.iter().rev()).unwrap();
        assert_eq!(borrowed_json, json);
        assert_eq!(borrowed_csv, csv);
        let parsed: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed[1]["path"], "=SUM(1,2)");
        let mut reader = csv::Reader::from_reader(csv.as_slice());
        let mut records = reader.records();
        assert_eq!(
            &records.next().unwrap().unwrap()[0],
            "日本語,\"quoted\"\nline"
        );
        assert_eq!(&records.next().unwrap().unwrap()[0], "'=SUM(1,2)");
    }

    #[test]
    fn both_formats_preserve_special_path_characters_and_totals() {
        let rows = vec![(
            PathBuf::from("a,quoted\"name"),
            Stat {
                logical: 7,
                physical: 16,
                files: 1,
            },
        )];
        let mut json = Vec::new();
        write_json(&mut json, &rows).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(value[0]["logical"], 7);
        assert_eq!(value[0]["path"], "a,quoted\"name");
        let mut csv = Vec::new();
        write_csv(&mut csv, &rows).unwrap();
        let record = csv::Reader::from_reader(csv.as_slice())
            .records()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(&record[0], "a,quoted\"name");
        assert_eq!(&record[2], "16");
    }
    #[test]
    fn csv_neutralizes_formula_prefixes_without_changing_json() {
        for path in [
            "=2+2",
            "+SUM(1,2)",
            "-2+2",
            "@SUM(1,2)",
            "\t=2+2",
            "\r=2+2",
            "\n=2+2",
            "  =2+2",
        ] {
            let rows = vec![(
                PathBuf::from(path),
                Stat {
                    logical: 7,
                    physical: 16,
                    files: 1,
                },
            )];
            let mut output = Vec::new();
            write_csv(&mut output, &rows).unwrap();
            let record = csv::Reader::from_reader(output.as_slice())
                .records()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(&record[0], format!("'{path}"));
            assert_eq!(&record[1], "7");
            let mut json = Vec::new();
            write_json(&mut json, &rows).unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(parsed[0]["path"], path);
        }
    }

    #[test]
    fn csv_preserves_safe_paths_and_quotes_delimiters() {
        for path in [
            "normal",
            "./=2+2",
            "/tmp/+name",
            "C:\\data",
            "'already-text",
            "a,quoted\"name",
            "日本語",
        ] {
            let rows = vec![(PathBuf::from(path), Stat::default())];
            let mut output = Vec::new();
            write_csv(&mut output, &rows).unwrap();
            let record = csv::Reader::from_reader(output.as_slice())
                .records()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(&record[0], path);
        }
    }

    #[test]
    fn csv_preserves_header_quoting_and_full_width_numbers_byte_for_byte() {
        let mut output = Vec::new();
        write_csv(&mut output, &[]).unwrap();
        assert_eq!(output, b"path,logical,physical,files\n");

        let rows = [
            (PathBuf::from("ordinary"), Stat::default()),
            (
                PathBuf::from(" =日本語,\"name\"\nline"),
                Stat {
                    logical: u64::MAX,
                    physical: 1 << 63,
                    files: 42,
                },
            ),
        ];
        output.clear();
        write_csv(&mut output, &rows).unwrap();
        assert_eq!(
            output,
            concat!(
                "path,logical,physical,files\n",
                "ordinary,0,0,0\n",
                "\"' =日本語,\"\"name\"\"\nline\",18446744073709551615,9223372036854775808,42\n"
            )
            .as_bytes()
        );
    }
}
