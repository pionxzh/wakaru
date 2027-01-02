pub mod amd;
pub mod browserify;
pub mod chunk_enumeration;
mod chunk_loading_global;
mod chunk_prelude;
pub mod closure_module_manager;
pub(crate) mod emit_esm;
pub mod esbuild;
pub mod metro;
pub(crate) mod refusal;
pub mod scope_hoist;
mod sequence_split;
mod surrounding;
pub mod systemjs;
mod turbopack;
mod umd_node_branch;
pub mod webpack4;
mod webpack4_module_decorator;
pub mod webpack5;
mod webpack5_cw;
mod webpack5_nested;
pub(crate) mod webpack5_runtime_id;
mod webpack_common;
mod webpack_parameter_lifetime;
mod wrappers;

use std::panic::{self, AssertUnwindSafe};

use swc_core::atoms::Atom;
use swc_core::common::{
    sync::Lrc, BytePos, FileName, Globals, LineCol, Mark, SourceMap, Span, Spanned, SyntaxContext,
    GLOBALS,
};
use swc_core::ecma::ast::{
    CallExpr, Callee, Decl, Expr, Ident, Module, ModuleDecl, ModuleItem, Stmt, UnaryExpr, UnaryOp,
    VarDecl, WithStmt,
};
use swc_core::ecma::codegen::{text_writer::JsWriter, Config, Emitter};
use swc_core::ecma::parser::{lexer::Lexer, EsSyntax, Parser, StringInput, Syntax};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::analysis::binding_uses::BindingUseIndex;
use crate::rules::rename_utils::{
    binding_replacement_would_be_shadowed, collect_module_names, rename_bindings_in_module,
    BindingRename, RenameShadowIndex,
};
use crate::utils::paren::strip_parens;

/// Whether emitting this parsed tree as an ES module would make syntax that is
/// valid only in sloppy scripts invalid. The parser reports most strict-mode
/// violations as recoverable errors, but parenthesized delete targets such as
/// `delete (binding)` currently pass parsing and lose their parentheses during
/// code generation.
pub(crate) fn has_strict_mode_syntax_hazard(module: &Module) -> bool {
    #[derive(Default)]
    struct StrictModeSyntaxHazard {
        found: bool,
    }

    impl Visit for StrictModeSyntaxHazard {
        fn visit_with_stmt(&mut self, _: &WithStmt) {
            self.found = true;
        }

        fn visit_unary_expr(&mut self, expression: &UnaryExpr) {
            if expression.op == UnaryOp::Delete
                && matches!(strip_parens(&expression.arg), Expr::Ident(_))
            {
                self.found = true;
                return;
            }
            expression.visit_children_with(self);
        }
    }

    let mut visitor = StrictModeSyntaxHazard::default();
    module.visit_with(&mut visitor);
    visitor.found
}

#[derive(Default)]
pub struct UnpackedModule {
    pub id: String,
    pub is_entry: bool,
    pub code: String,
    pub filename: String,
    /// Byte ranges in the original input source this module was extracted
    /// from (provenance). Empty when the extraction site has no real spans
    /// (fully synthesized modules).
    pub source_ranges: Vec<(u32, u32)>,
    /// Inspect-only provenance for the full pre-cap scope-hoist write
    /// component that this finer module came from. Modules split from the
    /// same coarse component carry the same ranges; empty in normal output.
    pub inspection_context_ranges: Vec<(u32, u32)>,
    /// Input filename the ranges refer to. Unpackers leave this empty; the
    /// driver fills it in for multi-source unpacks.
    pub source_input: String,
    /// Mapping points from this module's emitted code back to the original
    /// input source. Output source maps compose through them, and nested
    /// scope splitting uses them for the children's provenance.
    pub generated_source_map: Vec<GeneratedSourceMapPoint>,
    /// `generated_source_map` came from an emission that records points in
    /// every mode (prepared-module materialization, Closure segments), not
    /// only under [`SourcePositions::Record`]. Nested scope splitting tries
    /// its ESM-recovered split only for these modules.
    pub mapped_in_every_mode: bool,
    /// Set when `code` is a byte-for-byte copy of the input starting at this
    /// offset, so every code offset maps to the input by a constant shift.
    pub verbatim_source_offset: Option<u32>,
    /// Every namespace import of this CommonJS module in the output stands
    /// for esbuild's one-argument `__toESM(require(...))` of it, which the
    /// unpacker lowered itself: for a module not marked `__esModule`, a copy
    /// of `module.exports` with `default` set to it, as a wildcard interop
    /// helper returns. Unpack reads each such import as that call
    /// ([`crate::require_edges::RequireEdges::collect`]).
    pub to_esm_namespace_imports: bool,
}

/// Whether extraction records where printed code came from in the input
/// (`UnpackedModule::generated_source_map`). Only output source maps, input
/// source maps and nested scope splitting need it, and recording costs emitter
/// bookkeeping for every token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourcePositions {
    #[default]
    Discard,
    Record,
}

