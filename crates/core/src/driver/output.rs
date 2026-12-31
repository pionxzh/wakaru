//! Pure output-path computation for unpacker module filenames.
//!
//! These functions translate decompiled module filenames (which originate from
//! untrusted bundle contents) into safe relative paths and disambiguate case
//! collisions. They perform no filesystem I/O — the genuine fs operations
//! (directory creation, symlink-resolving canonicalization, and file writes)
//! that wrap these helpers live in the CLI, since they are an application
//! concern and the only other core consumer (wasm) runs in the browser.
//!
//! Every bundle- or input-derived path is split by [`split_logical_path`], which
//! reads `/` and `\` as separators on every platform. Splitting with
//! `std::path` instead differs by platform: on Unix `..\..\x` is one ordinary
//! component, so a check that passes there is undone by a later rewrite of `\`
//! to `/`. Two policies sit on the one splitter:
//!
//! - [`sanitize_relative_path`] drops what cannot stay (`..`, a root, a drive)
//!   and keeps the rest, for names a producer derives from bundle text. That
//!   includes a name built around a module id (`module-node:fs.js`) or a
//!   binding (`con.js`): the producer cleans the whole name, before its
//!   deduplication, so import specifiers are written with the final name;
//! - [`safe_relative_module_name`] rejects any of them, for the final check
//!   before a name is returned or written.
//!
//! The CLI then performs a second, filesystem-level canonicalization pass to
//! catch symlink escapes a lexical check cannot.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

/// One segment of a path split by [`split_logical_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathSegment<'a> {
    Normal(&'a str),
    Parent,
}

/// A path split the same way on every platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogicalPath<'a> {
    /// The path started at a root, a drive (`C:`), or a UNC or verbatim
    /// prefix (`\\server\share`, `\\?\C:`), so it names no relative location.
    pub anchored: bool,
    /// Segments in order; empty and `.` segments are already gone.
    pub segments: Vec<PathSegment<'a>>,
}

/// Split `raw` with `/` and `\` as separators, independent of the host.
///
/// A leading separator marks the path anchored, and so does a drive opening
/// the first segment that is not `.`: `C:\x`, `C:x`, `./C:x`, and `/C:/x` (the
/// path of a `file:` URL). After a leading separator, a verbatim `?` segment
/// is part of the prefix too, so `\\?\C:\x` keeps only `x`. The drive is
/// removed from the segments.
///
/// A drive is a letter and a colon at the start of a segment, so `a:b.js` as a
/// first segment counts as one: Windows reads it as the drive-relative path
/// `b.js` on drive `a:`, and the result must not depend on the host.
pub(crate) fn split_logical_path(raw: &str) -> LogicalPath<'_> {
    let mut anchored = raw.starts_with(['/', '\\']);
    let mut parts = raw
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .peekable();
    if anchored {
        parts.next_if_eq(&"?");
    }
    let mut segments = Vec::new();
    if let Some(rest) = parts.peek().and_then(|first| strip_drive(first)) {
        anchored = true;
        parts.next();
        if !matches!(rest, "" | ".") {
            segments.push(path_segment(rest));
        }
    }
    segments.extend(parts.map(path_segment));
    LogicalPath { anchored, segments }
}

fn path_segment(part: &str) -> PathSegment<'_> {
    if part == ".." {
        PathSegment::Parent
    } else {
        PathSegment::Normal(part)
    }
}

/// The rest of `part` after a leading drive (`C:`), if it has one.
fn strip_drive(part: &str) -> Option<&str> {
    match part.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => Some(&part[2..]),
        _ => None,
    }
}

/// Convert a bundler-provided path into a relative output path, dropping what
/// cannot stay: `..` segments, a root, and a drive or UNC prefix.
///
/// This is component-based instead of replacement-based so overlapping strings
/// like `....//foo` cannot turn into `../foo` after a single sanitation pass.
/// Each kept component is also made writable on Windows (see
/// [`windows_safe_path_component`]). Returns `fallback` when nothing is left.
/// The result always passes [`safe_relative_module_name`] unchanged (or is
/// `fallback`).
pub fn sanitize_relative_path(raw: &str, fallback: &str) -> String {
    let parts: Vec<String> = relative_parts(raw)
        .into_iter()
        .map(windows_safe_path_component)
        .collect();
    if parts.is_empty() {
        fallback.to_string()
    } else {
        parts.join("/")
    }
}

