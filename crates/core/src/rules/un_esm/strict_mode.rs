//! The constructs that keep a sloppy CommonJS module from becoming ESM.
//!
//! ES module code is always strict, and a module also parses under the
//! module goal. A construct that is an early error there but legal in a
//! sloppy script would turn a working CommonJS module into a file that
//! fails to load. `UnEsm` keeps a module with such a construct CommonJS
//! ([`has_strict_only_syntax`]), or rewrites the construct to an equal
//! form that is legal in both modes ([`normalize_legacy_literals`]).
//!
//! The check reads the AST, not the parser's recovered errors. The parser
//! reports some of these constructs silently or not at all (duplicate
//! parameters of a sloppy function, `delete (x)`, `"\8"`), and the rules
//! before `UnEsm` may remove a construct or reshape it, so the decision
//! reads the module as `UnEsm` sees it.
//!
//! Runtime-only differences between sloppy and strict code are a named
//! assumption instead (`sloppy_commonjs_runs_strict` in
//! `docs/rewrite-assumptions.md`).

use swc_core::atoms::Atom;
use swc_core::ecma::ast::{
    BindingIdent, ClassDecl, ClassExpr, Expr, FnDecl, FnExpr, Ident, JSXAttrValue, JSXElementName,
    LabeledStmt, Module, ModuleExportName, Number, Stmt, Str, UnaryExpr, UnaryOp, UpdateExpr,
    WithStmt,
};
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::utils::paren::strip_parens;

/// Whether `module` holds a construct that is legal in a sloppy script but
/// an early error in an ES module, with no equal form legal in both:
/// - a `with` statement;
/// - `delete` of a plain identifier, parenthesized or not;
/// - `eval` or `arguments` declared, as a parameter, a function or class
///   name, or a catch parameter, or assigned, updated, or destructured to;
/// - an identifier named `implements`, `interface`, `let`, `package`,
///   `private`, `protected`, `public`, `static`, or `yield` (reserved in
///   strict code), or `await` (reserved in a module);
/// - a labelled function declaration;
/// - a declaration conflict only ESM rejects: repeated parameter names of
///   a plain function, function declarations repeated in one block, and,
///   at the top level, where a module's function declarations are lexical,
///   a function declaration that repeats another or a `var`.
///
/// Legacy octal numbers and escapes are not here: [`normalize_legacy_literals`]
/// rewrites them.
pub(crate) fn has_strict_only_syntax(module: &Module) -> bool {
    has_strict_only_expression_syntax(module)
        || crate::output_validate::has_esm_declaration_conflict(module)
}

/// [`has_strict_only_syntax`] without the top-level declaration conflicts,
/// for a caller that settles those itself: the scope-hoist split keeps one
/// declaration of a top-level name a script repeats.
pub(crate) fn has_nested_strict_only_syntax(module: &Module) -> bool {
    has_strict_only_expression_syntax(module)
        || crate::output_validate::has_nested_esm_declaration_conflict(module)
}

fn has_strict_only_expression_syntax(module: &Module) -> bool {
    let mut finder = StrictOnlySyntax::default();
    module.visit_with(&mut finder);
    finder.found
}

#[derive(Default)]
struct StrictOnlySyntax {
    found: bool,
}

fn is_eval_or_arguments(name: &Atom) -> bool {
    matches!(name.as_ref(), "eval" | "arguments")
}

/// Identifiers an ES module cannot use as a binding, reference, or label:
/// the strict-mode reserved words and `await`.
fn is_reserved_in_module(name: &Atom) -> bool {
    matches!(
        name.as_ref(),
        "implements"
            | "interface"
            | "let"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "static"
            | "yield"
            | "await"
    )
}

impl Visit for StrictOnlySyntax {
    fn visit_with_stmt(&mut self, _: &WithStmt) {
        self.found = true;
    }

    fn visit_unary_expr(&mut self, expr: &UnaryExpr) {
        if expr.op == UnaryOp::Delete && matches!(strip_parens(&expr.arg), Expr::Ident(_)) {
            self.found = true;
            return;
        }
        expr.visit_children_with(self);
    }

