mod common;

use swc_core::common::{sync::Lrc, Mark, SourceMap, GLOBALS};
use swc_core::ecma::transforms::base::fixer::fixer;
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::VisitMutWith;
use wakaru_core::sourcemap_rename::apply_sourcemap_renames;

fn rename_with_map(source: &str, map_json: &str) -> String {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = common::parse_module_with_filename(source, "bundle.js", cm.clone());
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        let sm = wakaru_core::parse_sourcemap(map_json.as_bytes()).expect("source map parses");
        apply_sourcemap_renames(&mut module, &sm, &cm, unresolved_mark);
        module.visit_mut_with(&mut fixer(None));
        common::emit_module(&module, cm)
    })
}

#[test]
fn identifier_inside_a_computed_object_key_votes_for_its_original_name() {
    // The only mapped token is the `a` inside `[a]` on the second line
    // (generated column 11), carrying the original name `key`.
    let source = "var a = 1;\nvar o = { [a]: 2 };\n";
    let map = r#"{
        "version": 3,
        "sources": ["orig.js"],
        "names": ["key"],
        "mappings": ";WACAA"
    }"#;
    let output = rename_with_map(source, map);
    assert!(output.contains("var key = 1;"), "{output}");
    assert!(output.contains("[key]: 2"), "{output}");
}

#[test]
fn non_ascii_text_before_an_identifier_does_not_shift_the_lookup() {
    // `中` is three bytes but one UTF-16 unit, so `c`, `a`, `b` and the `c`
    // reference sit at UTF-16 columns 4, 6, 12 and 14 (byte column of `b` is
    // 14). The original names are `total`, `user`, `count` and `total`.
    let source = "var c,a=\"中\",b=c;\n";
    let map = r#"{
        "version": 3,
        "sources": ["orig.js"],
        "names": ["user", "count", "total"],
        "mappings": "IAAIE,EAAEF,MAAMC,EAAEC"
    }"#;
    let output = rename_with_map(source, map);
    assert!(output.contains("count = total"), "{output}");
    assert!(!output.contains("total_2"), "{output}");
}

#[test]
fn non_ascii_text_before_an_original_identifier_is_skipped_by_utf16_column() {
    // No `names` array: the name is read from the original source, where `é`
    // is two bytes but one UTF-16 unit, so `value` starts at UTF-16 column 19.
    let source = "var a = 1;\n";
    let map = r#"{
        "version": 3,
        "sources": ["orig.js"],
        "sourcesContent": ["const s = 'é'; let value = 1;\n"],
        "names": [],
        "mappings": "IAAmB"
    }"#;
    let output = rename_with_map(source, map);
    assert!(output.contains("var value = 1;"), "{output}");
}

#[test]
fn original_identifier_after_a_non_ascii_line_is_read_at_its_own_column() {
    // No `names` array. `中` on the first original line must not shift the
    // column on the second, where `value` starts at UTF-16 column 4.
    let source = "var a = 1;\n";
    let map = r#"{
        "version": 3,
        "sources": ["orig.js"],
        "sourcesContent": ["const s = '中';\nlet value = 1;\n"],
        "names": [],
        "mappings": "IACI"
    }"#;
    let output = rename_with_map(source, map);
    assert!(output.contains("var value = 1;"), "{output}");
}

#[test]
fn original_identifier_with_non_ascii_letters_is_read_whole() {
    // No `names` array, so the name comes from `let café = 1;`. Reading
    // ASCII letters only would stop at `é` and rename `a` to `caf`.
    let source = "var a = 1;\n";
    let map = r#"{
        "version": 3,
        "sources": ["orig.js"],
        "sourcesContent": ["let café = 1;\n"],
        "names": [],
        "mappings": "IAAI"
    }"#;
    let output = rename_with_map(source, map);
    assert!(output.contains("var café = 1;"), "{output}");
}