/// The last segment of `raw` as a file name, cleaned like
/// [`sanitize_relative_path`].
pub fn sanitize_file_name(raw: &str, fallback: &str) -> String {
    let sanitized = sanitize_relative_path(raw, fallback);
    // Clean the last segment again on its own: `dir/a:b.js` ends in a segment
    // that reads as a drive once it stands first.
    sanitize_relative_path(sanitized.rsplit('/').next().unwrap_or_default(), fallback)
}

/// The ordinary segments of `raw`, with dropped `..` segments and drives.
///
/// Dropping a leading `..` can bring a drive-like segment to the front
/// (`../x:y.js`), which would read as anchored once joined, so a drive is
/// stripped from the first kept segment until none is left.
fn relative_parts(raw: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = split_logical_path(raw)
        .segments
        .into_iter()
        .filter_map(|segment| match segment {
            PathSegment::Normal(part) => Some(part),
            PathSegment::Parent => None,
        })
        .collect();
    while let Some(rest) = parts.first().and_then(|first| strip_drive(first)) {
        match rest {
            "" | "." | ".." => {
                parts.remove(0);
            }
            rest => parts[0] = rest,
        }
    }
    parts
}

/// Replace what Win32 rejects or silently rewrites in a path component: the
/// characters `<>:"|?*` and ASCII controls, a trailing dot or space (Win32
/// strips it, so the file on disk would not match the import specifier), and
/// a reserved device stem (`con.js`, `NUL`, `com1.txt`).
///
/// The replacement is `_`, not a `%XX` escape: emitted filenames are also
/// relative import specifiers, and ESM resolution percent-decodes a
/// specifier, so `./a%22b.js` would load `a"b.js` instead of the file
/// written. Distinct names that collapse to one spelling are separated by
/// the callers' filename deduplication.
fn windows_safe_path_component(component: &str) -> String {
    let mut safe: String = component
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
            _ => ch,
        })
        .collect();
    if safe.ends_with(['.', ' ']) {
        safe.pop();
        safe.push('_');
    }
    if is_windows_device_stem(safe.split('.').next().unwrap_or_default()) {
        safe.insert(0, '_');
    }
    safe
}

fn is_windows_device_stem(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && matches!(upper.as_bytes()[3], b'1'..=b'9')
        }
    }
}

/// Validate a module filename and return it as a normalized, slash-separated
/// relative name.
///
/// Rejects `..` segments, a root, and a drive or UNC prefix, written with
/// either separator on any platform. `.` and empty segments are dropped. An
/// empty result is also rejected.
pub fn safe_relative_module_name(filename: &str) -> Result<String> {
    let path = split_logical_path(filename);
    if path.anchored || path.segments.contains(&PathSegment::Parent) {
        bail!("unsafe module filename {filename:?}: path escapes output directory");
    }
    let parts: Vec<&str> = path
        .segments
        .iter()
        .filter_map(|segment| match segment {
            PathSegment::Normal(part) => Some(*part),
            PathSegment::Parent => None,
        })
        .collect();
    if parts.is_empty() {
        bail!("unsafe module filename {filename:?}: empty output path");
    }
    Ok(parts.join("/"))
}

/// The key two output filenames share when they would be one file on a
/// case-insensitive filesystem; every filename deduplication compares these.
///
/// NTFS and the default macOS filesystems fold case across Unicode, not only
/// ASCII, so `É.js` and `é.js` are one file there. Folding with Unicode
/// lowercase can only over-match (an extra `_2`), while ASCII folding
/// under-matches and lets one file overwrite the other. Unicode normalization
/// (precomposed vs decomposed accents) is not folded.
pub fn filename_case_key(name: &str) -> String {
    name.to_lowercase()
}

/// One spelling for each output directory.
///
/// `b/x.js` and `B/y.js` are different files everywhere, but a
/// case-insensitive filesystem writes both below one directory. The emitted
/// names and imports would then disagree with the disk, and break once the tree
/// is copied to a case-sensitive filesystem. The first spelling seen wins. Only
/// the case of a name changes, so names with distinct [`filename_case_key`]s
/// stay distinct.
#[derive(Default)]
pub(crate) struct DirectorySpellings {
    /// Case key of a directory path → the path as it is spelled.
    by_key: crate::collections::HashMap<String, String>,
}

