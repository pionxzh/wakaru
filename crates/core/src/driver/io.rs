use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use anyhow::{anyhow, Result};
use swc_core::common::{sync::Lrc, BytePos, FileName, LineCol, SourceFile, SourceMap, Spanned};
use swc_core::ecma::ast::{Module, ModuleItem};
use swc_core::ecma::codegen::{text_writer::JsWriter, Config, Emitter};
use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax, TsSyntax};

use crate::utils::paren::unwrap_parenthesized_function_args;
use crate::utils::plain_template::quote_plain_templates;
pub(crate) use crate::utils::swc_safety::apply_fixer;

use super::line_index::LineIndex;

#[derive(Debug, Clone)]
pub(super) struct ParsedModule {
    pub module: Module,
    pub recoverable_errors: Vec<ParseDiagnostic>,
}

#[derive(Debug, Clone)]
pub(super) struct ParseDiagnostic {
    pub filename: String,
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl fmt::Display for ParseDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}: {}",
            self.filename, self.line, self.column, self.message
        )
    }
}

pub(crate) fn parse_js(source: &str, filename: &str, cm: Lrc<SourceMap>) -> Result<Module> {
    Ok(parse_js_with_recovery(source, filename, cm)?.module)
}

pub(super) fn parse_js_with_recovery(
    source: &str,
    filename: &str,
    cm: Lrc<SourceMap>,
) -> Result<ParsedModule> {
    parse_js_with_recovery_owned(source.to_string(), filename, cm)
}

/// Parse an input file. The module goal comes first, and an input that the
/// module goal rejects but a script accepts is read as a script: a sloppy
/// script may use `yield`, `static`, or `await` as identifiers, which a
/// module cannot, and the parser fails on them with a follow-on syntax error
/// rather than a recovered one. The script reads into the same [`Module`]
/// shape; `UnEsm` keeps such a file CommonJS. When neither goal accepts the
/// input, the module error is the one reported.
pub(super) fn parse_js_with_recovery_owned(
    source: String,
    filename: &str,
    cm: Lrc<SourceMap>,
) -> Result<ParsedModule> {
    let syntax = detect_syntax(filename);
    let fm = cm.new_source_file(FileName::Custom(filename.to_string()).into(), source);

    let mut parsed = match parse_source_file(&fm, syntax, &cm, filename, ParseGoal::Module) {
        Ok(parsed) => parsed,
        Err(module_error) => {
            match parse_source_file(&fm, syntax, &cm, filename, ParseGoal::Script) {
                Ok(parsed) => parsed,
                Err(_) => return Err(module_error),
            }
        }
    };
    unwrap_parenthesized_function_args(&mut parsed.module);
    quote_plain_templates(&mut parsed.module);
    Ok(parsed)
}

/// Parse as a script. Output diagnostics use this to re-read emitted text
/// that is not a module; it is never an input parse, so it skips
/// [`unwrap_parenthesized_function_args`] and [`quote_plain_templates`].
pub(super) fn parse_script_with_recovery(
    source: &str,
    filename: &str,
    cm: Lrc<SourceMap>,
) -> Result<ParsedModule> {
    let syntax = detect_syntax(filename);
    let fm = cm.new_source_file(
        FileName::Custom(filename.to_string()).into(),
        source.to_string(),
    );
    parse_source_file(&fm, syntax, &cm, filename, ParseGoal::Script)
}

#[derive(Clone, Copy)]
enum ParseGoal {
    Module,
    Script,
}