    // Declarations, parameters, catch parameters, simple assignment targets,
    // and the targets of a destructuring assignment.
    fn visit_binding_ident(&mut self, binding: &BindingIdent) {
        if is_eval_or_arguments(&binding.id.sym) {
            self.found = true;
            return;
        }
        binding.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, expr: &UpdateExpr) {
        if let Expr::Ident(ident) = strip_parens(&expr.arg) {
            if is_eval_or_arguments(&ident.sym) {
                self.found = true;
                return;
            }
        }
        expr.visit_children_with(self);
    }

    fn visit_fn_decl(&mut self, decl: &FnDecl) {
        if is_eval_or_arguments(&decl.ident.sym) {
            self.found = true;
            return;
        }
        decl.visit_children_with(self);
    }

    fn visit_fn_expr(&mut self, expr: &FnExpr) {
        if expr
            .ident
            .as_ref()
            .is_some_and(|ident| is_eval_or_arguments(&ident.sym))
        {
            self.found = true;
            return;
        }
        expr.visit_children_with(self);
    }

    fn visit_class_decl(&mut self, decl: &ClassDecl) {
        if is_eval_or_arguments(&decl.ident.sym) {
            self.found = true;
            return;
        }
        decl.visit_children_with(self);
    }

    fn visit_class_expr(&mut self, expr: &ClassExpr) {
        if expr
            .ident
            .as_ref()
            .is_some_and(|ident| is_eval_or_arguments(&ident.sym))
        {
            self.found = true;
            return;
        }
        expr.visit_children_with(self);
    }

    // Every `Ident` is a binding, a reference, or a label, apart from the
    // names visited below; property names are `IdentName`s.
    fn visit_ident(&mut self, ident: &Ident) {
        if is_reserved_in_module(&ident.sym) {
            self.found = true;
        }
    }

    // `export { a as static }` and `import { yield as y }` are legal ESM.
    fn visit_module_export_name(&mut self, _: &ModuleExportName) {}

    // A JSX tag name is not an identifier reference to the parser.
    fn visit_jsx_element_name(&mut self, _: &JSXElementName) {}

    fn visit_labeled_stmt(&mut self, stmt: &LabeledStmt) {
        let mut body = &*stmt.body;
        while let Stmt::Labeled(inner) = body {
            body = &inner.body;
        }
        if matches!(body, Stmt::Decl(swc_core::ecma::ast::Decl::Fn(_))) {
            self.found = true;
            return;
        }
        stmt.visit_children_with(self);
    }
}

/// Rewrites the legacy numeric literals and string escapes of `module`,
/// which strict code rejects, to standard forms of the same value: a legacy
/// octal (`010`) or leading-zero decimal (`08`) number prints in decimal,
/// a legacy octal escape (`"\01"`, `"\101"`, `"\08"`) becomes a `\xHH`
/// escape, and `"\8"` and `"\9"` become the digit. A JSX attribute string
/// has no escapes, so it is left as written.
pub(super) fn normalize_legacy_literals(module: &mut Module) {
    module.visit_mut_with(&mut LegacyLiterals);
}

struct LegacyLiterals;

impl VisitMut for LegacyLiterals {
    fn visit_mut_number(&mut self, number: &mut Number) {
        let legacy = number.raw.as_ref().is_some_and(|raw| {
            let bytes = raw.as_bytes();
            bytes.len() >= 2 && bytes[0] == b'0' && bytes[1].is_ascii_digit()
        });
        if legacy {
            number.raw = None;
        }
    }

    fn visit_mut_str(&mut self, string: &mut Str) {
        if let Some(raw) = string.raw.as_ref().and_then(|raw| standard_escapes(raw)) {
            string.raw = Some(raw.into());
        }
    }

    fn visit_mut_jsx_attr_value(&mut self, value: &mut JSXAttrValue) {
        if !matches!(value, JSXAttrValue::Str(_)) {
            value.visit_mut_children_with(self);
        }
    }
}