#[test]
fn source_paths_drop_traversal_written_with_either_separator() {
    let out_dir = std::path::Path::new("out");
    for (source, expected) in [
        ("webpack:///../src/main.js", "src/main.js"),
        ("webpack-internal:///./src/a.js", "src/a.js"),
        ("webpack://my-lib/./src/b.js", "my-lib/src/b.js"),
        // A drive-like segment mid-path stays a segment, its colon replaced;
        // one at the front is a drive.
        ("src/D:/evil.js", "src/D_/evil.js"),
        ("webpack:///C:/proj/src/a.js", "proj/src/a.js"),
        ("/C:/proj/src/b.js", "proj/src/b.js"),
        ("../x:y.js", "y.js"),
        (r"..\..\evil.js", "evil.js"),
        (r"src\..\..\evil.js", "src/evil.js"),
        (r"\\server\share\evil.js", "server/share/evil.js"),
        (r"..\..\", ""),
    ] {
        let resolved = wakaru_core::resolve_source_path(out_dir, source);
        let relative = resolved.strip_prefix(out_dir).expect("stays under out_dir");
        let parts: Vec<_> = relative
            .components()
            .map(|component| match component {
                std::path::Component::Normal(part) => part.to_str().expect("utf-8").to_string(),
                other => panic!("{source:?} resolved to a non-normal component {other:?}"),
            })
            .collect();
        assert_eq!(parts.join("/"), expected, "{source:?}");
    }
}

/// Builds a map whose only names are `(marker, name)` pairs: the identifier
/// at the start of each marker's first occurrence maps to `name`, and a
/// nameless token right after it stops later identifiers from reaching it.
fn map_naming(source: &str, names: &[(&str, &str)]) -> String {
    let mut builder = sourcemap::SourceMapBuilder::new(None);
    let mut tokens: Vec<(u32, u32, Option<&str>)> = Vec::new();
    for (marker, name) in names {
        let offset = source.find(marker).expect("marker is in the source");
        let ident_len = marker
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(marker.len());
        for (at, name) in [(offset, Some(*name)), (offset + ident_len, None)] {
            let before = &source[..at];
            let line = before.matches('\n').count() as u32;
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            let col = source[line_start..at].encode_utf16().count() as u32;
            tokens.push((line, col, name));
        }
    }
    tokens.sort();
    for (line, col, name) in tokens {
        builder.add(line, col, 0, 0, Some("orig.js"), name, false);
    }
    let mut json = Vec::new();
    builder
        .into_sourcemap()
        .to_writer(&mut json)
        .expect("map serializes");
    String::from_utf8(json).expect("map is utf-8")
}

#[test]
fn sibling_bindings_of_one_function_scope_get_distinct_names() {
    // A concatenated module keeps the bindings of every original file in the
    // one function that wraps it, so two files' `client` meet in one scope.
    let source = "(function () {\n    const a = make(1), b = make(2);\n    use(a, b);\n})();\n";
    let map = map_naming(source, &[("a = make", "client"), ("b = make", "client")]);
    let output = rename_with_map(source, &map);
    assert!(
        output.contains("const client = make(1), client_2 = make(2);"),
        "{output}"
    );
    assert!(output.contains("use(client, client_2);"), "{output}");
}

#[test]
fn a_rename_that_would_capture_a_global_is_dropped() {
    // `m` was a local `Map` in its original file; the function below it, from
    // another file, reads the global `Map`.
    let source =
        "(function () {\n    var m = 1;\n    function g() {\n        return new Map();\n    }\n    use(m, g);\n})();\n";
    let map = map_naming(source, &[("m = 1", "Map"), ("g() {", "makeMap")]);
    let output = rename_with_map(source, &map);
    assert!(output.contains("var m = 1;"), "{output}");
    assert!(output.contains("function makeMap()"), "{output}");
    assert!(output.contains("return new Map();"), "{output}");
}

#[test]
fn a_rename_that_would_capture_an_outer_minified_name_is_dropped() {
    // Only the inner parameter has a mapped name, and it is the outer
    // parameter's minified spelling.
    let source =
        "function f(a) {\n    return function(b) {\n        return a + b;\n    };\n}\nuse(f);\n";
    let map = map_naming(source, &[("b) {", "a")]);
    let output = rename_with_map(source, &map);
    assert!(output.contains("return a + b;"), "{output}");
}
