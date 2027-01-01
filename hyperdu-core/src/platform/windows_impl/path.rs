//! UTF-16 path helpers for the Windows backends.
//!
//! Two forms of every path are needed:
//! * the *display* form (whatever the user passed, joined with `\`), used as
//!   the key in the result map so output matches the input spelling;
//! * the *open* form: absolute, normalized, `\\?\`-prefixed and NUL-terminated,
//!   so `CreateFileW`/`FindFirstFileExW` accept paths longer than `MAX_PATH`.

use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf, Prefix},
    sync::OnceLock,
};

pub(super) const SEP: u16 = b'\\' as u16;
pub(super) const SLASH: u16 = b'/' as u16;
const COLON: u16 = b':' as u16;
const VERBATIM: [u16; 4] = [SEP, SEP, b'?' as u16, SEP];
const VERBATIM_UNC: [u16; 8] = [
    SEP,
    SEP,
    b'?' as u16,
    SEP,
    b'U' as u16,
    b'N' as u16,
    b'C' as u16,
    SEP,
];
const DEVICE_NS: [u16; 4] = [SEP, SEP, b'.' as u16, SEP];

fn cwd() -> &'static Path {
    static CWD: OnceLock<PathBuf> = OnceLock::new();
    CWD.get_or_init(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn push_prefix(out: &mut Vec<u16>, kind: Prefix<'_>) {
    match kind {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
            out.extend_from_slice(&VERBATIM);
            out.push(d as u16);
            out.push(b':' as u16);
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            out.extend_from_slice(&VERBATIM_UNC);
            out.extend(server.encode_wide());
            out.push(SEP);
            out.extend(share.encode_wide());
        }
        Prefix::Verbatim(x) => {
            out.extend_from_slice(&VERBATIM);
            out.extend(x.encode_wide());
        }
        Prefix::DeviceNS(x) => {
            out.extend_from_slice(&DEVICE_NS);
            out.extend(x.encode_wide());
        }
    }
}

fn raw_nul(p: &Path) -> Vec<u16> {
    let mut v: Vec<u16> = p.as_os_str().encode_wide().collect();
    v.push(0);
    v
}

/// Open form of `dir` (see module docs). Relative paths are resolved against
/// the process working directory once; `.`/`..` components are folded because
/// the verbatim prefix disables kernel-side normalization.
pub(super) fn to_wide_for_open(dir: &Path) -> Vec<u16> {
    let abs_storage;
    let p = if dir.is_absolute() {
        dir
    } else {
        abs_storage = cwd().join(dir);
        abs_storage.as_path()
    };
    let mut out: Vec<u16> = Vec::with_capacity(p.as_os_str().len() + 12);
    let mut normals: Vec<&OsStr> = Vec::new();
    let mut has_prefix = false;
    let mut has_root = false;
    for c in p.components() {
        match c {
            Component::Prefix(pc) => {
                push_prefix(&mut out, pc.kind());
                has_prefix = true;
            }
            Component::RootDir => has_root = true,
            Component::CurDir => {}
            Component::ParentDir => {
                normals.pop();
            }
            Component::Normal(n) => normals.push(n),
        }
    }
    if !(has_prefix && has_root) {
        // Drive-relative or otherwise unusual path: let the OS handle it.
        return raw_nul(dir);
    }
    out.push(SEP);
    for (i, n) in normals.iter().enumerate() {
        if i > 0 {
            out.push(SEP);
        }
        out.extend(n.encode_wide());
    }
    out.push(0);
    out
}

/// Builds child paths without re-encoding the parent for every entry.
pub(super) struct ChildPathBuilder {
    disp: Vec<u16>,
    disp_len: usize,
    open: Vec<u16>,
    open_len: usize,
}

impl ChildPathBuilder {
    /// `fallback` is the separator to use when the parent contains none of its
    /// own -- the platform separator for HyperDU's native output, `/` for the
    /// du-compatible modes.
    /// The caller supplies the normalized, NUL-terminated open form of dir.
    pub fn new(dir: &Path, fallback: u16, mut open: Vec<u16>) -> Self {
        let mut disp: Vec<u16> = dir.as_os_str().encode_wide().collect();
        // `C:` names the drive's current directory, and `Path::join` appends no
        // separator after a bare prefix. Inserting one here would silently
        // retarget every child at the drive root and break the parent chain.
        let bare_prefix = disp.last() == Some(&COLON);
        if !bare_prefix && !matches!(disp.last(), Some(&SEP) | Some(&SLASH)) {
            // Follow the separator the parent already uses instead of always
            // appending `\`. Scanning `./root` produced `./root\a\a1` -- a row
            // that spells itself two ways in one line, which is a surprise
            // whichever tool the reader came from.
            //
            // This changes the map KEYS, not only how they render. That is the
            // point: every key inside one operand's subtree then uses a single
            // separator, which is what makes the prefix and strip_prefix work
            // downstream unambiguous.
            let sep = disp
                .iter()
                .rev()
                .copied()
                .find(|&c| c == SEP || c == SLASH)
                .unwrap_or(fallback);
            disp.push(sep);
        }
        debug_assert_eq!(open.last(), Some(&0));
        open.pop(); // NUL
        if !bare_prefix && open.last() != Some(&SEP) {
            open.push(SEP);
        }
        disp.reserve(64);
        // The NT backend usually has file IDs and allocation sizes already.
        // Grow the open buffer only if a child actually needs a path lookup.
        Self {
            disp_len: disp.len(),
            open_len: open.len(),
            disp,
            open,
        }
    }

