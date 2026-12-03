//! Reads of `module.exports` in a module whose value is one assigned
//! expression.
//!
//! `module.exports = v` becomes `export default v`, and an ES module has no
//! `module`: a read of `module.exports` left in the module throws, and a
//! later `UnEsm` run takes the residual `module.exports.name` for export
//! storage, which declares an empty `name`. The pass binds the value once
//! and reads the binding instead:
//!
//! ```text
//! module.exports = { alpha(n) {…}, beta(n) { return module.exports.alpha(n); } };
//! // becomes
//! var _default = { alpha(n) {…}, beta(n) { return _default.alpha(n); } };
//! module.exports = _default;
//! ```
//!
//! and the ordinary classification turns the assignment into
//! `export default _default`. That binding holds `v` from the assignment on,
//! as `module.exports` did, so only a read that cannot run earlier is
//! rewritten: one in a function or accessor that is a property value of the
//! object literal `v` (nothing can call it while the literal is built), one
//! in the body or parameters of a function or arrow `v`, or of a method or
//! the constructor of a class `v` (they run only when called), or
//! one in a top-level statement after the assignment and outside a function
//! declaration, which hoisting may call first. Before the assignment,
//! CommonJS reads the original `exports` object and ESM would read an
//! uninitialized binding, so one such read leaves the module as it is.
//!
//! A top-level statement after the assignment may add a name to the value,
//! `module.exports.name = e` (`name` neither `default` nor `__esModule`).
//! The pass binds the value for such a write even without a read, and keeps
//! the write as written: with the value bound, the statement path exports
//! `name` and writes it on the binding too
//! (`export const name = _default.name = e`), so the default carries the
//! name as `module.exports` did. In a module with no `__esModule` mark,
//! `module.exports.default = e` there is a plain property of the value too,
//! not the default export: the pass writes it on the binding
//! (`_default.default = e`), which the statement path keeps as written.
//!
//! The pass also leaves the module alone when anything else may change what
//! `module.exports` holds or which properties it has: a second assignment,
//! another write, update, or `delete` through `module.exports`,
//! `module.exports` passed as a call argument
//! (`Object.defineProperty(module.exports, …)`), a use of `module` other
//! than a static member, or a direct `eval`. A call of `module.exports`
//! itself keeps it too, since `module` is its receiver. The
//! statement-level rewrites own the written shapes.

use swc_core::ecma::ast::{Class, ClassMember, FnDecl, NewExpr};

use super::*;

/// Rewrites the reads of `module.exports` as described in the module docs.
///
/// `default_writes`: the module carries no `__esModule` mark, so a later
/// `module.exports.default = e` writes a plain property of the value.
pub(super) fn bind_default_self_reads(
    module: &mut Module,
    unresolved_mark: Mark,
    default_writes: bool,
) {
    let Some(index) = default_assignment_index(module, unresolved_mark) else {
        return;
    };
    let mut direct_eval = DirectEvalPresence::default();
    module.visit_with(&mut direct_eval);
    if direct_eval.found {
        return;
    }
    let mut reads = SelfReads {
        unresolved_mark,
        assignment: index,
        item: 0,
        in_value_function: false,
        function_decls: 0,
        reads: 0,
        added_names: 0,
        default_writes,
        rejected: false,
    };
    reads.visit_module(module);
    if reads.rejected || reads.reads + reads.added_names == 0 {
        return;
    }

    let mut used_names = collect_all_identifier_names(module);
    let binding = fresh_binding_ident(
        fresh_prefixed_name(&Atom::from("default"), &mut used_names),
        DUMMY_SP,
    );
    let mut rewriter = SelfReadRewriter {
        unresolved_mark,
        binding: &binding,
    };
    for (item_index, item) in module.body.iter_mut().enumerate() {
        if item_index == index {
            let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
                unreachable!("the assignment index names an expression statement");
            };
            let Expr::Assign(assign) = statement.expr.as_mut() else {
                unreachable!("the assignment index names an assignment");
            };
            assign.right.visit_mut_with(&mut rewriter);
        } else if item_index > index
            && property_write(item, unresolved_mark, default_writes) == Some(PropertyWrite::Default)
        {
            // A plain property of the value: written on the binding.
            item.visit_mut_with(&mut rewriter);
        } else if item_index > index
            && property_write(item, unresolved_mark, default_writes) == Some(PropertyWrite::Added)
        {
            // The write keeps its `module.exports` target for the
            // statement path.
            let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
                unreachable!("an added-name write is an expression statement");
            };
            let Expr::Assign(assign) = statement.expr.as_mut() else {
                unreachable!("an added-name write is an assignment");
            };
            assign.right.visit_mut_with(&mut rewriter);
        } else {
            item.visit_mut_with(&mut rewriter);
        }
    }

    let ModuleItem::Stmt(Stmt::Expr(statement)) = module.body.remove(index) else {
        unreachable!("the assignment index names an expression statement");
    };
    let Expr::Assign(mut assign) = *statement.expr else {
        unreachable!("the assignment index names an assignment");
    };
    let value = std::mem::replace(&mut assign.right, Box::new(Expr::Ident(binding.clone())));
    let capture = ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
        span: statement.span,
        ctxt: Default::default(),
        kind: VarDeclKind::Var,
        declare: false,
        decls: vec![VarDeclarator {
            span: statement.span,
            name: Pat::Ident(BindingIdent {
                id: binding,
                type_ann: None,
            }),
            init: Some(value),
            definite: false,
        }],
    }))));
    let export = ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span: statement.span,
        expr: Box::new(Expr::Assign(assign)),
    }));
    module.body.splice(index..index, [capture, export]);
}

