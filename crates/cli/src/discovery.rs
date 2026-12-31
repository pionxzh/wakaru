//! Recursive input-directory discovery for `--unpack`.
//!
//! This module only performs filesystem traversal. Candidates are pushed into
//! `wakaru::UnpackJob` by the caller so detection is not repeated and skipped
//! source text can be released immediately.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Counts produced by a directory scan: how many candidate files were read,
/// how many were detected as bundle/chunk inputs, how many matched a bundle
/// format whose split was refused (kept whole), how many are plain files
/// decompiled as one file, and how many were skipped because they do not parse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectoryScanStats {
    pub scanned: usize,
    pub detected: usize,
    pub refused: usize,
    pub plain: usize,
    pub skipped: usize,
}

/// What a directory scan looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    /// Files that may be a bundle or chunk to unpack.
    BundleInputs,
    /// The modules of an emitted tree, for `debug validate`.
    EmittedModules,
}

/// Recursively collect `.js`/`.mjs`/`.cjs` files under `root`, skipping hidden
/// entries and `node_modules`. Results are sorted by their string path.
pub fn collect_directory_js_inputs(root: &Path) -> Result<Vec<PathBuf>> {
    collect_sorted(root, Scan::BundleInputs)
}

/// Like [`collect_directory_js_inputs`] but for `debug validate`: emitted
/// module trees can carry JSX/TypeScript-family and extensionless filenames,
/// so those are accepted too. Source maps and other extensions stay excluded.
///
/// Emitted paths follow the bundle's own module paths, which can hold hidden
/// names (`node_modules/.pnpm/…`), so hidden entries are read as well. Below
/// one, an extensionless file is not taken for a module: it is far more likely
/// tool data such as `.git/HEAD`.
pub fn collect_validate_inputs(root: &Path) -> Result<Vec<PathBuf>> {
    collect_sorted(root, Scan::EmittedModules)
}

fn collect_sorted(root: &Path, scan: Scan) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    collect_directory_inner(root, &mut paths, scan, false)?;
    paths.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
    Ok(paths)
}

fn collect_directory_inner(
    dir: &Path,
    paths: &mut Vec<PathBuf>,
    scan: Scan,
    below_hidden: bool,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read input directory {}", dir.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("failed to read input directory {}", dir.display()))?;
    entries.sort_by_key(|entry| entry.path());

    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        let hidden = below_hidden || is_hidden_name(&file_name);
        if scan == Scan::BundleInputs && hidden {
            continue;
        }

        if file_type.is_dir() {
            if scan == Scan::BundleInputs && file_name == "node_modules" {
                continue;
            }
            collect_directory_inner(&path, paths, scan, hidden)?;
        } else if file_type.is_file() {
            let accepted = match scan {
                Scan::BundleInputs => is_js_like_input(&path),
                Scan::EmittedModules => {
                    is_emitted_module_file(&path) && !(hidden && path.extension().is_none())
                }
            };
            if accepted {
                paths.push(path);
            }
        }
    }

    Ok(())
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

fn is_js_like_input(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs"))
}

fn is_emitted_module_file(path: &Path) -> bool {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => matches!(
            ext.to_ascii_lowercase().as_str(),
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts"
        ),
        None => path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !is_conventional_text_file_name(name)),
    }
}