impl SourcePositions {
    pub fn from_output_source_maps(enabled: bool) -> Self {
        if enabled {
            Self::Record
        } else {
            Self::Discard
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GeneratedSourceMapPoint {
    pub generated_offset: u32,
    pub source_offset: u32,
}

/// Extracted module text assembled from printed pieces, keeping each
/// piece's input mapping points aligned with its position in the whole text.
#[derive(Default)]
pub(crate) struct MappedCode {
    pub(crate) code: String,
    pub(crate) points: Vec<GeneratedSourceMapPoint>,
}

impl UnpackedModule {
    /// Append printed text to `code`, shifting its points into place.
    pub(crate) fn append_mapped(&mut self, piece: MappedCode) {
        append_shifted(&mut self.code, &mut self.generated_source_map, piece);
    }
}

impl MappedCode {
    /// Append text that has no input position (synthesized glue).
    pub(crate) fn push_str(&mut self, text: &str) {
        self.code.push_str(text);
    }

    /// Append printed text with points relative to its own start.
    pub(crate) fn push_mapped(&mut self, piece: MappedCode) {
        append_shifted(&mut self.code, &mut self.points, piece);
    }
}

/// Where an intermediate text's offsets land in the input.
#[derive(Clone, Copy)]
pub(crate) enum InputOffsets<'a> {
    /// The text is a byte-for-byte copy of the input starting here.
    Verbatim(u32),
    /// The text was printed; only offsets with an exact point are known.
    Printed(&'a [GeneratedSourceMapPoint]),
}

impl<'a> InputOffsets<'a> {
    pub(crate) fn of(module: &'a UnpackedModule) -> Option<Self> {
        match module.verbatim_source_offset {
            Some(start) => Some(Self::Verbatim(start)),
            None if module.generated_source_map.is_empty() => None,
            None => Some(Self::Printed(&module.generated_source_map)),
        }
    }

    pub(crate) fn input_offset(&self, offset: u32) -> Option<u32> {
        match *self {
            Self::Verbatim(start) => start.checked_add(offset),
            Self::Printed(points) => {
                let index = points.partition_point(|point| point.generated_offset < offset);
                points
                    .get(index)
                    .filter(|point| point.generated_offset == offset)
                    .map(|point| point.source_offset)
            }
        }
    }

    /// Carry points that target this intermediate text on to the input,
    /// dropping any whose target has no known input offset.
    pub(crate) fn compose(
        &self,
        points: &[GeneratedSourceMapPoint],
    ) -> Vec<GeneratedSourceMapPoint> {
        points
            .iter()
            .filter_map(|point| {
                Some(GeneratedSourceMapPoint {
                    generated_offset: point.generated_offset,
                    source_offset: self.input_offset(point.source_offset)?,
                })
            })
            .collect()
    }
}

fn append_shifted(code: &mut String, points: &mut Vec<GeneratedSourceMapPoint>, piece: MappedCode) {
    let base = code.len() as u32;
    points.extend(
        piece
            .points
            .into_iter()
            .map(|point| GeneratedSourceMapPoint {
                generated_offset: point.generated_offset + base,
                source_offset: point.source_offset,
            }),
    );
    code.push_str(&piece.code);
}

/// Convert an AST span to a 0-based byte range into the parsed source.
///
/// Returns `None` for dummy/synthesized spans and anything that does not
/// fall inside the span's source file.
pub(crate) fn span_byte_range(cm: &SourceMap, span: Span) -> Option<(u32, u32)> {
    if span.lo.0 == 0 || span.hi.0 == 0 || span.lo > span.hi {
        return None;
    }
    let file = cm.lookup_byte_offset(span.lo).sf;
    let start = span.lo.0.checked_sub(file.start_pos.0)?;
    let end = span.hi.0.checked_sub(file.start_pos.0)?;
    (end as usize <= file.src.len()).then_some((start, end))
}

/// Collect byte ranges for a sequence of spans, sorted and coalesced
/// (overlapping or touching ranges are merged).
pub(crate) fn spans_byte_ranges(
    cm: &SourceMap,
    spans: impl Iterator<Item = Span>,
) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = spans.filter_map(|s| span_byte_range(cm, s)).collect();
    ranges.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (lo, hi) in ranges {
        match out.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

pub(crate) fn source_fallback_for_stmts(cm: &SourceMap, statements: &[Stmt]) -> String {
    source_slice_for_stmts(cm, statements).0
}

/// Like [`source_fallback_for_stmts`], also returning the input byte offset the
/// copied text starts at.
pub(crate) fn source_slice_for_stmts(cm: &SourceMap, statements: &[Stmt]) -> (String, Option<u32>) {
    let (Some(first), Some(last)) = (statements.first(), statements.last()) else {
        return (String::new(), None);
    };
    let first_span = first.span();
    let last_span = last.span();
    if first_span.lo.0 == 0 || last_span.hi.0 == 0 || first_span.lo > last_span.hi {
        return (String::new(), None);
    }
    let file = cm.lookup_byte_offset(first_span.lo).sf;
    let start = first_span.lo.0.saturating_sub(file.start_pos.0) as usize;
    let end = last_span.hi.0.saturating_sub(file.start_pos.0) as usize;
    match file.src.get(start..end) {
        Some(text) => (text.to_string(), Some(start as u32)),
        None => (String::new(), None),
    }
}

/// Whether lifting `statements` out of their current function boundary would
/// expose a `return` belonging to that function. Returns nested inside another
/// function-like body do not belong to the boundary being considered.
pub(crate) fn function_level_returns(statements: &[Stmt]) -> (usize, bool) {
    #[derive(Default)]
    struct FunctionLevelReturn {
        count: usize,
        has_value: bool,
    }

    impl Visit for FunctionLevelReturn {
        fn visit_return_stmt(&mut self, statement: &swc_core::ecma::ast::ReturnStmt) {
            self.count += 1;
            self.has_value |= statement.arg.is_some();
        }

        fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

        fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}

        fn visit_constructor(&mut self, _: &swc_core::ecma::ast::Constructor) {}

        fn visit_getter_prop(&mut self, _: &swc_core::ecma::ast::GetterProp) {}

        fn visit_setter_prop(&mut self, _: &swc_core::ecma::ast::SetterProp) {}
    }

    let mut finder = FunctionLevelReturn::default();
    for statement in statements {
        statement.visit_with(&mut finder);
    }
    (finder.count, finder.has_value)
}

pub(crate) fn stmts_have_function_level_return(statements: &[Stmt]) -> bool {
    function_level_returns(statements).0 > 0
}

/// Finds an `await` of the visited code's own level: nested functions,
/// arrows, and accessors have their own.
#[derive(Default)]
struct FunctionLevelAwait {
    found: bool,
}

impl Visit for FunctionLevelAwait {
    fn visit_await_expr(&mut self, _: &swc_core::ecma::ast::AwaitExpr) {
        self.found = true;
    }

    // `for await` carries no AwaitExpr node; the loop head is the await.
    fn visit_for_of_stmt(&mut self, statement: &swc_core::ecma::ast::ForOfStmt) {
        if statement.is_await {
            self.found = true;
        }
        statement.visit_children_with(self);
    }

    // Nor does `await using`: its scope exit awaits.
    fn visit_using_decl(&mut self, declaration: &swc_core::ecma::ast::UsingDecl) {
        if declaration.is_await {
            self.found = true;
        }
        declaration.visit_children_with(self);
    }

    fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

    fn visit_arrow_expr(&mut self, _: &swc_core::ecma::ast::ArrowExpr) {}

    fn visit_constructor(&mut self, _: &swc_core::ecma::ast::Constructor) {}

    fn visit_getter_prop(&mut self, _: &swc_core::ecma::ast::GetterProp) {}

    fn visit_setter_prop(&mut self, _: &swc_core::ecma::ast::SetterProp) {}
}

fn stmts_have_function_level_await(statements: &[Stmt]) -> bool {
    let mut finder = FunctionLevelAwait::default();
    for statement in statements {
        statement.visit_with(&mut finder);
    }
    finder.found
}

/// Whether a module's top level awaits (`await`, `for await`).
pub(crate) fn module_items_have_top_level_await(items: &[ModuleItem]) -> bool {
    let mut finder = FunctionLevelAwait::default();
    for item in items {
        item.visit_with(&mut finder);
    }
    finder.found
}

/// Whether lifted statements observe the enclosing function's `this`,
/// `arguments`, or `new.target`. All three change meaning when the statements
/// move to ESM module scope or into a restored arrow boundary: `this` becomes
/// `undefined`, `arguments` becomes an unresolved reference, and `new.target`
/// becomes syntactically invalid. Ordinary functions, class bodies, and
/// accessors rebind them, so the scan does not descend into those; arrows
/// inherit them, so it does.
#[derive(Default)]
struct FunctionLevelSpecialBindings {
    found: bool,
    /// Leave `this` out: the caller keeps the statements in a scope that
    /// gives `this` the same value.
    ignore_this: bool,
}

impl Visit for FunctionLevelSpecialBindings {
    fn visit_this_expr(&mut self, _: &swc_core::ecma::ast::ThisExpr) {
        self.found |= !self.ignore_this;
    }

    fn visit_ident(&mut self, ident: &swc_core::ecma::ast::Ident) {
        if ident.sym == *"arguments" {
            self.found = true;
        }
    }

    fn visit_meta_prop_expr(&mut self, meta: &swc_core::ecma::ast::MetaPropExpr) {
        if meta.kind == swc_core::ecma::ast::MetaPropKind::NewTarget {
            self.found = true;
        }
    }

    fn visit_function(&mut self, _: &swc_core::ecma::ast::Function) {}

    fn visit_constructor(&mut self, _: &swc_core::ecma::ast::Constructor) {}

    fn visit_getter_prop(&mut self, prop: &swc_core::ecma::ast::GetterProp) {
        // The accessor body has its own function boundary, but a computed key
        // evaluates in the enclosing factory context.
        if let swc_core::ecma::ast::PropName::Computed(key) = &prop.key {
            key.visit_with(self);
        }
    }

    fn visit_setter_prop(&mut self, prop: &swc_core::ecma::ast::SetterProp) {
        // As with getters, do not enter the body; only the key is inherited.
        if let swc_core::ecma::ast::PropName::Computed(key) = &prop.key {
            key.visit_with(self);
        }
    }

    fn visit_static_block(&mut self, _: &swc_core::ecma::ast::StaticBlock) {}

    fn visit_class_prop(&mut self, prop: &swc_core::ecma::ast::ClassProp) {
        // Field initializers rebind `this`; computed keys evaluate outside.
        if let swc_core::ecma::ast::PropName::Computed(key) = &prop.key {
            key.visit_with(self);
        }
    }

    fn visit_private_prop(&mut self, _: &swc_core::ecma::ast::PrivateProp) {}
}

pub(crate) fn stmts_have_function_level_special_bindings(statements: &[Stmt]) -> bool {
    let mut finder = FunctionLevelSpecialBindings::default();
    for statement in statements {
        statement.visit_with(&mut finder);
    }
    finder.found
}

/// Like [`stmts_have_function_level_special_bindings`], but only `arguments`
/// and `new.target` count.
pub(crate) fn stmts_have_function_level_arguments_or_new_target(statements: &[Stmt]) -> bool {
    let mut finder = FunctionLevelSpecialBindings {
        ignore_this: true,
        ..Default::default()
    };
    for statement in statements {
        statement.visit_with(&mut finder);
    }
    finder.found
}

pub(crate) fn module_stmts_have_function_level_special_bindings(module: &Module) -> bool {
    let mut finder = FunctionLevelSpecialBindings::default();
    for item in &module.body {
        if let ModuleItem::Stmt(statement) = item {
            statement.visit_with(&mut finder);
        }
    }
    finder.found
}

pub(crate) fn expr_has_function_level_special_bindings(
    expression: &swc_core::ecma::ast::Expr,
) -> bool {
    let mut finder = FunctionLevelSpecialBindings::default();
    expression.visit_with(&mut finder);
    finder.found
}

pub(crate) fn arrow_iife_call(statements: Vec<Stmt>) -> swc_core::ecma::ast::Expr {
    arrow_iife_call_with_async(statements, false)
}

pub(crate) fn arrow_iife_call_with_async(
    statements: Vec<Stmt>,
    force_async: bool,
) -> swc_core::ecma::ast::Expr {
    use swc_core::common::{SyntaxContext, DUMMY_SP};
    use swc_core::ecma::ast::{
        ArrowExpr, ArrowFunctionBody, CallExpr, Callee, Expr, FunctionBody, ParenExpr,
    };

    let is_async = force_async || stmts_have_function_level_await(&statements);
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        ctxt: SyntaxContext::empty(),
        callee: Callee::Expr(Box::new(Expr::Paren(ParenExpr {
            span: DUMMY_SP,
            expr: Box::new(Expr::Arrow(ArrowExpr {
                span: DUMMY_SP,
                ctxt: SyntaxContext::empty(),
                params: Vec::new(),
                body: Box::new(ArrowFunctionBody::FunctionBody(FunctionBody {
                    span: DUMMY_SP,
                    stmts: statements,
                })),
                is_async,
                is_generator: false,
                type_params: None,
                return_type: None,
            })),
        }))),
        args: Vec::new(),
        type_args: None,
    })
}

/// Whether extraction can rename removed factory parameters without changing
/// which binding a printed identifier resolves to. `merged_targets` are free
/// target names the caller accepted as the same binding as the renamed
/// parameter.
pub(crate) fn runtime_binding_renames_are_safe(
    module: &Module,
    renames: &[BindingRename],
    merged_targets: &crate::collections::HashSet<BindingId>,
) -> bool {
    let uses = BindingUseIndex::collect(module);
    let relevant = renames
        .iter()
        .filter(|rename| uses.use_count(&rename.old) > 0 || uses.has_declaration(&rename.old))
        .collect::<Vec<_>>();
    if relevant.is_empty() {
        return true;
    }

    let module_names = collect_module_names(module);
    let bindings = relevant
        .iter()
        .map(|rename| rename.old.clone())
        .collect::<crate::collections::HashSet<_>>();
    let shadow_index = RenameShadowIndex::for_bindings(module, &bindings);

    relevant.into_iter().all(|rename| {
        let target = (rename.new.clone(), rename.old.1);
        !module_names.contains(&rename.new)
            && (uses.use_count(&target) == 0 || merged_targets.contains(&target))
            && !uses.has_declaration(&target)
            && !shadow_index.rename_causes_shadowing(&rename.old, &rename.new)
    })
}

/// Make bound-local conflicts safe before factory runtime parameters receive
/// their canonical names. Free references to a target name are a rejection
/// because renaming them would change host-environment lookup, with one
/// exception: when `external_require_call` accepts every free `require` (each
/// one a call), the loader parameter takes the name and the two merge.
///
/// The output treats `require` as the host require (webpack and Turbopack
/// externals already become `require("name")`), and a bundler leaves a free
/// `require` only where the author opted out of bundling
/// (`__non_webpack_require__`, `turbopackIgnore`). The predicate must reject a
/// call that the module-id rewriters would turn into an internal edge.
pub(crate) fn deconflict_runtime_binding_renames(
    module: &mut Module,
    renames: &[BindingRename],
    external_require_call: Option<&dyn Fn(&CallExpr) -> bool>,
) -> bool {
    let uses = BindingUseIndex::collect(module);
    let relevant = renames
        .iter()
        .filter(|rename| uses.use_count(&rename.old) > 0 || uses.has_declaration(&rename.old))
        .collect::<Vec<_>>();
    if relevant.is_empty() {
        return true;
    }

    // The stripped factory parameters and free globals both carry the
    // unresolved context. A pre-existing free target therefore cannot be
    // hygienically renamed or kept distinct in the standalone module.
    let mut merged_targets = crate::collections::HashSet::default();
    for rename in &relevant {
        let target = (rename.new.clone(), rename.old.1);
        if uses.use_count(&target) == 0 {
            continue;
        }
        let mergeable = rename.new.as_ref() == "require"
            && !uses
                .declared_bindings()
                .iter()
                .any(|binding| binding.0 == rename.new)
            && external_require_call.is_some_and(|accepts| {
                free_target_uses_are_accepted_calls(module, &target, accepts)
            });
        if !mergeable {
            return false;
        }
        merged_targets.insert(target);
    }

    let module_names = collect_module_names(module);
    let bindings = relevant
        .iter()
        .map(|rename| rename.old.clone())
        .collect::<crate::collections::HashSet<_>>();
    let shadow_index = RenameShadowIndex::for_bindings(module, &bindings);
    let declared_bindings = uses.declared_bindings();
    let mut conflicts = crate::collections::HashSet::default();

    for rename in relevant {
        if !module_names.contains(&rename.new)
            && !shadow_index.rename_causes_shadowing(&rename.old, &rename.new)
            && !binding_replacement_would_be_shadowed(module, &rename.old, &rename.new)
        {
            continue;
        }

        conflicts.extend(
            declared_bindings
                .iter()
                .filter(|binding| binding.0 == rename.new)
                .cloned(),
        );
    }

    if conflicts.is_empty() {
        return runtime_binding_renames_are_safe(module, renames, &merged_targets);
    }

    let mut used_names = uses
        .referenced_bindings()
        .into_iter()
        .chain(declared_bindings)
        .map(|binding| binding.0)
        .collect::<crate::collections::HashSet<_>>();
    used_names.extend(renames.iter().map(|rename| rename.new.clone()));

    let mut conflicts = conflicts.into_iter().collect::<Vec<_>>();
    conflicts.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.as_u32().cmp(&right.1.as_u32()))
    });
    let local_renames = conflicts
        .into_iter()
        .map(|old| {
            let new = fresh_runtime_local_name(&old.0, &mut used_names);
            BindingRename { old, new }
        })
        .collect::<Vec<_>>();
    rename_bindings_in_module(module, &local_renames);

    runtime_binding_renames_are_safe(module, renames, &merged_targets)
}

