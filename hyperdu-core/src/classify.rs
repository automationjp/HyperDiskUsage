use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use serde::Serialize;

use crate::{filters::entry_excluded, Options};

#[derive(Clone, Copy, Debug)]
pub enum ClassifyMode {
    Basic,
    Deep,
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct CategoryStats {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Default, Debug, Clone)]
pub struct TypeStatistics {
    pub by_category: HashMap<String, CategoryStats>,
    pub by_extension: HashMap<String, CategoryStats>,
    pub top_consumers: BTreeMap<u64, Vec<PathBuf>>, // size -> paths
}

impl TypeStatistics {
    pub fn add(&mut self, path: &Path, ext: &str, cat: &str, size: u64) {
        self.count(ext, cat, size);
        self.record_path(path.to_path_buf(), size);
    }

    fn count(&mut self, ext: &str, cat: &str, size: u64) {
        fn increment(totals: &mut HashMap<String, CategoryStats>, key: &str, size: u64) {
            // An owned key is only needed on the first occurrence.
            let total = match totals.get_mut(key) {
                Some(total) => total,
                None => totals.entry(key.to_owned()).or_default(),
            };
            total.files += 1;
            total.bytes += size;
        }
        increment(&mut self.by_extension, ext, size);
        increment(&mut self.by_category, cat, size);
    }

    fn record_path(&mut self, path: PathBuf, size: u64) {
        self.top_consumers.entry(size).or_default().push(path);
        if self.top_consumers.len() > 2048 {
            // Preserve the bucket thresholds and every tied path.
            while self.top_consumers.len() > 1024 {
                self.top_consumers.pop_first();
            }
        }
    }
}

fn basic_category_from_ext(ext: &str) -> &'static str {
    // "appimage" is the longest recognized extension. Only fold the lookup
    // key: the extension report retains the original spelling.
    let mut lower = [0; b"appimage".len()];
    if ext.len() > lower.len() {
        return "other";
    }
    lower[..ext.len()].copy_from_slice(ext.as_bytes());
    lower[..ext.len()].make_ascii_lowercase();
    match &lower[..ext.len()] {
        // media
        b"jpg" | b"jpeg" | b"png" | b"gif" | b"webp" | b"bmp" | b"tiff" | b"heic" => "image",
        b"mp4" | b"mkv" | b"mov" | b"avi" | b"wmv" | b"webm" => "video",
        b"mp3" | b"flac" | b"aac" | b"wav" | b"ogg" | b"m4a" => "audio",
        // documents
        b"pdf" | b"doc" | b"docx" | b"xls" | b"xlsx" | b"ppt" | b"pptx" | b"odt" | b"md"
        | b"txt" => "document",
        // archives
        b"zip" | b"7z" | b"rar" | b"tar" | b"gz" | b"bz2" | b"xz" | b"zst" => "archive",
        // code
        b"rs" | b"c" | b"cpp" | b"h" | b"hpp" | b"py" | b"js" | b"ts" | b"go" | b"java" | b"kt"
        | b"swift" | b"rb" | b"php" | b"cs" | b"sh" => "source",
        // packages/binaries
        b"so" | b"dll" | b"dylib" | b"exe" | b"bin" | b"deb" | b"rpm" | b"appimage" => "binary",
        _ => "other",
    }
}

fn deep_category_from_bytes(buf: &[u8]) -> &'static str {
    if let Some(t) = infer::get(buf) {
        let mime = t.mime_type();
        if mime.starts_with("image/") {
            return "image";
        }
        if mime.starts_with("video/") {
            return "video";
        }
        if mime.starts_with("audio/") {
            return "audio";
        }
        if mime == "application/pdf" || mime.starts_with("text/") {
            return "document";
        }
        if mime == "application/zip"
            || mime == "application/x-7z-compressed"
            || mime == "application/x-rar-compressed"
            || mime == "application/x-xz"
            || mime == "application/gzip"
            || mime.contains("x-tar")
        {
            return "archive";
        }
        if mime.starts_with("application/vnd.openxmlformats-officedocument")
            || mime == "application/msword"
            || mime == "application/vnd.ms-excel"
            || mime == "application/vnd.ms-powerpoint"
        {
            return "document";
        }
        if mime == "application/x-executable" || mime == "application/x-sharedlib" {
            return "binary";
        }
        return "other";
    }
    "other"
}

/// Open a file to read its first bytes without updating its access time.
///
/// `O_NOATIME` requires ownership (or CAP_FOWNER), so a rejection is expected
/// on files belonging to other users and falls back to a plain open.
#[cfg(target_os = "linux")]
fn open_for_sniff(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME)
        .open(path)
        .or_else(|e| match e.raw_os_error() {
            Some(libc::EPERM) | Some(libc::EINVAL) => fs::File::open(path),
            _ => Err(e),
        })
}