/// `raw`, the source text of a string literal with its quotes, with each
/// legacy octal escape and `\8`/`\9` rewritten, or `None` when it has none.
fn standard_escapes(raw: &str) -> Option<String> {
    if !raw.contains('\\') {
        return None;
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut output = String::with_capacity(raw.len());
    let mut changed = false;
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current != '\\' || index + 1 >= chars.len() {
            output.push(current);
            index += 1;
            continue;
        }
        let next = chars[index + 1];
        match next {
            '8' | '9' => {
                output.push(next);
                changed = true;
                index += 2;
            }
            '0'..='7' => {
                // LegacyOctalEscapeSequence: up to three digits from `0`-`3`,
                // up to two from `4`-`7`.
                let max_digits = if next <= '3' { 3 } else { 2 };
                let mut end = index + 1;
                while end < chars.len() && end - (index + 1) < max_digits && chars[end].is_digit(8)
                {
                    end += 1;
                }
                let digits: String = chars[index + 1..end].iter().collect();
                let followed_by_digit = chars.get(end).is_some_and(char::is_ascii_digit);
                if digits == "0" && !followed_by_digit {
                    // `\0` not followed by a digit is the standard null escape.
                    output.push_str("\\0");
                } else {
                    let value = u32::from_str_radix(&digits, 8).expect("octal digits");
                    output.push_str(&format!("\\x{value:02x}"));
                    changed = true;
                }
                index = end;
            }
            _ => {
                // Any other escape, a line continuation included, keeps its
                // next character.
                output.push(current);
                output.push(next);
                index += 2;
            }
        }
    }
    changed.then_some(output)
}

#[cfg(test)]
mod tests {
    use swc_core::common::{sync::Lrc, FileName, SourceMap};
    use swc_core::ecma::ast::{Module, ModuleItem};
    use swc_core::ecma::parser::{lexer::Lexer, Parser, StringInput, Syntax};

    use super::{has_strict_only_syntax, standard_escapes};

    /// Parses `source` as a sloppy script, which accepts every name below.
    fn script(source: &str) -> Module {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.js".into()).into(),
            source.to_string(),
        );
        let lexer = Lexer::new(
            Syntax::Es(Default::default()),
            Default::default(),
            StringInput::from(&*fm),
            None,
        );
        let script = Parser::new_from(lexer)
            .parse_script()
            .expect("source should parse as a script");
        Module {
            span: script.span,
            body: script.body.into_iter().map(ModuleItem::Stmt).collect(),
            shebang: None,
        }
    }

    #[test]
    fn names_reserved_in_a_module_are_strict_only_syntax() {
        for name in [
            "implements",
            "interface",
            "let",
            "package",
            "private",
            "protected",
            "public",
            "static",
            "yield",
            "await",
        ] {
            for source in [
                format!("var {name} = 1;"),
                format!("function read({name}) {{}}"),
                format!("read({name});"),
                format!("{name}: for (;;) break {name};"),
            ] {
                assert!(has_strict_only_syntax(&script(&source)), "{source}");
            }
            let property = format!("read.{name} = {{ {name}: 1 }};");
            assert!(!has_strict_only_syntax(&script(&property)), "{property}");
        }
    }

    #[test]
    fn legacy_escapes_become_standard_ones() {
        for (raw, expected) in [
            (r#""\01""#, Some(r#""\x01""#)),
            (r#""\101""#, Some(r#""\x41""#)),
            (r#""\377""#, Some(r#""\xff""#)),
            (r#""\400""#, Some(r#""\x200""#)),
            (r#""\08""#, Some(r#""\x008""#)),
            (r#""\0a""#, None),
            (r#""\0""#, None),
            (r#""\8\9""#, Some(r#""89""#)),
            (r#""\\01""#, None),
            (r#""\\\01""#, Some(r#""\\\x01""#)),
            (r#""\x011""#, None),
        ] {
            assert_eq!(standard_escapes(raw).as_deref(), expected, "{raw}");
        }
    }
}