/// Extensionless files that package trees carry beside emitted modules and
/// that never hold JavaScript: license, notice, and changelog texts, build
/// recipes, and ownership manifests.
fn is_conventional_text_file_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "LICENSE"
            | "LICENCE"
            | "COPYING"
            | "NOTICE"
            | "PATENTS"
            | "README"
            | "CHANGELOG"
            | "CHANGES"
            | "HISTORY"
            | "AUTHORS"
            | "CONTRIBUTORS"
            | "CODEOWNERS"
            | "MAKEFILE"
            | "DOCKERFILE"
            | "PROCFILE"
    )
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "tests build their own fixtures")]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("wakaru-cli-discovery-test-{name}-{nanos}"))
    }

    #[test]
    fn collect_honors_extensions_and_filters() {
        let dir = temp_test_dir("collect");
        let hidden = dir.join(".git");
        let node_modules = dir.join("node_modules");
        fs::create_dir_all(&hidden).expect("create hidden dir");
        fs::create_dir_all(&node_modules).expect("create node_modules dir");

        fs::write(dir.join("a.js"), "1").expect("write js");
        fs::write(dir.join("b.mjs"), "1").expect("write mjs");
        fs::write(dir.join("c.cjs"), "1").expect("write cjs");
        fs::write(dir.join("d.ts"), "1").expect("write ts (ignored)");
        fs::write(dir.join("e.txt"), "1").expect("write txt (ignored)");
        fs::write(dir.join(".hidden.js"), "1").expect("write hidden file");
        fs::write(hidden.join("inner.js"), "1").expect("write hidden dir file");
        fs::write(node_modules.join("pkg.js"), "1").expect("write node_modules file");

        let collected = collect_directory_js_inputs(&dir).expect("collect");
        let names: Vec<String> = collected
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.js", "b.mjs", "c.cjs"]);

        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn collect_validate_inputs_reads_modules_below_hidden_names() {
        let dir = temp_test_dir("validate-hidden");
        let package = dir.join("node_modules/.pnpm/pkg@1.0.0/node_modules/pkg");
        let git = dir.join(".git");
        fs::create_dir_all(&package).expect("create pnpm package dir");
        fs::create_dir_all(&git).expect("create git dir");

        fs::write(package.join("index.js"), "1").expect("write pnpm module");
        fs::write(package.join("LICENSE"), "MIT").expect("write license (ignored)");
        fs::write(dir.join(".jsx.js"), "1").expect("write hidden module");
        fs::write(git.join("HEAD"), "ref: x").expect("write tool data (ignored)");

        let names: Vec<String> = collect_validate_inputs(&dir)
            .expect("collect")
            .iter()
            .map(|path| {
                path.strip_prefix(&dir)
                    .expect("collected path should be below root")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ".jsx.js",
                "node_modules/.pnpm/pkg@1.0.0/node_modules/pkg/index.js"
            ]
        );

        fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[test]
    fn collect_validate_inputs_accepts_emitted_shapes_and_node_modules() {
        let dir = temp_test_dir("validate");
        let node_modules = dir.join("node_modules/pkg");
        fs::create_dir_all(&dir).expect("create dir");
        fs::create_dir_all(&node_modules).expect("create emitted node_modules dir");

        fs::write(dir.join("a.js"), "import \"./node_modules/pkg/index.js\";").expect("write js");
        fs::write(dir.join("b.jsx"), "1").expect("write jsx");
        fs::write(dir.join("component.tsx"), "1").expect("write tsx");
        fs::write(dir.join("module.mts"), "1").expect("write mts");
        fs::write(dir.join("module"), "1").expect("write extensionless");
        fs::write(dir.join("LICENSE"), "MIT").expect("write license (ignored)");
        fs::write(dir.join("Makefile"), "all:").expect("write makefile (ignored)");
        fs::write(dir.join("map.js.map"), "1").expect("write source map (ignored)");
        fs::write(dir.join(".hidden"), "1").expect("write hidden (ignored)");
        fs::write(node_modules.join("index.js"), "1").expect("write emitted node_modules module");

        let collected = collect_validate_inputs(&dir).expect("collect");
        let names: Vec<String> = collected
            .iter()
            .map(|p| {
                p.strip_prefix(&dir)
                    .expect("collected path should be below root")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            vec![
                "a.js",
                "b.jsx",
                "component.tsx",
                "module",
                "module.mts",
                "node_modules/pkg/index.js"
            ]
        );

        let modules: Vec<(String, String)> = collected
            .iter()
            .map(|path| {
                let relative = path
                    .strip_prefix(&dir)
                    .expect("collected path should be below root")
                    .to_string_lossy()
                    .replace('\\', "/");
                let source = fs::read_to_string(path).expect("read collected module");
                (relative, source)
            })
            .collect();
        assert_eq!(wakaru_core::validate_output_modules(&modules), vec![]);

        fs::remove_dir_all(&dir).expect("remove temp dir");
    }
}