/// The index of the module's one top-level `module.exports = v` statement,
/// when `v` is no identifier (the stable-default recovery reads those) and
/// is not rooted at a `require` call (a re-export or an import of it).
fn default_assignment_index(module: &Module, unresolved_mark: Mark) -> Option<usize> {
    let mut found = None;
    for (index, item) in module.body.iter().enumerate() {
        let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
            continue;
        };
        let Expr::Assign(assign) = statement.expr.as_ref() else {
            continue;
        };
        if assign.op != AssignOp::Assign
            || !matches!(&assign.left, AssignTarget::Simple(SimpleAssignTarget::Member(target))
                if is_module_exports_member(target, unresolved_mark))
        {
            continue;
        }
        if found.replace(index).is_some() {
            return None;
        }
    }
    let index = found?;
    let ModuleItem::Stmt(Stmt::Expr(statement)) = &module.body[index] else {
        return None;
    };
    let Expr::Assign(assign) = statement.expr.as_ref() else {
        return None;
    };
    let value = strip_parens(&assign.right);
    if matches!(value, Expr::Ident(_))
        || crate::interface_plan::is_rooted_at_require(value, unresolved_mark)
        || is_rooted_at_commonjs_exports(value, unresolved_mark)
    {
        return None;
    }
    Some(index)
}

/// A top-level `module.exports.name = e;` the pass accepts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PropertyWrite {
    /// Adds `name`, static and neither `default` nor `__esModule`, which
    /// the statement path also exports by name.
    Added,
    /// `module.exports.default = e` in a module with no `__esModule` mark:
    /// a plain property of the value, written on the binding.
    Default,
}

fn property_write(
    item: &ModuleItem,
    unresolved_mark: Mark,
    default_writes: bool,
) -> Option<PropertyWrite> {
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return None;
    };
    let Expr::Assign(assign) = statement.expr.as_ref() else {
        return None;
    };
    if assign.op != AssignOp::Assign {
        return None;
    }
    let AssignTarget::Simple(SimpleAssignTarget::Member(target)) = &assign.left else {
        return None;
    };
    if !matches!(target.obj.as_ref(), Expr::Member(object)
        if is_module_exports_member(object, unresolved_mark))
    {
        return None;
    }
    let MemberProp::Ident(name) = &target.prop else {
        return None;
    };
    match name.sym.as_ref() {
        "__esModule" => None,
        "default" => default_writes.then_some(PropertyWrite::Default),
        _ => Some(PropertyWrite::Added),
    }
}

/// `exports`, `module.exports`, or a member chain on either: a mirror of
/// another export, not a value of its own.
fn is_rooted_at_commonjs_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    if is_cjs_export_object_expr(expr, unresolved_mark) {
        return true;
    }
    match strip_parens(expr) {
        Expr::Member(member) => is_rooted_at_commonjs_exports(&member.obj, unresolved_mark),
        _ => false,
    }
}

/// `module.exports`, or a member chain on it.
fn is_rooted_at_module_exports(expr: &Expr, unresolved_mark: Mark) -> bool {
    match strip_parens(expr) {
        Expr::Member(member) => {
            is_module_exports_member(member, unresolved_mark)
                || is_rooted_at_module_exports(&member.obj, unresolved_mark)
        }
        _ => false,
    }
}