/// Whether every use of the free `target` is the callee of a call that
/// `accepts` allows. Any other use (a value, a member, `typeof`) rejects.
fn free_target_uses_are_accepted_calls(
    module: &Module,
    target: &BindingId,
    accepts: &dyn Fn(&CallExpr) -> bool,
) -> bool {
    struct Checker<'a> {
        target: &'a BindingId,
        accepts: &'a dyn Fn(&CallExpr) -> bool,
        accepted: bool,
    }

    impl Visit for Checker<'_> {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            if let Callee::Expr(callee) = &call.callee {
                if let Expr::Ident(ident) = strip_parens(callee) {
                    if ident.sym == self.target.0 && ident.ctxt == self.target.1 {
                        self.accepted &= (self.accepts)(call);
                        call.args.visit_with(self);
                        return;
                    }
                }
            }
            call.visit_children_with(self);
        }

        fn visit_ident(&mut self, ident: &Ident) {
            if ident.sym == self.target.0 && ident.ctxt == self.target.1 {
                self.accepted = false;
            }
        }
    }

    let mut checker = Checker {
        target,
        accepts,
        accepted: true,
    };
    module.visit_with(&mut checker);
    checker.accepted
}

fn fresh_runtime_local_name(
    name: &Atom,
    used_names: &mut crate::collections::HashSet<Atom>,
) -> Atom {
    let base = Atom::from(format!("_{name}"));
    if used_names.insert(base.clone()) {
        return base;
    }

    let mut suffix = 2usize;
    loop {
        let candidate = Atom::from(format!("_{name}_{suffix}"));
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

pub(crate) fn generated_source_map_points(
    generated_code: &str,
    cm: &SourceMap,
    mappings: &[(BytePos, LineCol)],
) -> Vec<GeneratedSourceMapPoint> {
    let line_starts = line_start_offsets(generated_code);
    let mut points = mappings
        .iter()
        .filter_map(|(source_pos, generated_pos)| {
            if source_pos.0 == 0 {
                return None;
            }
            let generated_offset =
                line_col_to_byte_offset(&line_starts, generated_code, generated_pos)?;
            let file = cm.lookup_byte_offset(*source_pos).sf;
            let source_offset = source_pos.0.checked_sub(file.start_pos.0)?;
            (source_offset as usize <= file.src.len()).then_some(GeneratedSourceMapPoint {
                generated_offset,
                source_offset,
            })
        })
        .collect::<Vec<_>>();

    points.sort_unstable_by_key(|point| (point.generated_offset, point.source_offset));
    points.dedup();
    points
}

fn line_start_offsets(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (idx, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_col_to_byte_offset(line_starts: &[usize], source: &str, loc: &LineCol) -> Option<u32> {
    let line_start = *line_starts.get(loc.line as usize)?;
    let line_end = source[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(source.len());
    let line = &source[line_start..line_end];
    let mut utf16_col = 0u32;
    let mut byte_col = 0usize;
    for ch in line.chars() {
        if utf16_col == loc.col {
            break;
        }
        utf16_col = utf16_col.checked_add(ch.len_utf16() as u32)?;
        byte_col = byte_col.checked_add(ch.len_utf8())?;
        if utf16_col > loc.col {
            return None;
        }
    }
    if utf16_col != loc.col {
        return None;
    }
    let offset = line_start.checked_add(byte_col)?;
    (offset <= source.len()).then_some(offset as u32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BundleFormat {
    Webpack5,
    Webpack4,
    Browserify,
    ClosureModuleManager,
    SystemJs,
    Esbuild,
    Metro,
    Amd,
    Turbopack,
    ScopeHoisted,
}

impl BundleFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webpack5 => "webpack5",
            Self::Webpack4 => "webpack4",
            Self::Browserify => "browserify",
            Self::ClosureModuleManager => "closure-module-manager",
            Self::SystemJs => "systemjs",
            Self::Esbuild => "esbuild",
            Self::Metro => "metro",
            Self::Amd => "amd",
            Self::Turbopack => "turbopack",
            Self::ScopeHoisted => "scope-hoisted",
        }
    }
}

pub struct UnpackResult {
    pub modules: Vec<UnpackedModule>,
    pub report_import_cycle_warnings: bool,
    /// The detected container registers its modules into a cross-asset runtime
    /// registry (e.g. a webpack JSONP/CommonJS lazy chunk): consumers may live
    /// in other physical assets, so the absence of a local importer is not
    /// evidence that a module is dead. Dead-module elimination must fail
    /// closed for these modules.
    pub external_consumers: bool,
    pub format: BundleFormat,
}

/// Current result of the internal chunk-enumeration inspection path.
///
/// This is exposed from `wakaru-core` only for the hidden CLI command. The
/// implementation crate is not a supported integration surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkEnumerationReport {
    pub detected_format: Option<BundleFormat>,
    pub enumeration: Option<chunk_enumeration::ChunkEnumeration>,
}

/// Detector-owned AST that has completed bundler-specific normalization.
///
/// This is private to the core pipeline. Public/raw unpack APIs materialize it
/// into `UnpackedModule::code`; the normal driver can instead consume it at the
/// Phase 1 boundary and avoid the intermediate emit/parse round trip.
pub(crate) struct PreparedModuleAst {
    pub(crate) globals: Globals,
    pub(crate) module: Module,
    pub(crate) unresolved_mark: Mark,
    pub(crate) recoverable_parse_errors: Vec<RecoverableParseError>,
}

/// Parser recovery details retained across the detector/driver boundary.
pub(crate) struct RecoverableParseError {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) message: String,
}

/// Detector-local reason why one structurally identified module could not be
/// normalized safely.
///
/// These modules retain their raw extracted body and must bypass every driver
/// transform and fact collector. The sidecar is intentionally internal: raw
/// detector APIs have no module-graph quality contract, while the normal
/// driver turns this into a stable operational diagnostic and failed status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DetectedModuleFailure {
    /// A written factory parameter (`module`, `exports`, or the loader, by its
    /// canonical name) whose second lifetime could not be separated.
    WebpackRuntimeParameterReuse { parameter: &'static str },
    /// Renaming the factory parameters to `module`/`exports`/`require` would
    /// capture a free reference of that name.
    WebpackFreeNameCapture,
    /// A factory another detector translated into webpack's calling
    /// convention could not be normalized for another reason.
    TranslatedFactoryNormalization,
    /// A Turbopack factory uses its runtime context without a known
    /// translation.
    TurbopackUnsupportedRuntime(TurbopackContextUse),
}

/// Detector-local fact about a module that was normalized but kept a runtime
/// dependency the split output cannot satisfy. Unlike
/// [`DetectedModuleFailure`], the module goes through the normal pipeline;
/// the driver reports the note as a non-error diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DetectedModuleNote {
    /// A Turbopack factory keeps runtime members without a module-graph
    /// meaning (chunk loading, path resolution, the host `require`) as calls
    /// through an undefined `__turbopack_context__`. Carries the first
    /// member's letter.
    TurbopackRuntimeResidual(char),
}

/// How a Turbopack factory used its runtime context when no translation
/// applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurbopackContextUse {
    /// A runtime member such as `ctx.L`, by its letter.
    Member(char),
    /// The 15.3–15.4 `__dirname` preamble binding.
    Dirname,
    /// The context escapes as a value, or a member has a longer name.
    Other,
}