/// Parse `fm` under `goal`; a script's statements become the body of a
/// [`Module`].
fn parse_source_file(
    fm: &SourceFile,
    syntax: Syntax,
    cm: &SourceMap,
    filename: &str,
    goal: ParseGoal,
) -> Result<ParsedModule> {
    let lexer = Lexer::new(syntax, Default::default(), StringInput::from(fm), None);
    let mut parser = Parser::new_from(lexer);
    let parsed = match panic::catch_unwind(AssertUnwindSafe(|| match goal {
        ParseGoal::Module => parser.parse_module(),
        ParseGoal::Script => parser.parse_script().map(|script| Module {
            span: script.span,
            body: script.body.into_iter().map(ModuleItem::Stmt).collect(),
            shebang: script.shebang,
        }),
    })) {
        Ok(result) => result,
        Err(_) => return Err(anyhow!("SWC parser panicked on {filename}")),
    };
    let parser_errors: Vec<ParseDiagnostic> = parser
        .take_errors()
        .into_iter()
        .map(|error| {
            let loc = cm.lookup_char_pos(error.span().lo());
            ParseDiagnostic {
                filename: filename.to_string(),
                line: loc.line,
                column: loc.col_display + 1,
                message: format!("{:?}", error.kind()),
            }
        })
        .collect();

    match (parsed, parser_errors.is_empty()) {
        (Ok(module), _) => Ok(ParsedModule {
            module,
            recoverable_errors: parser_errors,
        }),
        (Err(error), true) => Err(anyhow!("failed to parse {filename}: {error:?}")),
        (Err(error), false) => Err(anyhow!(
            "failed to parse {filename}: {error:?}; {}",
            parser_errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

pub(crate) fn print_js(module: &Module, cm: Lrc<SourceMap>) -> Result<String> {
    let mut output = Vec::new();

    {
        let mut emitter = Emitter {
            cfg: Config::default().with_minify(false),
            cm: cm.clone(),
            comments: None,
            wr: JsWriter::new(cm.clone(), "\n", &mut output, None),
        };
        emitter
            .emit_module(module)
            .map_err(|error| anyhow!("failed to print module: {error:?}"))?;
    }

    String::from_utf8(output)
        .map_err(|error| anyhow!("generated output is not valid UTF-8: {error}"))
}

pub(super) fn print_js_with_srcmap(
    module: &Module,
    cm: Lrc<SourceMap>,
) -> Result<(String, Vec<(BytePos, LineCol)>)> {
    let mut output = Vec::new();
    let mut srcmap_buf: Vec<(BytePos, LineCol)> = Vec::new();

    {
        let mut emitter = Emitter {
            cfg: Config::default().with_minify(false),
            cm: cm.clone(),
            comments: None,
            wr: JsWriter::new(cm.clone(), "\n", &mut output, Some(&mut srcmap_buf)),
        };
        emitter
            .emit_module(module)
            .map_err(|error| anyhow!("failed to print module: {error:?}"))?;
    }

    let code = String::from_utf8(output)
        .map_err(|error| anyhow!("generated output is not valid UTF-8: {error}"))?;
    Ok((code, srcmap_buf))
}

/// Add resolved mappings `(output position, input line, input column,
/// source id)`, keeping one per output position.
///
/// The emitter records a node's span start before its children's, so a
/// parent and its first child land on the same output column. When a rule
/// moved code (a flipped comparison, an unwrapped `(0, x.y)` callee), their
/// input positions differ, and consumers disagree on which duplicate wins.
/// The last one belongs to the innermost node, the token actually printed
/// there. The emitter only writes forward, so duplicates are adjacent.
/// Callers filter out unmapped entries first, so a dropped entry never
/// displaces a mapped one.
pub(super) fn add_innermost_mappings(
    builder: &mut sourcemap::SourceMapBuilder,
    mappings: impl IntoIterator<Item = (LineCol, u32, u32, u32)>,
) {
    let mut mappings = mappings.into_iter().peekable();
    while let Some((out_loc, line, col, src_id)) = mappings.next() {
        if mappings
            .peek()
            .is_some_and(|(next, ..)| (next.line, next.col) == (out_loc.line, out_loc.col))
        {
            continue;
        }
        builder.add_raw(
            out_loc.line,
            out_loc.col,
            line,
            col,
            Some(src_id),
            None,
            false,
        );
    }
}

/// Build a v3 source map JSON string from the raw emitter mappings.
///
/// `mappings` are `(input_byte_pos, output_line_col)` entries collected by
/// `JsWriter`. `cm` is the SWC `SourceMap` used during parsing (holds the
/// original source). `output_filename` is the name used for the `"file"` field.
pub(super) fn build_output_sourcemap(
    mappings: &[(BytePos, LineCol)],
    cm: &SourceMap,
    output_filename: &str,
) -> Result<String> {
    let mut builder = sourcemap::SourceMapBuilder::new(Some(output_filename));
    // Per input file: its line index and source id. The source and its
    // contents are registered once; `set_source_contents` copies the whole
    // input on every call.
    let mut files: crate::collections::HashMap<BytePos, (LineIndex, u32)> =
        crate::collections::HashMap::default();
    let mut resolved = Vec::with_capacity(mappings.len());

    for &(byte_pos, ref out_loc) in mappings {
        // DUMMY_SP positions (BytePos(0)) have no meaningful source location.
        if byte_pos.0 == 0 {
            continue;
        }
        let file = cm.lookup_byte_offset(byte_pos);
        let source_name = match &*file.sf.name {
            FileName::Custom(name) => name.as_str(),
            _ => continue,
        };
        let (line_index, src_id) = files.entry(file.sf.start_pos).or_insert_with(|| {
            let src_id = builder.add_source(source_name);
            if !file.sf.src.is_empty() {
                builder.set_source_contents(src_id, Some(file.sf.src.as_ref()));
            }
            (LineIndex::new(&file.sf.src), src_id)
        });
        let Some((line, col)) = line_index.position(file.pos.0) else {
            continue;
        };
        resolved.push((*out_loc, line, col, *src_id));
    }
    add_innermost_mappings(&mut builder, resolved);

    let srcmap = builder.into_sourcemap();
    let mut buf = Vec::new();
    srcmap
        .to_writer(&mut buf)
        .map_err(|e| anyhow!("failed to serialize source map: {e}"))?;
    String::from_utf8(buf).map_err(|e| anyhow!("source map is not valid UTF-8: {e}"))
}

pub(super) fn print_trace_module(module: &Module, cm: Lrc<SourceMap>) -> Result<String> {
    let mut printable = module.clone();
    apply_fixer(&mut printable)?;
    print_js(&printable, cm)
}

fn detect_syntax(filename: &str) -> Syntax {
    let path = Path::new(filename);
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("ts") => Syntax::Typescript(TsSyntax {
            tsx: false,
            ..Default::default()
        }),
        Some("tsx") => Syntax::Typescript(TsSyntax {
            tsx: true,
            ..Default::default()
        }),
        Some("jsx") => Syntax::Es(EsSyntax {
            jsx: true,
            ..Default::default()
        }),
        _ => Syntax::Es(EsSyntax {
            jsx: true,
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, SourceMap};

    use super::parse_js;

    #[test]
    fn parse_js_reports_parse_errors_after_parsing() {
        let cm: Lrc<SourceMap> = Default::default();
        let err = parse_js("const = ;", "broken.js", cm).expect_err("invalid JS should fail");

        assert!(
            err.to_string().contains("broken.js"),
            "error should include filename: {err}"
        );
    }
}
