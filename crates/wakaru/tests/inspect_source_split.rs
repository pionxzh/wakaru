//! `UnpackMode::Inspect` splits a concatenated module along the original
//! files its input's source map names.

use wakaru::{unpack, Source, UnmatchedInput, UnpackMode, UnpackOptions};

/// A webpack 5 build whose `./src/app.js` module concatenates three files:
/// `src/math.js` (`factor`, `scale`), `src/status.js` (`state`, `label`) and
/// `src/app.js` itself (`run`). The minifier joined `factor` and `state` into
/// one declaration.
const BUNDLE: &str = r#"(() => {
  "use strict";
  var __webpack_modules__ = {
    "./src/app.js": (e, t, n) => {
      n.r(t);
      n.d(t, { default: () => s });
      var o = 2, r = "ready";
      var a = function (e) { return e * o; };
      function i(e) { return r + ":" + e; }
      function s() { return i(a(3)); }
    },
  };
  var c = {};
  function __webpack_require__(e) {
    var t = c[e];
    if (t !== undefined) return t.exports;
    var o = (c[e] = { exports: {} });
    __webpack_modules__[e](o, o.exports, __webpack_require__);
    return o.exports;
  }
  __webpack_require__.d = (e, t) => {
    for (var o in t)
      __webpack_require__.o(t, o) && !__webpack_require__.o(e, o) &&
        Object.defineProperty(e, o, { enumerable: !0, get: t[o] });
  };
  __webpack_require__.o = (e, t) => Object.prototype.hasOwnProperty.call(e, t);
  __webpack_require__.r = (e) => {
    "undefined" != typeof Symbol && Symbol.toStringTag &&
      Object.defineProperty(e, Symbol.toStringTag, { value: "Module" });
    Object.defineProperty(e, "__esModule", { value: !0 });
  };
  var l = __webpack_require__("./src/app.js");
  console.log(l.default());
})();
"#;

/// `(marker, original file, original name)`: a token at the identifier that
/// starts the marker's first occurrence. Like a minifier's map, every
/// identifier has a token of its own.
const TOKENS: &[(&str, &str, Option<&str>)] = &[
    ("n.r(t)", "src/app.js", None),
    ("n.d(t", "src/app.js", None),
    ("o = 2", "src/math.js", Some("factor")),
    ("r = \"ready\"", "src/status.js", Some("state")),
    ("a = function", "src/math.js", Some("scale")),
    ("e) { return e * o", "src/math.js", Some("value")),
    ("e * o", "src/math.js", Some("value")),
    ("o; };", "src/math.js", Some("factor")),
    ("function i(", "src/status.js", None),
    ("i(e) { return r", "src/status.js", Some("label")),
    ("e) { return r", "src/status.js", Some("text")),
    ("r + \":\"", "src/status.js", Some("state")),
    ("e; }", "src/status.js", Some("text")),
    ("function s()", "src/app.js", None),
    ("s() { return", "src/app.js", Some("run")),
    ("i(a(3))", "src/app.js", Some("label")),
    ("a(3))", "src/app.js", Some("scale")),
];

fn input_map() -> Vec<u8> {
    let mut builder = sourcemap::SourceMapBuilder::new(None);
    let mut tokens: Vec<(u32, u32, &str, Option<&str>)> = TOKENS
        .iter()
        .map(|&(marker, file, name)| {
            let at = BUNDLE.find(marker).expect("marker is in the bundle");
            let before = &BUNDLE[..at];
            let line = before.matches('\n').count() as u32;
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            (line, (at - line_start) as u32, file, name)
        })
        .collect();
    tokens.sort();
    for (line, col, file, name) in tokens {
        let source = format!("webpack://app/./{file}");
        builder.add(line, col, 0, 0, Some(&source), name, false);
    }
    let mut json = Vec::new();
    builder
        .into_sourcemap()
        .to_writer(&mut json)
        .expect("map serializes");
    json
}

fn inspect(map: Option<Vec<u8>>) -> Vec<(String, String)> {
    let source = Source::new("bundle.js", BUNDLE);
    let source = match map {
        Some(map) => source.with_source_map(map),
        None => source,
    };
    unpack(
        vec![source],
        UnpackOptions::default()
            .with_mode(UnpackMode::Inspect)
            .with_unmatched(UnmatchedInput::Error),
    )
    .expect("inspect unpack succeeds")
    .modules
    .into_iter()
    .map(|module| (module.filename, module.code))
    .collect()
}

fn code<'a>(modules: &'a [(String, String)], filename: &str) -> &'a str {
    &modules
        .iter()
        .find(|(name, _)| name == filename)
        .unwrap_or_else(|| panic!("no {filename}: {modules:#?}"))
        .1
}

#[test]
fn each_original_file_becomes_a_module_named_after_it() {
    let modules = inspect(Some(input_map()));

    let math = code(&modules, "src/math.js");
    assert!(math.contains("factor = 2"), "{math}");
    assert!(math.contains("scale"), "{math}");
    let status = code(&modules, "src/status.js");
    assert!(status.contains("state = \"ready\""), "{status}");
    assert!(status.contains("label"), "{status}");

    // The module named after the root file keeps that file's code and loads
    // the others in the order the concatenation ran them.
    let app = code(&modules, "src/app.js");
    assert!(app.contains("run"), "{app}");
    let math_import = app.find("\"./math.js\"").expect("app imports math");
    let status_import = app.find("\"./status.js\"").expect("app imports status");
    assert!(math_import < status_import, "{app}");
    // The links between the files carry the recovered names.
    assert!(app.contains("label"), "{app}");
    assert!(app.contains("scale"), "{app}");
}

#[test]
fn without_an_input_map_the_module_is_not_split_by_file() {
    let modules = inspect(None);
    assert!(
        !modules.iter().any(|(name, _)| name == "src/math.js"),
        "{modules:#?}"
    );
}