#[cfg(not(target_os = "linux"))]
fn open_for_sniff(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

pub fn classify_directory(root: &Path, opt: &Options, mode: ClassifyMode) -> TypeStatistics {
    let mut stats = TypeStatistics::default();
    let Ok(entries) = fs::read_dir(root) else {
        return stats;
    };
    // Keep the same depth-first order, including the order of tied paths,
    // without allocating a call frame or a sniff buffer for each level.
    let mut stack = vec![entries];
    let mut head = match mode {
        ClassifyMode::Basic => None,
        ClassifyMode::Deep => Some(vec![0; 8192]),
    };
    while let Some(entries) = stack.last_mut() {
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if entry_excluded(&path, opt) {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        if md.is_dir() {
            // Stack length equals the depth of the child about to be entered.
            if opt.prune_depth == 0 || stack.len() <= opt.prune_depth as usize {
                if let Ok(children) = fs::read_dir(&path) {
                    stack.push(children);
                }
            }
        } else if md.is_file() {
            let size = md.len();
            if size < opt.min_file_size {
                continue;
            }
            let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
            let cat = match head.as_deref_mut() {
                Some(buf) if size > 0 => {
                    let Ok(mut file) = open_for_sniff(&path) else {
                        continue;
                    };
                    let n = file.read(buf).unwrap_or_default();
                    // A short read must never inspect bytes from the previous file.
                    deep_category_from_bytes(&buf[..n])
                }
                _ => basic_category_from_ext(ext),
            };
            stats.count(ext, cat, size);
            stats.record_path(path, size);
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_keeps_original_extensions_ties_and_filter_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("sub/deeper")).unwrap();
        for file in [
            "photo.JPG",
            "sub/other.jpg",
            "sub/deeper/too-deep.jpg",
            "skip.jpg",
        ] {
            fs::write(root.join(file), b"123").unwrap();
        }
        fs::write(root.join("tiny.jpg"), b"1").unwrap();
        fs::write(root.join("program.AppImage"), b"1234").unwrap();
        fs::write(root.join("sub/notes"), b"12345").unwrap();
        let opt = Options {
            prune_depth: 1,
            min_file_size: 3,
            exclude_contains: vec!["skip".into()],
            ..Options::default()
        };
        let stats = classify_directory(root, &opt, ClassifyMode::Basic);
        assert_eq!(stats.by_extension.len(), 4);
        for ext in ["JPG", "jpg", "AppImage", ""] {
            assert_eq!(stats.by_extension[ext].files, 1);
        }
        assert_eq!(stats.by_category["image"].files, 2);
        assert_eq!(stats.by_category["image"].bytes, 6);
        assert_eq!(stats.by_category["binary"].bytes, 4);
        assert_eq!(stats.by_category["other"].bytes, 5);
        let mut tied = stats.top_consumers[&3].clone();
        tied.sort();
        assert_eq!(tied, [root.join("photo.JPG"), root.join("sub/other.jpg")]);
        assert_eq!(basic_category_from_ext("appimagex"), "other");
        assert_eq!(basic_category_from_ext("🦀.zip"), "other");
    }

    #[test]
    fn deep_keeps_empty_file_fallback_and_uses_only_the_current_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("sub")).unwrap();
        // Neither order may let the one-byte file inherit the PDF signature.
        fs::write(root.join("data.jpg"), b"%PDF-1.4\n").unwrap();
        fs::write(root.join("sub/short.jpg"), b"%").unwrap();
        fs::write(root.join("empty.PNG"), b"").unwrap();
        let stats = classify_directory(root, &Options::default(), ClassifyMode::Deep);
        assert_eq!(stats.by_category["document"].bytes, 9);
        assert_eq!(stats.by_category["other"].bytes, 1);
        assert_eq!(stats.by_category["image"].files, 1);
        assert_eq!(stats.by_category["image"].bytes, 0);
        assert_eq!(stats.by_extension["jpg"].files, 2);
        assert_eq!(stats.top_consumers[&0], [root.join("empty.PNG")]);
    }

    #[test]
    fn public_add_keeps_explicit_keys_and_bucket_eviction_order() {
        let mut stats = TypeStatistics::default();
        for size in 1..=2048 {
            stats.add(Path::new("file.bin"), "custom", "named", size);
        }
        assert_eq!(stats.top_consumers.len(), 2048);
        stats.add(Path::new("other"), "custom", "named", 2048);
        stats.add(Path::new("last"), "custom", "named", 2049);
        assert_eq!(stats.top_consumers.len(), 1024);
        assert_eq!(stats.top_consumers.first_key_value().unwrap().0, &1026);
        assert_eq!(
            stats.top_consumers[&2048],
            [PathBuf::from("file.bin"), PathBuf::from("other")]
        );
        assert_eq!(stats.by_category["named"].files, 2050);
        assert_eq!(stats.by_extension["custom"].bytes, 2049 * 2050 / 2 + 2048);
    }
}