impl DirectorySpellings {
    /// `filename` with its directories spelled as they were first seen.
    pub(crate) fn unify(&mut self, filename: &str) -> String {
        let Some((directories, file)) = filename.rsplit_once('/') else {
            return filename.to_string();
        };
        let mut directory = String::new();
        for component in directories.split('/') {
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(component);
            directory = self
                .by_key
                .entry(filename_case_key(&directory))
                .or_insert(directory)
                .clone();
        }
        format!("{directory}/{file}")
    }
}

/// [`safe_relative_module_name`] as a path, for joining below an output root.
pub fn safe_relative_module_path(filename: &str) -> Result<PathBuf> {
    safe_relative_module_name(filename).map(PathBuf::from)
}

/// Return a path that hasn't been used yet, disambiguating case collisions.
///
/// `seen` stores the lowercased string representation of every path already
/// claimed.  When a collision is detected the stem gets a numeric suffix:
/// `foo.js` → `foo_2.js` → `foo_3.js` …
pub fn deduplicate_path(path: &Path, seen: &mut std::collections::HashSet<String>) -> PathBuf {
    let key = filename_case_key(&path.to_string_lossy());
    if seen.insert(key) {
        return path.to_path_buf();
    }
    // Collision — append _N before the extension.
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("js");
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut n = 2u32;
    loop {
        let candidate = parent.join(format!("{stem}_{n}.{ext}"));
        let candidate_key = filename_case_key(&candidate.to_string_lossy());
        if seen.insert(candidate_key) {
            return candidate;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn safe_relative_module_path_rejects_parent_components() {
        let err = safe_relative_module_path("../escape.js").expect_err("parent should reject");
        assert!(err.to_string().contains("path escapes output directory"));
    }

    #[test]
    fn safe_relative_module_path_rejects_absolute_paths() {
        let absolute = format!(
            "{}tmp{}escape.js",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        );
        let err = safe_relative_module_path(&absolute).expect_err("absolute should reject");
        assert!(err.to_string().contains("path escapes output directory"));
    }

    #[test]
    fn safe_relative_module_path_strips_current_dir_components() {
        let path = safe_relative_module_path("./src/./index.js").expect("relative path is safe");
        assert_eq!(path, PathBuf::from("src").join("index.js"));
    }

    #[test]
    fn logical_paths_split_on_both_separators_on_every_platform() {
        use PathSegment::{Normal, Parent};
        for (raw, anchored, segments) in [
            (r"..\..\x.js", false, vec![Parent, Parent, Normal("x.js")]),
            (
                "src/./a//b.js",
                false,
                vec![Normal("src"), Normal("a"), Normal("b.js")],
            ),
            (r"C:\src\a.js", true, vec![Normal("src"), Normal("a.js")]),
            ("C:a.js", true, vec![Normal("a.js")]),
            ("/tmp/x", true, vec![Normal("tmp"), Normal("x")]),
            (
                r"\\server\share\x",
                true,
                vec![Normal("server"), Normal("share"), Normal("x")],
            ),
            (r"\\?\C:\x", true, vec![Normal("x")]),
            ("src/C:", false, vec![Normal("src"), Normal("C:")]),
            ("./C:x", true, vec![Normal("x")]),
            ("/C:/proj/a.js", true, vec![Normal("proj"), Normal("a.js")]),
            ("C:..", true, vec![Parent]),
            ("ab:c.js", false, vec![Normal("ab:c.js")]),
            ("....//x", false, vec![Normal("...."), Normal("x")]),
        ] {
            assert_eq!(
                split_logical_path(raw),
                LogicalPath { anchored, segments },
                "{raw:?}"
            );
        }
    }

    #[test]
    fn sanitize_relative_path_drops_what_cannot_stay() {
        assert_eq!(
            sanitize_relative_path(r"C:\src\..\a.js", "m.js"),
            "src/a.js"
        );
        assert_eq!(sanitize_relative_path(r"\\?\C:\x.js", "m.js"), "x.js");
        assert_eq!(sanitize_relative_path("/../..", "m.js"), "m.js");
        assert_eq!(sanitize_relative_path("./a:b.js", "m.js"), "b.js");
        assert_eq!(sanitize_relative_path("../x:y.js", "m.js"), "y.js");
        assert_eq!(sanitize_relative_path("/C:/proj/a.js", "m.js"), "proj/a.js");
        assert_eq!(sanitize_relative_path("../C:..", "m.js"), "m.js");
        assert_eq!(sanitize_relative_path("src/D:/a.js", "m.js"), "src/D_/a.js");
    }

    /// Every short string over the characters that matter: what the drop
    /// policy returns, the reject policy accepts unchanged, and it is a plain
    /// relative path on this host too.
    #[test]
    fn sanitized_names_always_pass_the_final_check() {
        const ALPHABET: [char; 7] = ['a', 'C', ':', '/', '\\', '.', '?'];
        let mut inputs = vec![String::new()];
        for _ in 0..6 {
            let longer: Vec<String> = inputs
                .iter()
                .filter(|input| input.len() == inputs.last().map_or(0, String::len))
                .flat_map(|input| ALPHABET.iter().map(move |ch| format!("{input}{ch}")))
                .collect();
            inputs.extend(longer);
        }
        for raw in &inputs {
            let sanitized = sanitize_relative_path(raw, "m.js");
            let checked = safe_relative_module_name(&sanitized)
                .unwrap_or_else(|error| panic!("{raw:?} -> {sanitized:?}: {error}"));
            assert_eq!(checked, sanitized, "{raw:?}");
            assert!(
                Path::new(&checked)
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_))),
                "{raw:?} -> {checked:?} is not a plain relative path on this host"
            );
        }
    }

    #[test]
    fn safe_relative_module_name_rejects_traversal_with_either_separator() {
        for unsafe_name in [
            r"..\escape.js",
            r"src\..\..\escape.js",
            r"\escape.js",
            "C:/escape.js",
            "C:escape.js",
            r"\\server\share\escape.js",
        ] {
            let err = safe_relative_module_name(unsafe_name).expect_err(unsafe_name);
            assert!(
                err.to_string().contains("path escapes output directory"),
                "{unsafe_name:?}: {err}"
            );
        }
        assert_eq!(
            safe_relative_module_name(r".\src\index.js").expect("relative name is safe"),
            "src/index.js"
        );
    }

    #[test]
    fn safe_relative_module_path_rejects_empty() {
        let err = safe_relative_module_path(".").expect_err("empty should reject");
        assert!(err.to_string().contains("empty output path"));
    }

    #[test]
    fn deduplicate_path_appends_numeric_suffix_on_collision() {
        let mut seen = HashSet::default();
        let first = deduplicate_path(Path::new("src/index.js"), &mut seen);
        let second = deduplicate_path(Path::new("src/index.js"), &mut seen);
        let third = deduplicate_path(Path::new("src/index.js"), &mut seen);

        assert_eq!(first, PathBuf::from("src/index.js"));
        assert_eq!(second, PathBuf::from("src/index_2.js"));
        assert_eq!(third, PathBuf::from("src/index_3.js"));
    }

    #[test]
    fn every_filename_dedup_folds_unicode_case() {
        use crate::unpacker::emit_esm::{dedup_filename, FilenameDedupStyle};
        for style in [
            FilenameDedupStyle::Flat,
            FilenameDedupStyle::PathAware {
                fallback_stem: "module",
            },
        ] {
            let mut seen = HashSet::default();
            assert_eq!(dedup_filename("src/É.js", &mut seen, style), "src/É.js");
            assert_eq!(dedup_filename("src/é.js", &mut seen, style), "src/é_2.js");
        }
        let mut seen = HashSet::default();
        deduplicate_path(Path::new("src/É.js"), &mut seen);
        assert_eq!(
            deduplicate_path(Path::new("src/é.js"), &mut seen),
            PathBuf::from("src/é_2.js")
        );
    }

    #[test]
    fn directories_keep_their_first_spelling() {
        let mut spellings = DirectorySpellings::default();
        for (name, expected) in [
            ("b/Qo.js", "b/Qo.js"),
            ("B/qT.js", "b/qT.js"),
            ("B/Sub/x.js", "b/Sub/x.js"),
            ("b/sub/Deep/y.js", "b/Sub/Deep/y.js"),
            ("É/a.js", "É/a.js"),
            ("é/b.js", "É/b.js"),
            // A file is not a directory, and keeps its own case.
            ("B.js", "B.js"),
            ("c/b.js", "c/b.js"),
        ] {
            assert_eq!(spellings.unify(name), expected);
        }
    }

    #[test]
    fn deduplicate_path_is_case_insensitive() {
        let mut seen = HashSet::default();
        let first = deduplicate_path(Path::new("src/Index.js"), &mut seen);
        let second = deduplicate_path(Path::new("src/index.js"), &mut seen);

        assert_eq!(first, PathBuf::from("src/Index.js"));
        assert_eq!(second, PathBuf::from("src/index_2.js"));
    }
}