/// Internal detector result. `prepared` is always aligned one-for-one with
/// `result.modules`; a `None` entry means that module is source-only.
pub(crate) struct DetectedBundle {
    pub(crate) result: UnpackResult,
    pub(crate) prepared: Vec<Option<PreparedModuleAst>>,
    pub(crate) module_failures: crate::collections::HashMap<String, DetectedModuleFailure>,
    pub(crate) module_notes: crate::collections::HashMap<String, DetectedModuleNote>,
    /// Numeric module identities proven directly from webpack container keys.
    ///
    /// The public/raw module id is a string for compatibility, so it cannot
    /// distinguish a syntactically numeric object key (`17`) from a quoted
    /// numeric key (`"17"`). The latter does not prove the type webpack passed
    /// as `moduleId`, so runtime recovery must not parse the public id or guess
    /// from the emitted filename.
    pub(crate) webpack_numeric_module_ids: crate::collections::HashMap<String, f64>,
    /// Per factory filename: the string module ids the factory loads through
    /// its loader parameter that its own table does not hold. Only these
    /// calls may link to a module of another input; any other string
    /// `require` is an authored or already-rewritten request.
    pub(crate) webpack_absent_string_ids:
        crate::collections::HashMap<String, crate::collections::HashSet<String>>,
    /// Factories whose surrounding container proves webpack 4's minified
    /// `module.i` module-identity spelling. Modern webpack uses `module.id`;
    /// a bare `.i` in a modern chunk must not be guessed from the table key.
    pub(crate) webpack_legacy_module_i: crate::collections::HashSet<String>,
    /// Modules holding the input's own top-level code rather than a factory
    /// (a webpack chunk's prelude). The bundle runtime does not call them, so
    /// they get no factory runtime facts.
    pub(crate) script_modules: crate::collections::HashSet<String>,
    pub(crate) chunk_ids: crate::collections::HashSet<usize>,
    /// Names of the chunk-loading globals the input pushes into or binds as a
    /// runtime: the input's build identity for cross-input module-id rewrites.
    pub(crate) chunk_loading_globals: Vec<String>,
    /// The ids the input's webpack 5 runtimes assign to
    /// `__webpack_require__.j`, for folding runtime-id conditions in shared
    /// modules.
    pub(crate) webpack_runtime_ids: Vec<webpack5_runtime_id::WebpackRuntimeId>,
    /// Statically extracted webpack chunk-reference surface, when one was
    /// found. Populated only for the dedicated debug inspection path and
    /// never consumed by module recovery.
    pub(crate) chunk_enumeration: Option<chunk_enumeration::ChunkEnumeration>,
    pub(crate) input_has_esm_declarations: bool,
    materialize_cm: Option<Lrc<SourceMap>>,
}

impl DetectedBundle {
    pub(crate) fn from_result(result: UnpackResult) -> Self {
        let prepared = std::iter::repeat_with(|| None)
            .take(result.modules.len())
            .collect();
        Self {
            result,
            prepared,
            module_failures: Default::default(),
            module_notes: Default::default(),
            webpack_numeric_module_ids: Default::default(),
            webpack_absent_string_ids: Default::default(),
            webpack_legacy_module_i: Default::default(),
            script_modules: Default::default(),
            chunk_ids: Default::default(),
            chunk_loading_globals: Vec::new(),
            webpack_runtime_ids: Vec::new(),
            chunk_enumeration: None,
            input_has_esm_declarations: false,
            materialize_cm: None,
        }
    }

    pub(crate) fn new(
        result: UnpackResult,
        prepared: Vec<Option<PreparedModuleAst>>,
        materialize_cm: Lrc<SourceMap>,
    ) -> Self {
        assert_eq!(
            result.modules.len(),
            prepared.len(),
            "prepared AST sidecar must align with unpacked modules"
        );
        Self {
            result,
            prepared,
            module_failures: Default::default(),
            module_notes: Default::default(),
            webpack_numeric_module_ids: Default::default(),
            webpack_absent_string_ids: Default::default(),
            webpack_legacy_module_i: Default::default(),
            script_modules: Default::default(),
            chunk_ids: Default::default(),
            chunk_loading_globals: Vec::new(),
            webpack_runtime_ids: Vec::new(),
            chunk_enumeration: None,
            input_has_esm_declarations: false,
            materialize_cm: Some(materialize_cm),
        }
    }

