//! External packages that a CommonJS or UMD bundle requires at its top level.
//!
//! A bundler hoists the external imports of every module into one list
//! (producer rolldown@1.0.0-beta.9, formats cjs and umd):
//!
//! ```js
//! const dep = __toESM(require("dep"));   // cjs
//! var dep = require("dep");              // umd, after the factory's lift
//! dep = __toESM(dep);
//! ```
//!
//! A module split out of the bundle can read `dep` while it loads. The entry
//! loads after the modules it imports, so an import of `dep` from the entry
//! would not be initialized yet. The source module had its own import of the
//! package, so the split module gets its own copy of the declaration, with
//! copies of the helpers it calls. A package loads once, and those helpers
//! hold no state, so every copy sees the same package.

use swc_core::atoms::Atom;
use swc_core::common::{Mark, DUMMY_SP};
use swc_core::ecma::ast::{
    AssignOp, AssignTarget, CallExpr, Callee, Decl, Expr, ExprOrSpread, ExprStmt, ModuleItem, Pat,
    SeqExpr, SimpleAssignTarget, Stmt, VarDecl, VarDeclarator,
};
use swc_core::ecma::visit::VisitWith;

use crate::collections::{HashMap, HashSet};
use crate::unpacker::BindingId;
use crate::utils::paren::strip_parens;

use super::bindings::{
    collect_write_bindings, exact_write_bindings_for_item, filter_item_excluding_bindings,
    ItemBindingInfo, TopLevelRefCollector,
};
use super::eager_commonjs::is_package_require;
use super::scope_boundaries::is_scope_support_declaration_for_binding;
use super::synthesis::filter_item_to_owned_bindings;

/// A top-level binding whose value is an external package, through `__toESM`
/// or not.
pub(super) struct ExternalRequire {
    /// `(item, declarator)` of the declaration.
    position: (usize, usize),
    /// The item of the later `x = __toESM(x)`.
    wrap_index: Option<usize>,
    /// `var x = require("pkg")` or `var x = __toESM(require("pkg"))`.
    declaration: ModuleItem,
    /// The helpers the declaration calls, with what those read.
    helpers: HashSet<BindingId>,
}

#[derive(Default)]
pub(super) struct ExternalRequires {
    requires: HashMap<BindingId, ExternalRequire>,
    /// The helper declarations, by item index.
    helper_items: HashMap<usize, ModuleItem>,
    /// The item that declares each helper.
    helper_indices: HashMap<BindingId, usize>,
}

/// What a split module declares for itself.
#[derive(Default)]
pub(super) struct ExternalCopies {
    pub(super) items: Vec<ModuleItem>,
    pub(super) externals: HashSet<BindingId>,
    pub(super) declared: HashSet<BindingId>,
}

/// Whether a top-level declaration of `items` requires a package.
pub(super) fn has_external_requires(items: &[ModuleItem], unresolved_mark: Mark) -> bool {
    items.iter().any(|item| {
        top_level_var(item).is_some_and(|var| {
            var.decls
                .iter()
                .any(|declarator| external_init(declarator, unresolved_mark).is_some())
        })
    })
}