/// Counts the reads of `module.exports` and rejects the module when one may
/// run before the assignment or when anything else uses `module`.
struct SelfReads {
    unresolved_mark: Mark,
    /// The index of the `module.exports = v` statement.
    assignment: usize,
    /// The index of the top-level item being visited.
    item: usize,
    /// Inside a function that is a property value of `v`.
    in_value_function: bool,
    /// Function declarations around the visited node.
    function_decls: usize,
    reads: usize,
    /// Top-level statements after the assignment that write a name of the
    /// value ([`property_write`]).
    added_names: usize,
    /// Whether a `module.exports.default = e` is such a write.
    default_writes: bool,
    rejected: bool,
}

impl SelfReads {
    fn visit_value(&mut self, value: &Expr) {
        let object = match strip_parens(value) {
            Expr::Object(object) => object,
            // The value's own body runs only when it is called, after the
            // assignment.
            Expr::Fn(function) => {
                self.visit_function_body(&function.function);
                return;
            }
            Expr::Arrow(arrow) => {
                self.in_value_function(|reads| arrow.visit_with(reads));
                return;
            }
            Expr::Class(class) => {
                self.visit_class_value(&class.class);
                return;
            }
            _ => {
                value.visit_with(self);
                return;
            }
        };
        for prop in &object.props {
            let PropOrSpread::Prop(prop) = prop else {
                prop.visit_with(self);
                continue;
            };
            let Some((key, function)) = value_function(prop) else {
                prop.visit_with(self);
                continue;
            };
            key.visit_with(self);
            let outer = std::mem::replace(&mut self.in_value_function, true);
            match function {
                ValueFunction::Function(function) => function.visit_with(self),
                ValueFunction::Arrow(arrow) => arrow.visit_with(self),
            }
            self.in_value_function = outer;
        }
    }

    fn in_value_function(&mut self, visit: impl FnOnce(&mut Self)) {
        let outer = std::mem::replace(&mut self.in_value_function, true);
        visit(self);
        self.in_value_function = outer;
    }

    /// A function's parameters and body run when it is called; its
    /// decorators run where it is defined.
    fn visit_function_body(&mut self, function: &Function) {
        function.decorators.visit_with(self);
        self.in_value_function(|reads| {
            function.params.visit_with(reads);
            function.body.visit_with(reads);
        });
    }

    /// A class value: its methods and constructor run when they are called,
    /// after the assignment. Everything else (the heritage, decorators,
    /// computed keys, fields, static blocks) may run while the class is
    /// defined, before it.
    fn visit_class_value(&mut self, class: &Class) {
        class.decorators.visit_with(self);
        class.super_class.visit_with(self);
        for member in &class.body {
            match member {
                ClassMember::Method(method) => {
                    method.key.visit_with(self);
                    self.visit_function_body(&method.function);
                }
                ClassMember::PrivateMethod(method) => {
                    self.visit_function_body(&method.function);
                }
                ClassMember::Constructor(constructor) => {
                    constructor.key.visit_with(self);
                    self.in_value_function(|reads| {
                        constructor.params.visit_with(reads);
                        constructor.body.visit_with(reads);
                    });
                }
                member => member.visit_with(self),
            }
        }
    }

    fn read(&mut self) {
        let runs_after =
            self.in_value_function || (self.item > self.assignment && self.function_decls == 0);
        if runs_after {
            self.reads += 1;
        } else {
            self.rejected = true;
        }
    }

    /// A callee may write the object it is passed
    /// (`Object.defineProperty(module.exports, …)`).
    fn reject_passed_value(&mut self, args: &[ExprOrSpread]) {
        if args
            .iter()
            .any(|arg| is_module_exports_expr(strip_parens(&arg.expr), self.unresolved_mark))
        {
            self.rejected = true;
        }
    }

    /// A call target: `module.exports(…)` supplies `module` as its
    /// receiver.
    fn visit_call_target(&mut self, target: &Expr) {
        if is_module_exports_expr(strip_parens(target), self.unresolved_mark) {
            self.rejected = true;
            return;
        }
        target.visit_with(self);
    }
}