    pub(crate) fn with_module_failures(
        mut self,
        failures: crate::collections::HashMap<String, DetectedModuleFailure>,
    ) -> Self {
        debug_assert!(failures.keys().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.module_failures = failures;
        self
    }

    pub(crate) fn with_module_notes(
        mut self,
        notes: crate::collections::HashMap<String, DetectedModuleNote>,
    ) -> Self {
        debug_assert!(notes.keys().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.module_notes = notes;
        self
    }

    pub(crate) fn with_webpack_numeric_module_ids(
        mut self,
        module_ids: crate::collections::HashMap<String, f64>,
    ) -> Self {
        debug_assert!(module_ids.keys().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.webpack_numeric_module_ids = module_ids;
        self
    }

    pub(crate) fn with_webpack_absent_string_ids(
        mut self,
        absent_string_ids: crate::collections::HashMap<String, crate::collections::HashSet<String>>,
    ) -> Self {
        debug_assert!(absent_string_ids.keys().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.webpack_absent_string_ids = absent_string_ids;
        self
    }

    pub(crate) fn with_webpack_legacy_module_i(
        mut self,
        filenames: crate::collections::HashSet<String>,
    ) -> Self {
        debug_assert!(filenames.iter().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.webpack_legacy_module_i = filenames;
        self
    }

    pub(crate) fn with_script_modules(
        mut self,
        filenames: crate::collections::HashSet<String>,
    ) -> Self {
        debug_assert!(filenames.iter().all(|filename| self
            .result
            .modules
            .iter()
            .any(|module| &module.filename == filename)));
        self.script_modules = filenames;
        self
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        UnpackResult,
        Vec<Option<PreparedModuleAst>>,
        crate::collections::HashMap<String, DetectedModuleFailure>,
        crate::collections::HashMap<String, DetectedModuleNote>,
    ) {
        (
            self.result,
            self.prepared,
            self.module_failures,
            self.module_notes,
        )
    }

    pub(crate) fn materialize_prepared(mut self) -> anyhow::Result<Self> {
        let cm = self.materialize_cm.take();
        for (module, prepared) in self.result.modules.iter_mut().zip(&mut self.prepared) {
            let prepared = prepared.take();
            let Some(prepared) = prepared else {
                continue;
            };
            let cm = cm
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("prepared module is missing its source map"))?;
            let (code, generated_source_map) = prepared.materialize(cm.clone())?;
            module.code = code;
            module.generated_source_map = generated_source_map;
            module.mapped_in_every_mode = true;
        }
        Ok(self)
    }

    pub(crate) fn materialize(self) -> anyhow::Result<UnpackResult> {
        Ok(self.materialize_prepared()?.result)
    }
}

impl From<UnpackResult> for DetectedBundle {
    fn from(result: UnpackResult) -> Self {
        Self::from_result(result)
    }
}

/// Re-derives every `SyntaxContext` in a detector-prepared module.
///
/// Detectors resolve a synthetic module once and then keep rewriting it:
/// stripping the factory wrapper, lifting runtime parameters into locals,
/// synthesizing bindings. Those later identifiers follow detector-local
/// conventions rather than resolver output. Clearing and resolving again at
/// the handoff gives the rule pipeline the same contexts a parsed module
/// would have, so the detector's conventions never reach a rule. Must run
/// inside the module's `Globals`.
pub(crate) fn resolve_prepared_module(module: &mut Module) -> Mark {
    clear_syntax_contexts(module);
    let unresolved_mark = Mark::new();
    let top_level_mark = Mark::new();
    module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
    unresolved_mark
}

/// Puts a node back in the unresolved form the parser returns.
fn clear_syntax_contexts<N: VisitMutWith<ClearContexts>>(node: &mut N) {
    node.visit_mut_with(&mut ClearContexts);
}

struct ClearContexts;

impl VisitMut for ClearContexts {
    fn visit_mut_syntax_context(&mut self, ctxt: &mut SyntaxContext) {
        *ctxt = SyntaxContext::empty();
    }
}

impl PreparedModuleAst {
    pub(crate) fn materialize(
        self,
        cm: Lrc<SourceMap>,
    ) -> anyhow::Result<(String, Vec<GeneratedSourceMapPoint>)> {
        let Self {
            globals, module, ..
        } = self;
        GLOBALS.set(&globals, || {
            let span = tracing::info_span!("unpacker: prepared emit");
            let _enter = span.enter();
            emit_module_with_source_map(&module, cm)
        })
    }
}

/// Print an extracted module, recording input points only when `positions`
/// asks for them.
pub(crate) fn emit_module_with_positions(
    module: &Module,
    cm: Lrc<SourceMap>,
    cfg: Config,
    positions: SourcePositions,
) -> anyhow::Result<MappedCode> {
    let mut output = Vec::new();
    let mut srcmap_buf = Vec::new();
    {
        let srcmap = (positions == SourcePositions::Record).then_some(&mut srcmap_buf);
        let mut emitter = Emitter {
            cfg,
            cm: cm.clone(),
            comments: None,
            wr: JsWriter::new(cm.clone(), "\n", &mut output, srcmap),
        };
        emitter
            .emit_module(module)
            .map_err(|error| anyhow::anyhow!("emit error: {error:?}"))?;
    }
    let code = String::from_utf8(output).map_err(|error| anyhow::anyhow!("utf8 error: {error}"))?;
    let points = generated_source_map_points(&code, &cm, &srcmap_buf);
    Ok(MappedCode { code, points })
}

pub(crate) fn emit_module_with_source_map(
    module: &Module,
    cm: Lrc<SourceMap>,
) -> anyhow::Result<(String, Vec<GeneratedSourceMapPoint>)> {
    let mut output = Vec::new();
    let mut srcmap_buf = Vec::new();
    {
        let mut emitter = Emitter {
            cfg: Config::default().with_minify(false),
            cm: cm.clone(),
            comments: None,
            wr: JsWriter::new(cm.clone(), "\n", &mut output, Some(&mut srcmap_buf)),
        };
        emitter
            .emit_module(module)
            .map_err(|error| anyhow::anyhow!("emit error: {error:?}"))?;
    }
    let code = String::from_utf8(output).map_err(|error| anyhow::anyhow!("utf8 error: {error}"))?;
    let mappings = generated_source_map_points(&code, &cm, &srcmap_buf);
    Ok((code, mappings))
}

impl UnpackResult {
    pub(crate) fn new(modules: Vec<UnpackedModule>, format: BundleFormat) -> Self {
        Self {
            modules,
            report_import_cycle_warnings: true,
            external_consumers: false,
            format,
        }
    }

    pub(crate) fn without_cycle_warnings(
        modules: Vec<UnpackedModule>,
        format: BundleFormat,
    ) -> Self {
        Self {
            modules,
            report_import_cycle_warnings: false,
            external_consumers: false,
            format,
        }
    }

    /// Mark every module in this result as reachable from other physical
    /// assets (see [`UnpackResult::external_consumers`]).
    pub(crate) fn with_external_consumers(mut self) -> Self {
        self.external_consumers = true;
        self
    }
}

pub(crate) use crate::analysis::BindingId;

pub(crate) use crate::driver::sanitize_relative_path;

const JAVASCRIPT_LIKE_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "jsx", "ts", "tsx", "mts", "cts"];

/// The output filename for a module whose source path, as the bundle spells
/// it, is `path`: [`sanitize_relative_path`], then `.js` unless the path
/// already ends in a JavaScript or TypeScript extension.
///
/// A bundler turns JSON, styles, and other assets into JavaScript modules, so
/// a file named `package.json` would hold code that no tool reads as code. The
/// source extension stays visible as provenance (`package.json.js`).
pub(super) fn module_path_filename(path: &str, fallback: &str) -> String {
    let mut filename = sanitize_relative_path(path, fallback);
    if !has_javascript_like_extension(&filename) {
        filename.push_str(".js");
    }
    filename
}

pub(super) fn has_javascript_like_extension(filename: &str) -> bool {
    std::path::Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            JAVASCRIPT_LIKE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}
pub(crate) use esbuild::imported_helpers::{
    with_imported_helpers, FactoryPositionImport, ImportedLazyHelpers, LazyHelperKind,
    LazyHelperLinkFacts,
};

pub fn unpack_bundle(source: &str) -> Option<UnpackResult> {
    try_unpack_bundle(source).ok().flatten()
}

pub fn try_unpack_bundle(source: &str) -> anyhow::Result<Option<UnpackResult>> {
    try_unpack_bundle_with_positions(source, SourcePositions::Discard)
}

pub(crate) fn try_unpack_bundle_with_positions(
    source: &str,
    positions: SourcePositions,
) -> anyhow::Result<Option<UnpackResult>> {
    try_prepare_bundle(source, positions)?
        .map(DetectedBundle::materialize)
        .transpose()
}

pub(crate) enum PreparedSource {
    Bundle(Box<DetectedBundle>),
    /// No detector split the input. `refusal` is set when one matched its
    /// format and then refused the split; see [`refusal`].
    Plain {
        prepared: Option<PreparedModuleAst>,
        refusal: Option<refusal::SplitRefusal>,
        /// The webpack 5 runtime the input holds without a module table.
        webpack_runtime: Option<Box<webpack5_runtime_id::UndetectedWebpackRuntime>>,
    },
}

pub(crate) fn try_prepare_bundle(
    source: &str,
    positions: SourcePositions,
) -> anyhow::Result<Option<DetectedBundle>> {
    GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let (mut module, recoverable_parse_errors) = {
            let span = tracing::info_span!("parse_bundle");
            let _enter = span.enter();
            parse_es_module_with_recovery(source, "bundle.js", cm.clone())?
        };
        if !recoverable_parse_errors.is_empty() || has_strict_mode_syntax_hazard(&module) {
            return Ok(None);
        }
        // A refusal inside this detection (for example of a bundle nested in
        // a SystemJS register) belongs to no caller's input.
        let (detected, _) =
            refusal::capture(|| detect_parsed_source(&mut module, cm, source, false, positions));
        Ok(detected)
    })
}

/// A plain input's AST is prepared when `prepare_plain_ast` is set, and
/// always for an input a detector refused: a caller that skips plain inputs
/// may still process a refused bundle as one file.
///
/// Also returns the input's facts for linking lazy helpers across inputs
/// (see [`esbuild::imported_helpers`]), read from the parsed module before
/// detection; they are empty when detection does not run.
pub(crate) fn try_prepare_source(
    source: &str,
    filename: &str,
    prepare_plain_ast: bool,
    positions: SourcePositions,
) -> anyhow::Result<(PreparedSource, LazyHelperLinkFacts)> {
    enum PreparedSourceParts {
        Bundle(Box<DetectedBundle>),
        Plain {
            module: Module,
            unresolved_mark: Mark,
            recoverable_parse_errors: Vec<RecoverableParseError>,
        },
        PlainUnprepared,
    }

    let globals = Globals::new();
    let mut split_refusal = None;
    let mut link_facts = LazyHelperLinkFacts::default();
    let mut webpack_runtime = None;
    let prepared = GLOBALS.set(&globals, || -> anyhow::Result<PreparedSourceParts> {
        let cm: Lrc<SourceMap> = Default::default();
        let (mut module, recoverable_parse_errors) = {
            let span = tracing::info_span!("parse_bundle");
            let _enter = span.enter();
            parse_es_module_with_recovery(source, filename, cm.clone())?
        };

        if recoverable_parse_errors.is_empty() && !has_strict_mode_syntax_hazard(&module) {
            link_facts = esbuild::imported_helpers::lazy_helper_link_facts(&module);
            let (detected, refused) = refusal::capture(|| {
                detect_parsed_source(&mut module, cm, source, false, positions)
            });
            if let Some(result) = detected {
                return Ok(PreparedSourceParts::Bundle(Box::new(result)));
            }
            split_refusal = refused;
            webpack_runtime =
                webpack5_runtime_id::undetected_webpack_runtime(&module).map(Box::new);
        }

        if prepare_plain_ast || split_refusal.is_some() {
            let unresolved_mark = {
                let span = tracing::info_span!("prepare_plain: resolver");
                let _enter = span.enter();
                let unresolved_mark = Mark::new();
                let top_level_mark = Mark::new();
                module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
                unresolved_mark
            };
            Ok(PreparedSourceParts::Plain {
                module,
                unresolved_mark,
                recoverable_parse_errors,
            })
        } else {
            Ok(PreparedSourceParts::PlainUnprepared)
        }
    })?;

    let source = match prepared {
        PreparedSourceParts::Bundle(bundle) => PreparedSource::Bundle(bundle),
        PreparedSourceParts::Plain {
            module,
            unresolved_mark,
            recoverable_parse_errors,
        } => PreparedSource::Plain {
            prepared: Some(PreparedModuleAst {
                globals,
                module,
                unresolved_mark,
                recoverable_parse_errors,
            }),
            refusal: split_refusal,
            webpack_runtime,
        },
        PreparedSourceParts::PlainUnprepared => PreparedSource::Plain {
            prepared: None,
            refusal: split_refusal,
            webpack_runtime,
        },
    };
    Ok((source, link_facts))
}

fn detect_parsed_source(
    module: &mut Module,
    cm: Lrc<SourceMap>,
    source: &str,
    collect_chunk_enumeration: bool,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    if let Some(result) = detect_parsed_module(
        module,
        cm.clone(),
        source,
        collect_chunk_enumeration,
        positions,
    ) {
        return Some(result);
    }
    // A minifier can merge the bundle statement with code minified alongside
    // it into one top-level comma sequence. Detection runs again with every
    // element as its own statement. An input that is still no bundle gets its
    // parsed statements back, so its plain output does not change.
    let span = tracing::info_span!("detect_split_top_level_sequences");
    let _enter = span.enter();
    let split = sequence_split::split_top_level_sequences(module)?;
    let detected = detect_split_module(module, cm, source, collect_chunk_enumeration, positions);
    if detected.is_none() {
        split.restore(module);
    }
    detected
}

/// The detectors that run again on a module whose top-level sequences were
/// split, in detection order. Each builds its output from the AST, where a
/// split element carries the parentheses it needs to begin a statement.
/// Detectors that copy top-level statements as source text (Turbopack's
/// prelude, esbuild's scope hoisting, Closure's shared bootstrap) would copy
/// an element without its `;` or those parentheses, and no producer merges
/// their bundles into a sequence, so they do not run. AMD takes only its
/// path for defines: the single-UMD fallback belongs to the parsed input.
fn detect_split_module(
    module: &mut Module,
    cm: Lrc<SourceMap>,
    source: &str,
    collect_chunk_enumeration: bool,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    let result = webpack5::detect_from_module_prepared(module, cm.clone(), positions)
        .or_else(|| {
            webpack5::detect_runtime_entry_from_module(module, source)
                .map(DetectedBundle::from_result)
        })
        .or_else(|| webpack4::detect_from_module(module, cm.clone(), positions))
        .or_else(|| webpack5::detect_chunk_from_module_prepared(module, cm.clone()))
        .or_else(|| browserify::detect_from_module_prepared(module, cm.clone()))
        .or_else(|| {
            amd::detect_define_modules_from_module(module, cm, positions)
                .map(DetectedBundle::from_result)
        })?;
    Some(finish_detected(result, module, collect_chunk_enumeration))
}

/// Adds the input-level facts every detection result carries.
fn finish_detected(
    mut result: DetectedBundle,
    module: &mut Module,
    collect_chunk_enumeration: bool,
) -> DetectedBundle {
    result.chunk_ids = webpack5::detect_chunk_ids_from_module(module);
    result.chunk_loading_globals = chunk_loading_global::chunk_loading_globals(module);
    result.webpack_runtime_ids = webpack5_runtime_id::webpack_runtime_ids(module);
    result.input_has_esm_declarations = module
        .body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)));
    if collect_chunk_enumeration {
        let unresolved_mark = resolve_chunk_enumeration_module(module);
        result.chunk_enumeration = chunk_enumeration::extract_chunk_enumeration(
            module,
            result.result.format,
            unresolved_mark,
        );
    }
    result
}