impl ExternalRequires {
    pub(super) fn collect(
        analysis_items: &[ModuleItem],
        source_items: &[ModuleItem],
        item_infos: &[ItemBindingInfo],
        to_esm: &HashSet<BindingId>,
        unresolved_mark: Mark,
    ) -> Self {
        let mut inits: HashMap<BindingId, ((usize, usize), &VarDeclarator, Option<BindingId>)> =
            HashMap::default();
        for (index, (analysis, source)) in analysis_items.iter().zip(source_items).enumerate() {
            let (Some(analysis), Some(source)) = (top_level_var(analysis), top_level_var(source))
            else {
                continue;
            };
            for (declarator_index, (analysis, source)) in
                analysis.decls.iter().zip(&source.decls).enumerate()
            {
                let Some((binding, helper)) = external_init(analysis, unresolved_mark) else {
                    continue;
                };
                if helper.as_ref().is_none_or(|helper| to_esm.contains(helper)) {
                    inits.insert(binding, ((index, declarator_index), source, helper));
                }
            }
        }
        if inits.is_empty() {
            return Self::default();
        }

        let top_level: HashSet<BindingId> = item_infos
            .iter()
            .flat_map(|info| info.declared.iter().cloned())
            .collect();
        let mut writers: HashMap<BindingId, Vec<usize>> = HashMap::default();
        for (index, item) in analysis_items.iter().enumerate() {
            for binding in exact_write_bindings_for_item(item, &top_level) {
                writers.entry(binding).or_default().push(index);
            }
        }
        let mut declarations: HashMap<&BindingId, usize> = HashMap::default();
        for (index, info) in item_infos.iter().enumerate() {
            for binding in &info.declared {
                declarations
                    .entry(binding)
                    .and_modify(|index| *index = usize::MAX)
                    .or_insert(index);
            }
        }
        // The items that declare `helper` and everything it reads, when each
        // is a function or an `Object` member alias that nothing writes.
        let helper_closure = |helper: &BindingId| -> Option<HashSet<BindingId>> {
            let mut closure = HashSet::default();
            let mut queue = vec![helper.clone()];
            while let Some(binding) = queue.pop() {
                if !closure.insert(binding.clone()) {
                    continue;
                }
                let item = analysis_items.get(*declarations.get(&binding)?)?;
                if writers.contains_key(&binding)
                    || !is_scope_support_declaration_for_binding(item, &binding)
                {
                    return None;
                }
                let owned = HashSet::from_iter([binding.0.clone()]);
                let mut references = TopLevelRefCollector {
                    top_level_bindings: &top_level,
                    references: HashSet::default(),
                };
                filter_item_to_owned_bindings(item, &owned)?.visit_with(&mut references);
                queue.extend(references.references);
            }
            Some(closure)
        };

        let mut result = Self::default();
        for (binding, (position, declarator, helper)) in inits {
            if declarations.get(&binding) != Some(&position.0) {
                continue;
            }
            let mut init = declarator
                .init
                .clone()
                .expect("an external declarator has an initializer");
            let (helper, wrap_index) = match writers.get(&binding).map(Vec::as_slice) {
                None => (helper, None),
                Some(&[index]) if helper.is_none() && index > position.0 => {
                    let Some((element, helper)) =
                        wrap_element(&analysis_items[index], &binding, to_esm)
                    else {
                        continue;
                    };
                    let Some(Expr::Assign(wrap)) = statement_elements(&source_items[index])
                        .get(element)
                        .copied()
                    else {
                        continue;
                    };
                    let mut call = wrap.right.clone();
                    let Expr::Call(CallExpr { args, .. }) = &mut *call else {
                        continue;
                    };
                    args[0].expr = init;
                    init = call;
                    (Some(helper), Some(index))
                }
                Some(_) => continue,
            };
            let helpers = match &helper {
                None => HashSet::default(),
                Some(helper) => match helper_closure(helper) {
                    Some(helpers) => helpers,
                    None => continue,
                },
            };
            let source = top_level_var(&source_items[position.0])
                .expect("the declaration is a variable declaration");
            result.requires.insert(
                binding,
                ExternalRequire {
                    position,
                    wrap_index,
                    declaration: ModuleItem::Stmt(Stmt::Decl(Decl::Var(Box::new(VarDecl {
                        span: source.span,
                        ctxt: source.ctxt,
                        kind: source.kind,
                        declare: false,
                        decls: vec![VarDeclarator {
                            init: Some(init),
                            ..declarator.clone()
                        }],
                    })))),
                    helpers,
                },
            );
        }

        result.helper_indices = result
            .requires
            .values()
            .flat_map(|external| &external.helpers)
            .map(|helper| (helper.clone(), declarations[helper]))
            .collect();
        let mut helpers_by_item: HashMap<usize, HashSet<Atom>> = HashMap::default();
        for (helper, index) in &result.helper_indices {
            helpers_by_item
                .entry(*index)
                .or_default()
                .insert(helper.0.clone());
        }
        result.helper_items = helpers_by_item
            .into_iter()
            .filter_map(|(index, helpers)| {
                Some((
                    index,
                    filter_item_to_owned_bindings(&source_items[index], &helpers)?,
                ))
            })
            .collect();
        result
    }

