//! Components that a minifier inlined into the only place that uses them, as in
//! `createApp({ setup() { … } }).mount("#app")` or the records of a router.

use swc_core::atoms::Atom;
use swc_core::common::DUMMY_SP;
use swc_core::ecma::ast::{
    ArrowExpr, Class, Decl, Expr, Function, Ident, Module, ModuleDecl, ModuleItem, Pat, Stmt,
    VarDecl, VarDeclKind, VarDeclarator,
};
use swc_core::ecma::visit::{VisitMut, VisitMutWith};

use super::{component_scope_render_function_name, setup_render_source_from_expr};
use crate::collections::HashSet;
use crate::rules::rename_utils::collect_module_names;

/// Move each component inside a top-level statement to a constant before that
/// statement, which is where a component that is not inlined is.
pub(super) fn extract_inlined_components(module: &mut Module) {
    let mut extractor = ComponentExtractor {
        names: collect_module_names(module),
        constants: Vec::new(),
    };
    let mut body = Vec::with_capacity(module.body.len());
    for mut item in std::mem::take(&mut module.body) {
        extractor.visit_statement(&mut item);
        body.append(&mut extractor.constants);
        body.push(item);
    }
    module.body = body;
}

struct ComponentExtractor {
    names: HashSet<Atom>,
    constants: Vec<ModuleItem>,
}

impl ComponentExtractor {
    fn visit_statement(&mut self, item: &mut ModuleItem) {
        match item {
            ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => self.visit_var(var),
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
                if let Decl::Var(var) = &mut export.decl {
                    self.visit_var(var);
                }
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
                self.visit_named(&mut export.expr);
            }
            ModuleItem::Stmt(stmt) => stmt.visit_mut_with(self),
            ModuleItem::ModuleDecl(_) => {}
        }
    }

    fn visit_var(&mut self, var: &mut VarDecl) {
        for declarator in &mut var.decls {
            if let Some(init) = &mut declarator.init {
                self.visit_named(init);
            }
        }
    }

    /// Visit the value of a constant or a default export, which can be a component
    /// itself.
    fn visit_named(&mut self, value: &mut Expr) {
        if !is_component(value) {
            value.visit_mut_children_with(self);
        }
    }

    fn constant_name(&mut self) -> Atom {
        let mut index = 1;
        loop {
            let name = Atom::from(format!("_component_{index}"));
            if self.names.insert(name.clone()) {
                return name;
            }
            index += 1;
        }
    }
}

impl VisitMut for ComponentExtractor {
    fn visit_mut_expr(&mut self, expr: &mut Expr) {
        if !is_component(expr) {
            expr.visit_mut_children_with(self);
            return;
        }
        let ident = Ident::new_no_ctxt(self.constant_name(), DUMMY_SP);
        let component = std::mem::replace(expr, Expr::Ident(ident.clone()));
        self.constants
            .push(ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                kind: VarDeclKind::Const,
                decls: vec![VarDeclarator {
                    span: DUMMY_SP,
                    name: Pat::Ident(ident.into()),
                    init: Some(Box::new(component)),
                    definite: false,
                }],
                ..Default::default()
            })))));
    }

    // A component inside a function can use the function's own bindings.
    fn visit_mut_function(&mut self, _: &mut Function) {}
    fn visit_mut_arrow_expr(&mut self, _: &mut ArrowExpr) {}
    fn visit_mut_class(&mut self, _: &mut Class) {}
}

/// Whether `expr` is a component's options, or a call with them as the first
/// argument, such as `_export_sfc(options, [["render", render]])`.
fn is_component(expr: &Expr) -> bool {
    match expr {
        Expr::Call(call) if component_scope_render_function_name(call).is_some() => true,
        Expr::Call(call) => call
            .args
            .first()
            .is_some_and(|arg| is_component(arg.expr.as_ref())),
        expr => setup_render_source_from_expr(expr).is_some(),
    }
}