fn detect_parsed_module(
    module: &mut Module,
    cm: Lrc<SourceMap>,
    source: &str,
    collect_chunk_enumeration: bool,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    if let Some(result) = detect_bundle_candidate(module, cm.clone(), source, true, positions) {
        return Some(finish_detected(result, module, collect_chunk_enumeration));
    }
    let input_has_esm_declarations = module
        .body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)));
    let chunk_ids = webpack5::detect_chunk_ids_from_module(module);

    if let Some(mut result) = wrappers::try_detect_bun_compile_candidate(module, |candidate| {
        detect_owned_bun_candidate(candidate, cm.clone(), source, positions)
    }) {
        result.chunk_ids = chunk_ids;
        result.chunk_loading_globals = chunk_loading_global::chunk_loading_globals(module);
        result.webpack_runtime_ids = webpack5_runtime_id::webpack_runtime_ids(module);
        result.input_has_esm_declarations = input_has_esm_declarations;
        return Some(result);
    }

    for mut unwrapped in wrappers::unwrap_candidates(module) {
        // Detection on `module` already found no bundle in the code beside
        // the wrapper, so copy that code only once the body is one.
        if unwrapped.lacks_code_beside() {
            let body_is_bundle =
                detect_unwrapped_candidate(module, &unwrapped, cm.clone(), source, positions)
                    .is_some();
            if !body_is_bundle {
                continue;
            }
            unwrapped.add_code_beside();
        }
        if let Some(mut result) =
            detect_unwrapped_candidate(module, &unwrapped, cm.clone(), source, positions)
        {
            let mut candidate = unwrapped.module;
            result.chunk_ids = chunk_ids;
            // The unwrapped body holds the chunk push a wrapper hid from the top level.
            result.chunk_loading_globals = chunk_loading_global::chunk_loading_globals(&candidate);
            result.webpack_runtime_ids = webpack5_runtime_id::webpack_runtime_ids(&candidate);
            result.input_has_esm_declarations = input_has_esm_declarations;
            if collect_chunk_enumeration {
                let unresolved_mark = resolve_chunk_enumeration_module(&mut candidate);
                result.chunk_enumeration = chunk_enumeration::extract_chunk_enumeration(
                    &candidate,
                    result.result.format,
                    unresolved_mark,
                );
            }
            return Some(result);
        }
    }

    let result = {
        let span = tracing::info_span!("detect_amd");
        let _enter = span.enter();
        amd::detect_from_module(module, cm, positions)
    };
    result.map(|result| {
        let mut detected = DetectedBundle::from_result(result);
        detected.chunk_ids = chunk_ids;
        detected.chunk_loading_globals = chunk_loading_global::chunk_loading_globals(module);
        detected.webpack_runtime_ids = webpack5_runtime_id::webpack_runtime_ids(module);
        detected.input_has_esm_declarations = input_has_esm_declarations;
        detected
    })
}

/// Detects the bundle inside a wrapper of `module`.
///
/// Most detectors take modules out of the body and need only its shape. The
/// esbuild splitter keeps the body's own code as the entry, which can read
/// the factory's parameters (`exports`, an external dependency), so it gets
/// the body with those bound. When they cannot be bound the wrapper stays
/// whole: a split entry would read undeclared names.
fn detect_unwrapped_candidate(
    module: &Module,
    unwrapped: &wrappers::UnwrapCandidate<'_>,
    cm: Lrc<SourceMap>,
    source: &str,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    let candidate = &unwrapped.module;
    if !esbuild::has_bundle_helpers(candidate) || !unwrapped.reads_lost_params() {
        return detect_bundle_candidate(candidate, cm, source, false, positions);
    }
    if let Some(result) =
        detect_bundle_candidate_before_esbuild(candidate, cm.clone(), source, false, positions)
    {
        return Some(result);
    }
    let lifted = amd::lifted_factory_module(module)?;
    esbuild::detect_from_module_with_source(&lifted, Some(source), cm, positions)
        .map(DetectedBundle::from_result)
}

fn resolve_chunk_enumeration_module(module: &mut Module) -> Mark {
    let unresolved_mark = Mark::new();
    let top_level_mark = Mark::new();
    module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
    unresolved_mark
}

fn detect_bundle_candidate(
    module: &Module,
    cm: Lrc<SourceMap>,
    source: &str,
    allow_runtime_entry: bool,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    if let Some(result) = detect_bundle_candidate_before_esbuild(
        module,
        cm.clone(),
        source,
        allow_runtime_entry,
        positions,
    ) {
        return Some(result);
    }

    let result = {
        let span = tracing::info_span!("detect_esbuild");
        let _enter = span.enter();
        esbuild::detect_from_module_with_source(module, Some(source), cm.clone(), positions)
    };
    if result.is_some() {
        return result.map(DetectedBundle::from_result);
    }

    let span = tracing::info_span!("detect_metro");
    let _enter = span.enter();
    metro::detect_from_module_prepared(module, cm)
}

fn detect_owned_bun_candidate(
    candidate: Module,
    cm: Lrc<SourceMap>,
    source: &str,
    positions: SourcePositions,
) -> Result<DetectedBundle, Module> {
    if let Some(result) =
        detect_bundle_candidate_before_esbuild(&candidate, cm.clone(), source, false, positions)
    {
        return Ok(result);
    }

    let candidate = match esbuild::detect_from_owned_factory_module_with_source(
        candidate,
        Some(source),
        cm.clone(),
        positions,
    ) {
        Ok(result) => return Ok(DetectedBundle::from_result(result)),
        Err(candidate) => candidate,
    };

    let result = {
        let span = tracing::info_span!("detect_esbuild");
        let _enter = span.enter();
        esbuild::detect_from_module_with_source(&candidate, Some(source), cm.clone(), positions)
    };
    if let Some(result) = result {
        return Ok(DetectedBundle::from_result(result));
    }

    let result = {
        let span = tracing::info_span!("detect_metro");
        let _enter = span.enter();
        metro::detect_from_module_prepared(&candidate, cm)
    };
    result.ok_or(candidate)
}

