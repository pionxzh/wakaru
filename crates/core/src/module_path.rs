/// Resolve a relative module specifier (`./x`, `../y/z.js`) written in
/// `from_filename` to the normalized module key it points at. Returns `None`
/// for bare/package specifiers (`react`, `fs`) that do not name a local module.
pub(crate) fn resolve_relative_specifier(from_filename: &str, spec: &str) -> Option<String> {
    if !(spec.starts_with("./") || spec.starts_with("../")) {
        return None;
    }
    let from = from_filename.replace('\\', "/");
    let mut parts: Vec<&str> = from
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    for part in spec.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// `spec` without its URL query and fragment (`./x.js?v=1`, `./x.js#part`),
/// when it still loads that file as a module. `None` when it is not relative
/// or has neither.
///
/// Deployments add `name=value` parameters to bust caches (`?v=1`,
/// `?dpl=abc`). A parameter without a value asks a bundler for something else
/// made from the file (`?raw`, `?worker`, `?vue&type=script`), so the file's
/// exports say nothing about that import, and the result is `None`.
///
/// A file name may itself hold `?` or `#`, so match `spec` as written first
/// and use this only when that names no known file.
pub(crate) fn without_url_suffix(spec: &str) -> Option<&str> {
    let file = file_part(spec)?;
    let suffix = spec[file.len()..].split('#').next().unwrap_or_default();
    suffix
        .trim_start_matches('?')
        .split('&')
        .filter(|parameter| !parameter.is_empty())
        .all(|parameter| {
            parameter
                .split_once('=')
                .is_some_and(|(_, value)| !value.is_empty())
        })
        .then_some(file)
}

/// `spec` up to its URL query or fragment: the file it names, whatever the
/// query asks for. `None` when it is not relative or has neither.
pub(crate) fn file_part(spec: &str) -> Option<&str> {
    if !(spec.starts_with("./") || spec.starts_with("../")) {
        return None;
    }
    spec.find(['?', '#']).map(|end| &spec[..end])
}

/// [`resolve_relative_specifier`] to a file `contains` holds: `spec` as
/// written, else without its URL query and fragment.
pub(crate) fn resolve_relative_specifier_in(
    contains: impl Fn(&str) -> bool,
    from_filename: &str,
    spec: &str,
) -> Option<String> {
    [Some(spec), without_url_suffix(spec)]
        .into_iter()
        .flatten()
        .filter_map(|spec| resolve_relative_specifier(from_filename, spec))
        .find(|target| contains(target))
}

pub(crate) fn relative_import_specifier(from_filename: &str, target_filename: &str) -> String {
    let from = from_filename.replace('\\', "/");
    let target = target_filename.replace('\\', "/");
    let from_dir: Vec<&str> = from
        .rsplit_once('/')
        .map(|(dir, _)| dir.split('/').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    let target_parts: Vec<&str> = target.split('/').filter(|part| !part.is_empty()).collect();

    let mut common = 0usize;
    while common < from_dir.len()
        && common < target_parts.len()
        && from_dir[common] == target_parts[common]
    {
        common += 1;
    }

    let mut parts = Vec::new();
    parts.extend(std::iter::repeat_n("..", from_dir.len() - common));
    parts.extend(target_parts[common..].iter().copied());

    let path = parts.join("/");
    if path.starts_with("../") {
        path
    } else {
        format!("./{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_specifier_is_relative_to_importing_module() {
        assert_eq!(
            relative_import_specifier("module-200.js", "module-100.js"),
            "./module-100.js"
        );
        assert_eq!(
            relative_import_specifier("module-11111.js", "module-11111/chunk_value.js"),
            "./module-11111/chunk_value.js"
        );
        assert_eq!(
            relative_import_specifier("module-22222/chunk_value.js", "module-44444.js"),
            "../module-44444.js"
        );
        assert_eq!(
            relative_import_specifier("module-22222/chunk_value.js", "module-22222/chunk_other.js"),
            "./chunk_other.js"
        );
        assert_eq!(
            relative_import_specifier("module-22222/chunk_value.js", "module-33333/chunk_extra.js"),
            "../module-33333/chunk_extra.js"
        );
        assert_eq!(
            relative_import_specifier("src/index.js", "src/value.js"),
            "./value.js"
        );
    }

    #[test]
    fn relative_specifier_resolves_from_importing_module() {
        assert_eq!(
            resolve_relative_specifier("src/index.js", "./value.js").as_deref(),
            Some("src/value.js")
        );
        assert_eq!(
            resolve_relative_specifier("src/views/index.js", "../value.js").as_deref(),
            Some("src/value.js")
        );
        assert_eq!(
            resolve_relative_specifier("src/index.js", "../../outside.js"),
            None
        );
        assert_eq!(
            resolve_relative_specifier("index.js", "../outside.js"),
            None
        );
        assert_eq!(resolve_relative_specifier("src/index.js", "react"), None);
    }

    #[test]
    fn url_suffix_is_ignored_only_when_the_written_name_is_unknown() {
        let resolve = |files: &[&str], spec: &str| {
            resolve_relative_specifier_in(|key| files.contains(&key), "src/index.js", spec)
        };
        for spec in [
            "./value.js?v=1",
            "./value.js?v=1&t=2",
            "./value.js#part",
            "./value.js?v=1#part",
        ] {
            assert_eq!(
                resolve(&["src/value.js"], spec).as_deref(),
                Some("src/value.js"),
                "{spec}"
            );
        }
        // A parameter without a value asks for something other than the module.
        for spec in [
            "./value.js?raw",
            "./value.js?raw#part",
            "./value.js?raw=",
            "./value.js?vue&type=script",
            "./value.js?v=1&raw",
        ] {
            assert_eq!(resolve(&["src/value.js"], spec), None, "{spec}");
        }
        assert_eq!(
            resolve(&["src/value.js", "src/value.js?v=1"], "./value.js?v=1").as_deref(),
            Some("src/value.js?v=1")
        );
        assert_eq!(resolve(&["src/value.js"], "./other.js?v=1"), None);
        assert_eq!(resolve(&["src/value.js"], "src/value.js?v=1"), None);
    }
}
