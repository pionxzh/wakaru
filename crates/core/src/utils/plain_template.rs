use swc_core::ecma::ast::{Expr, ExprStmt, Lit, Module, Str, Tpl};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

use super::paren::strip_parens;

/// Turn template literals that are plain strings into string literals:
/// `` o[`id`] `` becomes `o["id"]`.
///
/// The oxc printer behind Rolldown writes every string literal of a minified
/// chunk as a template literal with no substitutions. The two forms evaluate
/// to the same string, but detectors and rules match `Lit::Str`. The input
/// parsers run this once, before detection or any rule, so every matcher sees
/// the same literal and none has to accept both forms itself.
///
/// These keep the template form:
///
/// - a tagged template, whose tag receives the segments;
/// - a template that is a whole statement: as a string literal it could become
///   a directive;
/// - a template with a line break in its source text, which reads better as
///   written;
/// - a template whose text holds both `"` and `'`, which either quote style
///   would have to escape;
/// - a template with an invalid escape, which is a syntax error anyway.
pub(crate) fn quote_plain_templates(module: &mut Module) {
    module.visit_mut_with(&mut PlainTemplates);
}

struct PlainTemplates;

impl VisitMut for PlainTemplates {
    // `TaggedTpl` holds its `Tpl` directly, not as an `Expr`, so a tagged
    // template never reaches the check below.
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        expr.visit_mut_children_with(self);
        if let Expr::Tpl(tpl) = expr {
            if let Some(string) = plain_string(tpl) {
                *expr = Expr::Lit(Lit::Str(string));
            }
        }
    }

    fn visit_mut_expr_stmt(&mut self, stmt: &mut ExprStmt) {
        if !matches!(strip_parens(&stmt.expr), Expr::Tpl(tpl) if tpl.exprs.is_empty()) {
            stmt.visit_mut_children_with(self);
        }
    }
}

fn plain_string(tpl: &Tpl) -> Option<Str> {
    let ([], [quasi]) = (tpl.exprs.as_slice(), tpl.quasis.as_slice()) else {
        return None;
    };
    let value = quasi.cooked.clone()?;
    if quasi.raw.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let quote = if !quasi.raw.contains('"') {
        '"'
    } else if !quasi.raw.contains('\'') {
        '\''
    } else {
        return None;
    };
    Some(Str {
        span: tpl.span,
        value,
        raw: Some(format!("{quote}{}{quote}", string_raw(&quasi.raw)).into()),
    })
}

/// The template's source text as string literal source text. Every escape a
/// template accepts means the same in a string; the ones only a template needs
/// (`` \` ``, `\$`, `\{`) lose their backslash.
fn string_raw(template_raw: &str) -> String {
    let mut out = String::with_capacity(template_raw.len());
    let mut chars = template_raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some(escaped @ ('`' | '$' | '{')) => out.push(escaped),
            Some(escaped) => out.extend(['\\', escaped]),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, SourceMap, GLOBALS};

    fn parse_and_print(source: &str) -> String {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let module = crate::unpacker::parse_es_module(source, "input.js", cm.clone())
                .expect("source should parse");
            crate::driver::io::print_js(&module, cm).expect("module should print")
        })
    }

    fn assert_parses_as(source: &str, expected: &str) {
        assert_eq!(parse_and_print(source).trim(), expected.trim());
    }

    #[test]
    fn plain_templates_become_strings_wherever_they_are_expressions() {
        assert_parses_as(
            "f(`a`, o[`b`], { [`c`]: `` }, x === `d`);",
            "f(\"a\", o[\"b\"], {\n    [\"c\"]: \"\"\n}, x === \"d\");",
        );
    }

    #[test]
    fn escapes_keep_their_meaning() {
        assert_parses_as(
            r"f(`a\nb`, `\u200b`, `it's`, `\`x\``, `\${y}`, `$\{y}`, `\\`);",
            r#"f("a\nb", "\u200b", "it's", "`x`", "${y}", "${y}", "\\");"#,
        );
    }

    #[test]
    fn a_double_quote_in_the_text_selects_single_quotes() {
        assert_parses_as(r#"f(`say "hi"`);"#, r#"f('say "hi"');"#);
    }

    #[test]
    fn templates_that_are_not_plain_strings_stay() {
        for source in ["f(tag`a`);", "f(`a${b}`);", "f(`a\nb`);", "f(`\"it's\"`);"] {
            assert_parses_as(source, source);
        }
    }

    #[test]
    fn a_nested_plain_template_becomes_a_string() {
        assert_parses_as("f(`a${b(`c`)}`);", "f(`a${b(\"c\")}`);");
    }

    #[test]
    fn a_template_statement_does_not_become_a_directive() {
        assert_parses_as("`use strict`;\nf();", "`use strict`;\nf();");
        assert_parses_as("(`use strict`);\nf();", "(`use strict`);\nf();");
    }
}