    /// `dir.join(name)` with a single allocation (the result).
    pub fn path(&mut self, name: &[u16]) -> PathBuf {
        self.disp.truncate(self.disp_len);
        self.disp.extend_from_slice(name);
        PathBuf::from(OsString::from_wide(&self.disp))
    }

    /// NUL-terminated open form of the child; valid until the next call.
    pub fn wide_open(&mut self, name: &[u16]) -> &[u16] {
        self.open.truncate(self.open_len);
        self.open.reserve(name.len() + 1);
        self.open.extend_from_slice(name);
        self.open.push(0);
        &self.open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    #[test]
    fn drive_paths_get_verbatim_prefix_and_backslashes() {
        assert_eq!(
            to_wide_for_open(Path::new("C:/Users/x")),
            w(r"\\?\C:\Users\x")
        );
        assert_eq!(
            to_wide_for_open(Path::new(r"C:\Users\x\")),
            w(r"\\?\C:\Users\x")
        );
        assert_eq!(to_wide_for_open(Path::new(r"C:\")), w(r"\\?\C:\"));
        assert_eq!(to_wide_for_open(Path::new(r"\\?\C:\a")), w(r"\\?\C:\a"));
    }

    #[test]
    fn dot_components_are_folded() {
        assert_eq!(
            to_wide_for_open(Path::new(r"C:\a\..\b\.\c")),
            w(r"\\?\C:\b\c")
        );
    }

    #[test]
    fn unc_paths_use_unc_prefix() {
        assert_eq!(
            to_wide_for_open(Path::new(r"\\server\share\dir")),
            w(r"\\?\UNC\server\share\dir")
        );
    }

    #[test]
    fn relative_paths_are_resolved_against_cwd() {
        let got = to_wide_for_open(Path::new("."));
        let expect = to_wide_for_open(&std::env::current_dir().unwrap());
        assert_eq!(got, expect);
    }

    /// Asserting on the rendered string, not on `PathBuf` equality: `PathBuf`'s
    /// `Eq` and `Hash` normalise separators on Windows, so
    /// `C:/root/x == C:/root\x` is true and a comparison against
    /// `Path::join` can never observe which separator was appended.
    fn rendered(dir: &str, name: &str, fallback: u16) -> String {
        let dir = Path::new(dir);
        let mut b = ChildPathBuilder::new(dir, fallback, to_wide_for_open(dir));
        let name: Vec<u16> = name.encode_utf16().collect();
        b.path(&name).to_string_lossy().into_owned()
    }

    #[test]
    fn drive_relative_children_get_no_separator() {
        // `C:` means "the current directory on C:", not "the root of C:", and
        // `Path::join` appends nothing after a bare prefix either.
        assert_eq!(rendered("C:", "child", SEP), "C:child");
        assert_eq!(rendered("C:", "child", SLASH), "C:child");

        let dir = Path::new("C:");
        let mut b = ChildPathBuilder::new(dir, SEP, to_wide_for_open(dir));
        let name: Vec<u16> = "child".encode_utf16().collect();
        assert_eq!(b.wide_open(&name), &w("C:child")[..]);
    }

    /// The parent's own spelling wins, whichever fallback is offered.
    #[test]
    fn the_appended_separator_follows_the_parent() {
        assert_eq!(rendered("C:/root", "child", SEP), "C:/root/child");
        assert_eq!(rendered(r"C:\root", "child", SLASH), r"C:\root\child");
        // Interior mixing is preserved; only the appended one is decided here.
        assert_eq!(rendered(r"C:\a/b", "child", SEP), r"C:\a/b/child");
    }

    /// Only a parent with no separator at all consults the fallback.
    #[test]
    fn a_separatorless_parent_uses_the_fallback() {
        assert_eq!(rendered("root", "child", SLASH), "root/child");
        assert_eq!(rendered("root", "child", SEP), r"root\child");
    }

    /// The open form stays verbatim-prefixed and all-backslash regardless: a
    /// `\\?\` path disables the kernel's own separator normalisation, so a
    /// forward slash there would not name the same file.
    #[test]
    fn the_open_form_is_always_backslashed() {
        for fallback in [SEP, SLASH] {
            let dir = Path::new("C:/root");
            let mut b = ChildPathBuilder::new(dir, fallback, to_wide_for_open(dir));
            let name: Vec<u16> = "x".encode_utf16().collect();
            assert_eq!(b.wide_open(&name), &w(r"\\?\C:\root\x")[..]);
        }
    }

    #[test]
    fn reuses_the_open_buffer_and_keeps_display_spelling_independent() {
        let dir = Path::new("C:/tmp/../資料");
        let open = to_wide_for_open(dir);
        let ptr = open.as_ptr();
        let mut b = ChildPathBuilder::new(dir, SEP, open);
        assert_eq!(b.open.as_ptr(), ptr);
        for child in ["a-child-long-enough-to-grow-the-buffer", "短", "x"] {
            let name: Vec<_> = child.encode_utf16().collect();
            assert_eq!(b.wide_open(&name), w(&format!(r"\\?\C:\資料\{child}")));
            assert_eq!(
                b.path(&name).to_string_lossy(),
                format!("C:/tmp/../資料/{child}")
            );
        }
    }
}