    pub(super) fn is_empty(&self) -> bool {
        self.requires.is_empty()
    }

    /// Copies of the external bindings among `references` for a module whose
    /// first item is `module_start`. `declared` holds what the module
    /// declares already.
    pub(super) fn copies_for<'a>(
        &self,
        references: impl Iterator<Item = &'a BindingId>,
        module_start: usize,
        declared: &HashSet<BindingId>,
    ) -> ExternalCopies {
        let mut copied: Vec<(&BindingId, &ExternalRequire)> = references
            .filter(|binding| !declared.contains(*binding))
            .filter_map(|binding| self.requires.get_key_value(binding))
            .filter(|(_, external)| {
                external.position.0 < module_start
                    && external.wrap_index.is_none_or(|index| index < module_start)
            })
            .collect();
        copied.sort_by_key(|(_, external)| external.position);
        copied.dedup_by_key(|(_, external)| external.position);

        let helpers: HashSet<BindingId> = copied
            .iter()
            .flat_map(|(_, external)| &external.helpers)
            .filter(|helper| !declared.contains(*helper))
            .cloned()
            .collect();
        let helper_atoms: HashSet<Atom> = helpers.iter().map(|(atom, _)| atom.clone()).collect();
        let mut helper_indices: Vec<&usize> = self.helper_items.keys().collect();
        helper_indices.sort_unstable();
        let mut items: Vec<ModuleItem> = helper_indices
            .into_iter()
            .filter_map(|index| {
                filter_item_to_owned_bindings(&self.helper_items[index], &helper_atoms)
            })
            .collect();
        items.extend(
            copied
                .iter()
                .map(|(_, external)| external.declaration.clone()),
        );
        let externals: HashSet<BindingId> = copied
            .iter()
            .map(|(binding, _)| (*binding).clone())
            .collect();
        ExternalCopies {
            items,
            declared: helpers
                .into_iter()
                .chain(externals.iter().cloned())
                .collect(),
            externals,
        }
    }

    /// The helpers that the declarations of `externals` need.
    pub(super) fn helpers_of(&self, externals: &HashSet<BindingId>) -> HashSet<BindingId> {
        externals
            .iter()
            .filter_map(|binding| self.requires.get(binding))
            .flat_map(|external| external.helpers.iter().cloned())
            .collect()
    }

    /// The items that declare or wrap `binding`, an external or a helper.
    pub(super) fn own_items(&self, binding: &BindingId) -> impl Iterator<Item = usize> + '_ {
        self.requires
            .get(binding)
            .into_iter()
            .flat_map(|external| std::iter::once(external.position.0).chain(external.wrap_index))
            .chain(self.helper_indices.get(binding).copied())
    }
}