fn detect_bundle_candidate_before_esbuild(
    module: &Module,
    cm: Lrc<SourceMap>,
    source: &str,
    allow_runtime_entry: bool,
    positions: SourcePositions,
) -> Option<DetectedBundle> {
    let result = {
        let span = tracing::info_span!("detect_webpack5");
        let _enter = span.enter();
        webpack5::detect_from_module_prepared(module, cm.clone(), positions)
    };
    if result.is_some() {
        return result;
    }

    if allow_runtime_entry {
        let result = {
            let span = tracing::info_span!("detect_webpack5_runtime_entry");
            let _enter = span.enter();
            webpack5::detect_runtime_entry_from_module(module, source)
        };
        if result.is_some() {
            return result.map(DetectedBundle::from_result);
        }
    }

    let result = {
        let span = tracing::info_span!("detect_webpack4");
        let _enter = span.enter();
        webpack4::detect_from_module(module, cm.clone(), positions)
    };
    if result.is_some() {
        return result;
    }

    let result = {
        let span = tracing::info_span!("detect_webpack5_chunk");
        let _enter = span.enter();
        webpack5::detect_chunk_from_module_prepared(module, cm.clone())
    };
    if result.is_some() {
        return result;
    }

    let result = {
        let span = tracing::info_span!("detect_turbopack");
        let _enter = span.enter();
        turbopack::detect_from_module_prepared(module, cm.clone())
    };
    if result.is_some() {
        return result;
    }

    let result = {
        let span = tracing::info_span!("detect_browserify");
        let _enter = span.enter();
        browserify::detect_from_module_prepared(module, cm.clone())
    };
    if result.is_some() {
        return result;
    }

    let result = {
        let span = tracing::info_span!("detect_closure_module_manager");
        let _enter = span.enter();
        closure_module_manager::detect_from_module(module, cm.clone(), source)
    };
    if result.is_some() {
        return result.map(DetectedBundle::from_result);
    }

    let result = {
        let span = tracing::info_span!("detect_systemjs");
        let _enter = span.enter();
        systemjs::detect_from_module(module, cm.clone(), positions)
    };
    if result.is_some() {
        return result.map(DetectedBundle::from_result);
    }

    None
}

pub(crate) fn parse_es_module(
    source: &str,
    filename: &str,
    cm: Lrc<SourceMap>,
) -> anyhow::Result<Module> {
    parse_es_module_with_recovery(source, filename, cm).map(|(module, _)| module)
}

/// Inspect one JavaScript input for statically enumerable chunk references.
///
/// This performs parsing and structural bundle detection, but does not
/// materialize extracted modules or run the decompiler pipeline. It is the
/// internal engine for `wakaru debug enumerate-chunks`.
pub fn enumerate_chunks(source: &str, filename: &str) -> anyhow::Result<ChunkEnumerationReport> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let cm: Lrc<SourceMap> = Default::default();
        let (mut module, _) = parse_es_module_with_recovery(source, filename, cm.clone())?;
        let relative_imports = chunk_enumeration::collect_relative_import_specifiers(&module);
        let mut detected =
            detect_parsed_source(&mut module, cm, source, true, SourcePositions::Discard);
        let detected_format = detected.as_ref().map(|detected| detected.result.format);
        let webpack = detected
            .as_mut()
            .and_then(|detected| detected.chunk_enumeration.take());
        Ok(ChunkEnumerationReport {
            detected_format,
            enumeration: chunk_enumeration::merge(webpack, relative_imports),
        })
    })
}

/// Parse a source and run chunk-enumeration extraction as the given detected
/// format, bypassing bundle detection. Integration-test support only —
/// debug-command callers should use [`enumerate_chunks`] so detection remains
/// part of the exercised path.
pub fn extract_chunk_enumeration_from_source(
    source: &str,
    format: BundleFormat,
) -> Option<chunk_enumeration::ChunkEnumeration> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let cm: Lrc<SourceMap> = Default::default();
        let (mut module, _) = parse_es_module_with_recovery(source, "test.js", cm).ok()?;
        let unresolved_mark = resolve_chunk_enumeration_module(&mut module);
        chunk_enumeration::extract_chunk_enumeration(&module, format, unresolved_mark)
    })
}

fn parse_es_module_with_recovery(
    source: &str,
    filename: &str,
    cm: Lrc<SourceMap>,
) -> anyhow::Result<(Module, Vec<RecoverableParseError>)> {
    let fm = cm.new_source_file(
        FileName::Custom(filename.to_string()).into(),
        source.to_string(),
    );
    let lexer = Lexer::new(
        Syntax::Es(EsSyntax {
            jsx: true,
            ..Default::default()
        }),
        Default::default(),
        StringInput::from(&*fm),
        None,
    );
    let mut parser = Parser::new_from(lexer);
    let parsed = match panic::catch_unwind(AssertUnwindSafe(|| parser.parse_module())) {
        Ok(result) => result,
        Err(_) => return Err(anyhow::anyhow!("SWC parser panicked on {filename}")),
    };
    let parser_errors: Vec<RecoverableParseError> = parser
        .take_errors()
        .into_iter()
        .map(|error| {
            let loc = cm.lookup_char_pos(error.span().lo());
            RecoverableParseError {
                line: loc.line,
                column: loc.col_display + 1,
                message: format!("{:?}", error.kind()),
            }
        })
        .collect();

    match (parsed, parser_errors.is_empty()) {
        (Ok(mut module), _) => {
            crate::utils::paren::unwrap_parenthesized_function_args(&mut module);
            crate::utils::plain_template::quote_plain_templates(&mut module);
            Ok((module, parser_errors))
        }
        (Err(error), true) => Err(anyhow::anyhow!("failed to parse {filename}: {error:?}")),
        (Err(error), false) => Err(anyhow::anyhow!(
            "failed to parse {filename}: {error:?}; {}",
            parser_errors
                .iter()
                .map(|error| format!(
                    "{}:{}:{}: {}",
                    filename, error.line, error.column, error.message
                ))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

pub(crate) fn module_item_declared_names(item: &ModuleItem) -> Vec<Atom> {
    module_item_declared_binding_ids(item)
        .into_iter()
        .map(|(sym, _)| sym)
        .collect()
}

pub(crate) fn module_item_declared_binding_ids(item: &ModuleItem) -> Vec<BindingId> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(decl)) => decl_declared_names(decl),
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => decl_declared_names(&export.decl),
        _ => vec![],
    }
}

fn decl_declared_names(decl: &Decl) -> Vec<BindingId> {
    match decl {
        Decl::Fn(f) => vec![(f.ident.sym.clone(), f.ident.ctxt)],
        Decl::Class(c) => vec![(c.ident.sym.clone(), c.ident.ctxt)],
        Decl::Var(var) => var_declared_names(var),
        _ => vec![],
    }
}

fn var_declared_names(var: &VarDecl) -> Vec<BindingId> {
    use swc_core::ecma::ast::Id;
    use swc_core::ecma::utils::find_pat_ids;

    let mut ids = Vec::new();
    for decl in &var.decls {
        let pat_ids: Vec<Id> = find_pat_ids(&decl.name);
        ids.extend(pat_ids);
    }
    ids
}

pub fn unpack_webpack4(source: &str) -> Option<UnpackResult> {
    webpack4::detect_and_extract(source)
}

pub fn unpack_webpack4_raw(source: &str) -> Option<UnpackResult> {
    webpack4::detect_and_extract_raw(source)
}

fn is_use_strict(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Expr(swc_core::ecma::ast::ExprStmt { expr, .. })
            if matches!(&**expr, Expr::Lit(swc_core::ecma::ast::Lit::Str(value)) if value.value == *"use strict")
    )
}

/// Whether the directive prologue of `stmts` has `"use strict"`.
pub(super) fn has_use_strict_directive(stmts: &[Stmt]) -> bool {
    stmts
        .iter()
        .take_while(|stmt| {
            matches!(stmt, Stmt::Expr(swc_core::ecma::ast::ExprStmt { expr, .. })
                if matches!(&**expr, Expr::Lit(swc_core::ecma::ast::Lit::Str(_))))
        })
        .any(is_use_strict)
}

/// How many directives `body` starts with. A directive counts only at the start
/// of the body, so a declaration added to an extracted module goes after them.
pub(super) fn directive_prologue_len(body: &[ModuleItem]) -> usize {
    body.iter()
        .take_while(|item| {
            matches!(item, ModuleItem::Stmt(Stmt::Expr(statement))
                if matches!(&*statement.expr, Expr::Lit(swc_core::ecma::ast::Lit::Str(_))))
        })
        .count()
}

/// Whether code at the top level of `body` (a module, or the statements of
/// a function body an unpacker treats as one) is strict: `body` has an import
/// or export declaration, or a `"use strict"` prologue. An ES module input
/// with neither reads as a script and counts as sloppy.
pub(super) fn module_runs_strict(body: &[ModuleItem]) -> bool {
    if body
        .iter()
        .any(|item| matches!(item, ModuleItem::ModuleDecl(_)))
    {
        return true;
    }
    let prologue: Vec<Stmt> = body
        .iter()
        .map_while(|item| match item {
            ModuleItem::Stmt(stmt @ Stmt::Expr(swc_core::ecma::ast::ExprStmt { expr, .. }))
                if matches!(&**expr, Expr::Lit(swc_core::ecma::ast::Lit::Str(_))) =>
            {
                Some(stmt.clone())
            }
            _ => None,
        })
        .collect();
    has_use_strict_directive(&prologue)
}

