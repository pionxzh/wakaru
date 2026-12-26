//! Unpacked modules recover names from the input's own source map.

use crate::common;

use std::fs;

use wakaru_core::driver::test_support::unpack;
use wakaru_core::DecompileOptions;

const BUNDLE: &str = "tests/bundles/webpack-gen/dist/wp5-cjs-min/bundle.js";

fn module_code<'a>(modules: &'a [(String, String)], marker: &str) -> &'a str {
    &modules
        .iter()
        .find(|(_, code)| code.contains(marker))
        .unwrap_or_else(|| panic!("no module contains {marker:?}: {modules:#?}"))
        .1
}

#[test]
fn each_extracted_module_reads_names_at_its_own_bundle_positions() {
    let source = fs::read_to_string(BUNDLE).expect("fixture bundle");
    // Two factories later in the bundle, each with parameters the
    // minifier renamed to `r` and `o`.
    let map = common::map_naming(
        &source,
        &[
            ("r){return`Hello", "person"),
            ("r,o){return r+o", "left"),
            ("o){return r+o", "right"),
            ("r,o){return r*o", "factor"),
            ("o){return r*o", "times"),
        ],
    );

    let output = unpack(
        &source,
        DecompileOptions {
            filename: "bundle.js".to_string(),
            sourcemap: Some(map.into_bytes()),
            ..Default::default()
        },
    )
    .expect("unpack with an input source map");

    let greet = module_code(&output.modules, "Hello, ");
    assert!(greet.contains("Hello, ${person}!"), "{greet}");
    let math = module_code(&output.modules, "multiply");
    assert!(math.contains("left + right"), "{math}");
    assert!(math.contains("factor * times"), "{math}");
}

#[test]
fn an_input_source_map_needs_a_single_input() {
    let source = fs::read_to_string(BUNDLE).expect("fixture bundle");
    let inputs = vec![
        wakaru_core::driver::test_support::UnpackInput {
            filename: "first.js".to_string(),
            source: source.clone(),
        },
        wakaru_core::driver::test_support::UnpackInput {
            filename: "second.js".to_string(),
            source,
        },
    ];
    let error = wakaru_core::driver::test_support::unpack_files(
        inputs,
        DecompileOptions {
            sourcemap: Some(br#"{"version":3,"sources":[],"names":[],"mappings":""}"#.to_vec()),
            ..Default::default()
        },
    )
    .expect_err("one map cannot describe two inputs");
    assert!(error.to_string().contains("exactly one input"), "{error}");
}