/// `item` without the declarations and `x = __toESM(x)` wraps of `dropped`;
/// `None` when nothing is left.
pub(super) fn without_externals(
    item: &ModuleItem,
    dropped: &HashSet<BindingId>,
) -> Option<ModuleItem> {
    let atoms: HashSet<Atom> = dropped.iter().map(|(atom, _)| atom.clone()).collect();
    let ModuleItem::Stmt(Stmt::Expr(statement)) = item else {
        return filter_item_excluding_bindings(item, dropped, &atoms);
    };
    let kept: Vec<Box<Expr>> = statement_elements(item)
        .into_iter()
        .filter(|element| {
            !matches!(element, Expr::Assign(assign)
                if assign.left.as_ident().is_some_and(|target| atoms.contains(&target.sym)))
        })
        .cloned()
        .map(Box::new)
        .collect();
    let expr = match kept.len() {
        0 => return None,
        1 => kept.into_iter().next()?,
        _ => Box::new(Expr::Seq(SeqExpr {
            span: DUMMY_SP,
            exprs: kept,
        })),
    };
    Some(ModuleItem::Stmt(Stmt::Expr(ExprStmt {
        span: statement.span,
        expr,
    })))
}

fn top_level_var(item: &ModuleItem) -> Option<&VarDecl> {
    match item {
        ModuleItem::Stmt(Stmt::Decl(Decl::Var(var))) => Some(var),
        _ => None,
    }
}

/// `x = require("pkg")`, or `x = helper(require("pkg"))` with the helper.
fn external_init(
    declarator: &VarDeclarator,
    unresolved_mark: Mark,
) -> Option<(BindingId, Option<BindingId>)> {
    let Pat::Ident(name) = &declarator.name else {
        return None;
    };
    let Expr::Call(call) = declarator.init.as_deref()? else {
        return None;
    };
    let binding = name.id.to_id();
    if is_package_require(call, unresolved_mark) {
        return Some((binding, None));
    }
    let (helper, Expr::Call(inner)) = helper_call(call)? else {
        return None;
    };
    is_package_require(inner, unresolved_mark).then_some((binding, Some(helper)))
}

/// `helper(value)` or `helper(value, 1)`: the helper and the value.
fn helper_call(call: &CallExpr) -> Option<(BindingId, &Expr)> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Ident(helper) = strip_parens(callee) else {
        return None;
    };
    let [ExprOrSpread { spread: None, expr }, rest @ ..] = call.args.as_slice() else {
        return None;
    };
    rest.iter()
        .all(|arg| arg.spread.is_none() && matches!(&*arg.expr, Expr::Lit(_)))
        .then(|| (helper.to_id(), strip_parens(expr)))
}

/// The expressions a top-level expression statement evaluates in order.
fn statement_elements(item: &ModuleItem) -> Vec<&Expr> {
    match item {
        ModuleItem::Stmt(Stmt::Expr(statement)) => match strip_parens(&statement.expr) {
            Expr::Seq(sequence) => sequence.exprs.iter().map(|expr| &**expr).collect(),
            expr => vec![expr],
        },
        _ => Vec::new(),
    }
}

/// The element of `item` that is `x = __toESM(x)`, when it is the only one
/// that writes `x`.
fn wrap_element(
    item: &ModuleItem,
    binding: &BindingId,
    to_esm: &HashSet<BindingId>,
) -> Option<(usize, BindingId)> {
    let only = HashSet::from_iter([binding.clone()]);
    let mut wrap = None;
    for (index, element) in statement_elements(item).into_iter().enumerate() {
        let mut writes = HashSet::default();
        collect_write_bindings(
            &Stmt::Expr(ExprStmt {
                span: DUMMY_SP,
                expr: Box::new(element.clone()),
            }),
            &only,
            &mut writes,
        );
        if writes.is_empty() {
            continue;
        }
        let Expr::Assign(assign) = element else {
            return None;
        };
        let AssignTarget::Simple(SimpleAssignTarget::Ident(target)) = &assign.left else {
            return None;
        };
        let Expr::Call(call) = &*assign.right else {
            return None;
        };
        let (helper, Expr::Ident(value)) = helper_call(call)? else {
            return None;
        };
        if wrap.is_some()
            || assign.op != AssignOp::Assign
            || target.id.to_id() != *binding
            || value.to_id() != *binding
            || !to_esm.contains(&helper)
        {
            return None;
        }
        wrap = Some((index, helper));
    }
    wrap
}