/// A `"use strict"` directive.
pub(super) fn use_strict_directive() -> Stmt {
    Stmt::Expr(swc_core::ecma::ast::ExprStmt {
        span: swc_core::common::DUMMY_SP,
        expr: Box::new(Expr::Lit(swc_core::ecma::ast::Lit::Str(
            swc_core::ecma::ast::Str {
                span: swc_core::common::DUMMY_SP,
                value: "use strict".into(),
                raw: None,
            },
        ))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(generated_offset: u32, source_offset: u32) -> GeneratedSourceMapPoint {
        GeneratedSourceMapPoint {
            generated_offset,
            source_offset,
        }
    }

    #[test]
    fn printed_input_offsets_map_only_exact_points() {
        let points = [point(0, 40), point(6, 52)];
        let offsets = InputOffsets::Printed(&points);
        assert_eq!(offsets.input_offset(6), Some(52));
        assert_eq!(offsets.input_offset(3), None);
        assert_eq!(InputOffsets::Verbatim(40).input_offset(3), Some(43));
    }

    #[test]
    fn composing_input_offsets_drops_points_without_an_input_target() {
        let parent = [point(0, 100), point(10, 150)];
        let child = [point(0, 10), point(4, 5), point(9, 0)];
        assert_eq!(
            InputOffsets::Printed(&parent).compose(&child),
            vec![point(0, 150), point(9, 100)]
        );
        assert_eq!(
            InputOffsets::Verbatim(7).compose(&child),
            vec![point(0, 17), point(4, 12), point(9, 7)]
        );
    }

    #[test]
    fn appending_mapped_code_shifts_points_past_the_prefix() {
        let mut code = MappedCode::default();
        code.push_str("glue;\n");
        code.push_mapped(MappedCode {
            code: "a();".to_string(),
            points: vec![point(0, 30)],
        });
        assert_eq!(code.code, "glue;\na();");
        assert_eq!(code.points, vec![point(6, 30)]);
    }

    #[test]
    fn emitting_records_input_points_only_on_request() {
        GLOBALS.set(&Default::default(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let source = "var  answer =  42;";
            let module = parse_es_module(source, "input.js", cm.clone()).expect("parse");
            let cfg = || Config::default().with_minify(false);
            let discarded =
                emit_module_with_positions(&module, cm.clone(), cfg(), SourcePositions::Discard)
                    .expect("emit");
            assert!(discarded.points.is_empty());
            let recorded = emit_module_with_positions(&module, cm, cfg(), SourcePositions::Record)
                .expect("emit");
            assert_eq!(recorded.code, discarded.code);
            let answer = recorded.code.find("answer").unwrap() as u32;
            let offsets = InputOffsets::Printed(&recorded.points);
            assert_eq!(
                offsets.input_offset(answer),
                Some(source.find("answer").unwrap() as u32)
            );
        });
    }

    #[test]
    fn resolve_prepared_module_rederives_every_context() {
        use swc_core::ecma::ast::Ident;

        GLOBALS.set(&Globals::new(), || {
            let cm: Lrc<SourceMap> = Default::default();
            let mut module = parse_es_module(
                "var a = 1; function f() { let b = a; return b + c; }",
                "fixture.js",
                cm,
            )
            .expect("fixture should parse");

            // Simulate detector surgery: one binding carries a stray mark, the
            // rest of the module was never resolved.
            struct Stamp(SyntaxContext);
            impl VisitMut for Stamp {
                fn visit_mut_ident(&mut self, ident: &mut Ident) {
                    if ident.sym == "a" {
                        ident.ctxt = self.0;
                    }
                }
            }
            let stray = SyntaxContext::empty().apply_mark(Mark::new());
            module.visit_mut_with(&mut Stamp(stray));

            let unresolved_mark = resolve_prepared_module(&mut module);

            #[derive(Default)]
            struct Idents(Vec<Ident>);
            impl Visit for Idents {
                fn visit_ident(&mut self, ident: &Ident) {
                    self.0.push(ident.clone());
                }
            }
            let mut idents = Idents::default();
            module.visit_with(&mut idents);
            let ctxts = |name: &str| -> Vec<SyntaxContext> {
                idents
                    .0
                    .iter()
                    .filter(|ident| ident.sym == name)
                    .map(|ident| ident.ctxt)
                    .collect()
            };

            let a = ctxts("a");
            assert_eq!(a.len(), 2, "declaration and reference");
            assert_eq!(a[0], a[1], "binding and reference share one context");
            assert_ne!(a[0], SyntaxContext::empty());
            assert_ne!(a[0], stray, "the stray context was replaced");
            let b = ctxts("b");
            assert_eq!(b[0], b[1]);
            assert_ne!(b[0], a[0], "inner scope gets its own context");
            let c = ctxts("c");
            assert_eq!(
                c[0].outer(),
                unresolved_mark,
                "free reference is unresolved"
            );
        });
    }

    #[test]
    fn runtime_local_name_uses_delimited_suffix() {
        let mut used_names = crate::collections::HashSet::from_iter([Atom::from("_value")]);

        assert_eq!(
            fresh_runtime_local_name(&Atom::from("value"), &mut used_names),
            "_value_2"
        );
    }

    #[test]
    fn sanitize_relative_path_drops_only_path_components() {
        assert_eq!(
            sanitize_relative_path("....//node_modules/@wakaru/cli/bin/wakaru", "module.js"),
            "..._/node_modules/@wakaru/cli/bin/wakaru"
        );
        assert_eq!(
            sanitize_relative_path(".\\..\\node_modules\\debug\\src\\index", "module.js"),
            "node_modules/debug/src/index"
        );
        assert_eq!(
            sanitize_relative_path("./src/../utils/./helper.js", "module.js"),
            "src/utils/helper.js"
        );
    }

    #[test]
    fn sanitize_relative_path_makes_components_writable_on_windows() {
        assert_eq!(
            sanitize_relative_path(
                r#"import("../messages/**/*.json") in src/i18n.js"#,
                "module.js"
            ),
            "import(_._/messages/__/_.json_) in src/i18n.js"
        );
        assert_eq!(
            sanitize_relative_path("a<b>c|d?e:f\u{1}g.js", "module.js"),
            "a_b_c_d_e_f_g.js"
        );
        assert_eq!(
            sanitize_relative_path("dir./name .js/file ", "module.js"),
            "dir_/name .js/file_"
        );
        assert_eq!(
            sanitize_relative_path("con/Aux.js/nul.tar.gz/com1.txt/LPT9", "module.js"),
            "_con/_Aux.js/_nul.tar.gz/_com1.txt/_LPT9"
        );
        assert_eq!(
            sanitize_relative_path("console.js/com0.js/com10.js/lpt.js", "module.js"),
            "console.js/com0.js/com10.js/lpt.js"
        );
    }

    #[test]
    fn sanitize_relative_path_uses_fallback_for_empty_or_traversal_only_paths() {
        assert_eq!(sanitize_relative_path("", "module.js"), "module.js");
        assert_eq!(sanitize_relative_path("./", "module.js"), "module.js");
        assert_eq!(sanitize_relative_path("../../..", "module.js"), "module.js");
        assert_eq!(sanitize_relative_path("..\\..\\", "module.js"), "module.js");
    }

    #[test]
    fn sanitize_relative_path_drops_a_leading_drive() {
        assert_eq!(
            sanitize_relative_path("C:\\src\\a.js", "module.js"),
            "src/a.js"
        );
        assert_eq!(
            sanitize_relative_path("c:/src/a.js", "module.js"),
            "src/a.js"
        );
        assert_eq!(sanitize_relative_path("C:a.js", "module.js"), "a.js");
        assert_eq!(sanitize_relative_path("C:", "module.js"), "module.js");
        // Only a leading drive is a prefix; a later colon, or one after a
        // longer scheme, is replaced like any character Windows rejects.
        assert_eq!(sanitize_relative_path("src/C:", "module.js"), "src/C_");
        assert_eq!(sanitize_relative_path("ab:c.js", "module.js"), "ab_c.js");
    }

    #[test]
    fn source_fallback_rejects_empty_and_dummy_statement_ranges() {
        assert!(source_fallback_for_stmts(&SourceMap::default(), &[]).is_empty());
        let statements = [Stmt::Empty(swc_core::ecma::ast::EmptyStmt {
            span: Default::default(),
        })];
        assert!(source_fallback_for_stmts(&SourceMap::default(), &statements).is_empty());
    }

    #[test]
    fn try_unpack_bundle_distinguishes_parse_errors_from_non_bundles() {
        let err = match try_unpack_bundle("const = ;") {
            Ok(_) => panic!("invalid source should fail to parse"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("bundle.js"),
            "error should include parser filename: {err}"
        );

        let result = try_unpack_bundle("const value = 1;").expect("valid source should parse");
        assert!(
            result.is_none(),
            "valid non-bundle source should return None"
        );
    }

    #[test]
    fn try_unpack_bundle_rejects_recoverably_parsed_sloppy_bundle() {
        let source = r#"
(function(modules) {
    var cache = {};
    function require(id) {
        if (cache[id]) return cache[id].exports;
        var module = cache[id] = { exports: {} };
        modules[id].call(module.exports, module, module.exports, require);
        return module.exports;
    }
    return require(0);
})([
    function(module) {
        with ({ value: 42 }) {
            module.exports = value;
        }
    }
]);
"#;

        let result = try_unpack_bundle(source).expect("the recoverable parse should not be fatal");
        assert!(
            result.is_none(),
            "module-goal recovery must not authorize webpack extraction"
        );
    }

    #[test]
    fn try_unpack_bundle_rejects_parenthesized_delete_identifier() {
        let source = r#"
(function(modules) {
    function require(id) {
        var module = { exports: {} };
        modules[id](module, module.exports, require);
        return module.exports;
    }
    return require(0);
})([
    function(module) {
        var temporary = 1;
        delete (temporary);
        module.exports = temporary;
    }
]);
"#;

        let result = try_unpack_bundle(source).expect("the source should parse");
        assert!(
            result.is_none(),
            "sloppy-only delete syntax must not authorize webpack extraction"
        );
    }
}