enum ValueFunction<'a> {
    Function(&'a Function),
    Arrow(&'a ArrowExpr),
}

/// The key and the function of a property whose value is a function: a
/// method, an accessor, or a function or arrow literal.
fn value_function(prop: &Prop) -> Option<(&PropName, ValueFunction<'_>)> {
    match prop {
        Prop::Method(method) => Some((&method.key, ValueFunction::Function(&method.function))),
        Prop::Getter(getter) => Some((&getter.key, ValueFunction::Function(&getter.function))),
        Prop::Setter(setter) => Some((&setter.key, ValueFunction::Function(&setter.function))),
        Prop::KeyValue(prop) => match strip_parens(&prop.value) {
            Expr::Fn(function) => Some((&prop.key, ValueFunction::Function(&function.function))),
            Expr::Arrow(arrow) => Some((&prop.key, ValueFunction::Arrow(arrow))),
            _ => None,
        },
        _ => None,
    }
}

impl Visit for SelfReads {
    fn visit_module(&mut self, module: &Module) {
        for (index, item) in module.body.iter().enumerate() {
            self.item = index;
            if index == self.assignment {
                let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
                    unreachable!("the assignment index names an expression statement");
                };
                let Expr::Assign(assign) = statement.expr.as_ref() else {
                    unreachable!("the assignment index names an assignment");
                };
                self.visit_value(&assign.right);
            } else if index > self.assignment
                && property_write(item, self.unresolved_mark, self.default_writes).is_some()
            {
                let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
                    unreachable!("a property write is an expression statement");
                };
                let Expr::Assign(assign) = statement.expr.as_ref() else {
                    unreachable!("a property write is an assignment");
                };
                self.added_names += 1;
                assign.right.visit_with(self);
            } else {
                item.visit_with(self);
            }
        }
    }

    fn visit_fn_decl(&mut self, function: &FnDecl) {
        self.function_decls += 1;
        function.visit_children_with(self);
        self.function_decls -= 1;
    }

    fn visit_member_expr(&mut self, member: &MemberExpr) {
        if is_module_exports_member(member, self.unresolved_mark) {
            self.read();
            return;
        }
        if let Expr::Ident(object) = member.obj.as_ref() {
            if is_unresolved_ident(object, "module", self.unresolved_mark) {
                // `module.id`, `module.hot`: no other way to the value.
                if !matches!(member.prop, MemberProp::Ident(_)) {
                    self.rejected = true;
                }
                return;
            }
        }
        member.visit_children_with(self);
    }

    fn visit_ident(&mut self, ident: &Ident) {
        // A `module` that is no member object may reach `module.exports`.
        if is_unresolved_ident(ident, "module", self.unresolved_mark) {
            self.rejected = true;
        }
    }

    fn visit_unary_expr(&mut self, unary: &UnaryExpr) {
        if unary.op == UnaryOp::TypeOf
            && matches!(strip_parens(&unary.arg), Expr::Ident(ident)
                if is_unresolved_ident(ident, "module", self.unresolved_mark))
        {
            return;
        }
        if unary.op == UnaryOp::Delete
            && is_rooted_at_module_exports(&unary.arg, self.unresolved_mark)
        {
            self.rejected = true;
        }
        unary.visit_children_with(self);
    }

    fn visit_simple_assign_target(&mut self, target: &SimpleAssignTarget) {
        if let SimpleAssignTarget::Member(member) = target {
            if is_module_exports_member(member, self.unresolved_mark)
                || is_rooted_at_module_exports(&member.obj, self.unresolved_mark)
            {
                self.rejected = true;
            }
        }
        target.visit_children_with(self);
    }

    fn visit_pat(&mut self, pattern: &Pat) {
        if let Pat::Expr(expr) = pattern {
            if is_rooted_at_module_exports(expr, self.unresolved_mark) {
                self.rejected = true;
            }
        }
        pattern.visit_children_with(self);
    }

    fn visit_update_expr(&mut self, update: &swc_core::ecma::ast::UpdateExpr) {
        if is_rooted_at_module_exports(&update.arg, self.unresolved_mark) {
            self.rejected = true;
        }
        update.visit_children_with(self);
    }

    fn visit_callee(&mut self, callee: &Callee) {
        match callee {
            Callee::Expr(expr) => self.visit_call_target(expr),
            _ => callee.visit_children_with(self),
        }
    }

    fn visit_opt_call(&mut self, call: &OptCall) {
        self.visit_call_target(&call.callee);
        call.args.visit_with(self);
    }

    fn visit_tagged_tpl(&mut self, tagged: &TaggedTpl) {
        self.visit_call_target(&tagged.tag);
        tagged.tpl.visit_with(self);
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        self.reject_passed_value(&call.args);
        call.visit_children_with(self);
    }

    fn visit_new_expr(&mut self, new: &NewExpr) {
        if let Some(args) = &new.args {
            self.reject_passed_value(args);
        }
        new.visit_children_with(self);
    }
}

struct SelfReadRewriter<'a> {
    unresolved_mark: Mark,
    binding: &'a Ident,
}

impl VisitMut for SelfReadRewriter<'_> {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if let Expr::Member(member) = expr {
            if is_module_exports_member(member, self.unresolved_mark) {
                let mut binding = self.binding.clone();
                binding.span = member.span;
                *expr = Expr::Ident(binding);
                return;
            }
        }
        expr.visit_mut_children_with(self);
    }
}
