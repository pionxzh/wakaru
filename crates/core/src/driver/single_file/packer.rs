use swc_core::common::{sync::Lrc, EqIgnoreSpan, FileName, SourceMap};
use swc_core::ecma::ast::*;
use swc_core::ecma::parser::{lexer::Lexer, Parser, StringInput, Syntax};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

use super::super::io::parse_js;
use crate::utils::paren::{strip_parens, unwrap_parenthesized_function_args};
use crate::utils::plain_template::quote_plain_templates;

// Compare the complete function AST so a different encoder, replacement loop,
// or side effect in an otherwise familiar wrapper cannot disappear.
const DECODER: &str = r#"function decoder(p,a,c,k,e,SCRATCH){
    e=ENCODER;
    if(!''.replace(/^/,String)){while(c--){SCRATCH[e(c)]=k[c]||e(c)}k=[function(e){return SCRATCH[e]}];e=function(){return'\\w+'};c=1}
    while(c--){if(k[c]){p=p.replace(new RegExp('\\b'+e(c)+'\\b','g'),k[c])}}return p
}"#;

const BASE62: &str = "function(c){return(c<a?'':e(parseInt(c/a)))+((c=c%a)>35?String.fromCharCode(c+29):c.toString(36))}";

// The reference uses braces for loop and conditional bodies. Remove redundant
// singleton blocks and empty list entries on both sides before comparing.
struct NormalizeDecoder;

impl VisitMut for NormalizeDecoder {
    fn visit_mut_stmts(&mut self, stmts: &mut Vec<Stmt>) {
        stmts.retain(|stmt| !matches!(stmt, Stmt::Empty(_)));
        stmts.visit_mut_children_with(self);
    }

    fn visit_mut_stmt(&mut self, stmt: &mut Stmt) {
        stmt.visit_mut_children_with(self);
        if let Stmt::Block(block) = stmt {
            if block.stmts.len() == 1 {
                *stmt = block.stmts.pop().unwrap();
            }
        }
    }
}

fn check_decoder(function: &Function, radix: usize, count: usize) -> Option<()> {
    let scratch = function.params.get(5)?.pat.as_ident()?.id.sym.as_ref();
    if !matches!(scratch, "r" | "d") {
        return None;
    }
    let mut actual = function.clone();
    actual.visit_mut_with(&mut NormalizeDecoder);
    for (encoder, limit, fixed) in [
        (BASE62, 62, false),
        ("function(c){return c.toString(a)}", 36, false),
        ("function(c){return c.toString(36)}", 36, true),
        ("String", 10, true),
    ] {
        // A fixed-base encoder agrees with a smaller radix only while every
        // index fits in a single digit.
        if !(2..=limit).contains(&radix) || (fixed && radix != limit && count > radix) {
            continue;
        }
        let source = DECODER
            .replace("SCRATCH", scratch)
            .replace("ENCODER", encoder);
        let mut reference = parse_js(&source, "decoder.js", Default::default()).ok()?;
        let [ModuleItem::Stmt(Stmt::Decl(Decl::Fn(reference)))] = reference.body.as_mut_slice()
        else {
            return None;
        };
        reference.function.visit_mut_with(&mut NormalizeDecoder);
        if actual.eq_ignore_span(&reference.function) {
            return Some(());
        }
    }
    None
}

pub(super) fn recover(module: &Module, cm: Lrc<SourceMap>) -> Option<Module> {
    let [ModuleItem::Stmt(Stmt::Expr(stmt))] = module.body.as_slice() else {
        return None;
    };
    let outer = stmt.expr.as_call()?;
    let [arg] = outer.args.as_slice() else {
        return None;
    };
    if arg.spread.is_some() || outer.callee.as_expr()?.as_ident()?.sym != "eval" {
        return None;
    }
    let call = arg.expr.as_call()?;
    let decoder = strip_parens(call.callee.as_expr()?).as_fn_expr()?;
    let [payload, radix, count, dict, zero, scratch] = call.args.as_slice() else {
        return None;
    };
    if decoder.ident.is_some()
        || call.args.iter().any(|arg| arg.spread.is_some())
        || integer(&zero.expr)? != 0
        || !scratch.expr.as_object()?.props.is_empty()
    {
        return None;
    }
    let radix = integer(&radix.expr)?;
    let count = integer(&count.expr)?;
    check_decoder(&decoder.function, radix, count)?;

    let split = dict.expr.as_call()?;
    let member = split.callee.as_expr()?.as_member()?;
    let [separator] = split.args.as_slice() else {
        return None;
    };
    if member.prop.as_ident()?.sym != "split"
        || separator.spread.is_some()
        || string(&separator.expr)? != "|"
    {
        return None;
    }
    let decoded = expand(string(&payload.expr)?, radix, count, string(&member.obj)?)?;
    let file = cm.new_source_file(FileName::Custom("decoded.js".into()).into(), decoded);
    let lexer = Lexer::new(
        Syntax::Es(Default::default()),
        Default::default(),
        StringInput::from(&*file),
        None,
    );
    let mut parser = Parser::new_from(lexer);
    let script = parser.parse_script().ok()?;
    if !parser.take_errors().is_empty() {
        return None;
    }
    let mut module = Module {
        span: script.span,
        body: script.body.into_iter().map(ModuleItem::Stmt).collect(),
        shebang: script.shebang,
    };
    unwrap_parenthesized_function_args(&mut module);
    quote_plain_templates(&mut module);
    Some(module)
}

fn string(expr: &Expr) -> Option<&str> {
    expr.as_lit()?.as_str()?.value.as_str()
}

fn integer(expr: &Expr) -> Option<usize> {
    let value = expr.as_lit()?.as_num()?.value;
    (value >= 0.0 && value.fract() == 0.0).then_some(value as usize)
}

fn token_index(token: &str, radix: usize) -> Option<usize> {
    if token.len() > 1 && token.starts_with('0') {
        return None;
    }
    token.bytes().try_fold(0usize, |index, byte| {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'z' => byte - b'a' + 10,
            b'A'..=b'Z' => byte - b'A' + 36,
            _ => return None,
        } as usize;
        if digit >= radix {
            return None;
        }
        index.checked_mul(radix)?.checked_add(digit)
    })
}

fn expand(payload: &str, radix: usize, count: usize, dictionary: &str) -> Option<String> {
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    if !(2..=62).contains(&radix)
        || count > MAX_BYTES / size_of::<&str>()
        || dictionary.split('|').count() != count
    {
        return None;
    }
    let slots: Vec<_> = dictionary.split('|').collect();
    let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut rest = payload;
    let slots = slots.as_slice();
    let pieces = std::iter::from_fn(move || {
        let word = is_word(rest.as_bytes().first()?);
        let end = rest
            .bytes()
            .position(|b| is_word(&b) != word)
            .unwrap_or(rest.len());
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(if word {
            token_index(piece, radix)
                .and_then(|i| slots.get(i))
                .map(|slot| if slot.is_empty() { piece } else { *slot })
        } else {
            Some(piece)
        })
    });
    let size = pieces.clone().try_fold(0usize, |size, piece| {
        size.checked_add(piece?.len()).filter(|&n| n <= MAX_BYTES)
    })?;
    let mut decoded = String::with_capacity(size);
    for piece in pieces {
        decoded.push_str(piece?);
    }
    Some(decoded)
}
