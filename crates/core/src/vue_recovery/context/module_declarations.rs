use std::collections::BTreeMap;

use super::*;
use crate::vue_recovery::selection::ModuleDeclarationSeeds;

/// The top-level declarations of a module. A component's script includes those that
/// the component needs, so they are collected once and prepared per component.
#[derive(Default)]
pub(in crate::vue_recovery) struct ModuleDeclarations {
    declarations: Vec<ModuleDeclaration>,
    by_name: HashMap<Atom, Vec<usize>>,
}

struct ModuleDeclaration {
    bindings: Vec<Atom>,
    stmt: Stmt,
    import_refs: HashSet<Atom>,
}

impl ModuleDeclarations {
    pub(in crate::vue_recovery) fn new(module: &Module, ctx: &VueRecoveryContext) -> Self {
        let mut declarations = Self::default();
        for item in &module.body {
            match item {
                ModuleItem::Stmt(Stmt::Decl(decl)) => declarations.add(decl, ctx),
                ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
                    declarations.add(&export.decl, ctx);
                }
                _ => {}
            }
        }
        declarations
    }

    fn add(&mut self, decl: &Decl, ctx: &VueRecoveryContext) {
        match decl {
            Decl::Fn(_) | Decl::Class(_) => self.push(Stmt::Decl(decl.clone()), ctx),
            Decl::Var(var) => {
                for declarator in &var.decls {
                    let single_var = VarDecl {
                        span: var.span,
                        ctxt: var.ctxt,
                        kind: var.kind,
                        declare: var.declare,
                        decls: vec![declarator.clone()],
                    };
                    self.push(Stmt::Decl(Decl::Var(Box::new(single_var))), ctx);
                }
            }
            _ => {}
        }
    }

    fn push(&mut self, stmt: Stmt, ctx: &VueRecoveryContext) {
        let Stmt::Decl(decl) = &stmt else {
            return;
        };
        let mut bindings = HashSet::default();
        collect_decl_bindings(decl, &mut bindings);
        if bindings.is_empty() {
            return;
        }
        let mut bindings = bindings.into_iter().collect::<Vec<_>>();
        bindings.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        for binding in &bindings {
            self.by_name
                .entry(binding.clone())
                .or_default()
                .push(self.declarations.len());
        }
        self.declarations.push(ModuleDeclaration {
            bindings,
            import_refs: stmt_import_refs(&stmt, &ctx.script_imports),
            stmt,
        });
    }

    fn named(&self, name: &Atom) -> &[usize] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }
}

/// Give each declaration that uses an import another name for it when the
/// component's script declares the name of the import.
pub(in crate::vue_recovery) fn alias_colliding_script_imports(
    ctx: &mut VueRecoveryContext,
) -> Result<()> {
    let module = ctx.module_declarations.clone();
    let setup_names = setup_binding_names(ctx);
    let is_declared = |name: &Atom| setup_names.contains(name) || module.by_name.contains_key(name);
    let colliding = ctx
        .script_imports
        .keys()
        .filter(|name| is_declared(name))
        .cloned()
        .collect::<HashSet<_>>();
    if colliding.is_empty() {
        return Ok(());
    }

    for (index, declaration) in module.declarations.iter().enumerate() {
        let import_refs = declaration
            .import_refs
            .intersection(&colliding)
            .collect::<Vec<_>>();
        if import_refs.is_empty()
            || is_component_declaration(&declaration.stmt, ctx)
            || is_transpiler_runtime_helper_source(&print_clean_setup_stmt(
                &clean_setup_stmt(&declaration.stmt, ctx),
                ctx,
            )?)
        {
            continue;
        }
        let mut aliases = HashMap::default();
        for import_ref in import_refs {
            let alias = (1..)
                .map(|index| Atom::from(format!("{import_ref}_{index}")))
                .find(|alias| !is_declared(alias) && !ctx.script_imports.contains_key(alias))
                .expect("a free name exists");
            let import = ctx.script_imports[import_ref].clone();
            ctx.script_imports.insert(alias.clone(), import);
            aliases.insert(import_ref.clone(), alias);
        }
        ctx.script_import_aliases.insert(index, aliases);
    }
    Ok(())
}

fn setup_binding_names(ctx: &VueRecoveryContext) -> HashSet<Atom> {
    let mut names = HashSet::default();
    names.extend(
        ctx.setup_script_bindings
            .iter()
            .map(|binding| binding.binding.clone()),
    );
    names.extend(
        ctx.setup_local_bindings
            .iter()
            .flat_map(|binding| binding.emitted_bindings.iter().cloned()),
    );
    names.extend(
        ctx.setup_ref_script_bindings
            .iter()
            .map(|binding| binding.binding.clone()),
    );
    names.extend(ctx.bindings.values.keys().cloned());
    names
}

/// Prepare the declarations that the component's script can include: those that
/// `seeds` name, and those that they refer to.
pub(in crate::vue_recovery) fn collect_script_local_bindings(
    ctx: &mut VueRecoveryContext,
    seeds: ModuleDeclarationSeeds,
) -> Result<()> {
    let module = ctx.module_declarations.clone();
    let renamed = renamed_declarations(ctx, &module);
    let named = |name: &Atom| {
        let renamed = renamed.get(name).map_or(&[][..], Vec::as_slice);
        [module.named(name), renamed].concat()
    };

    let mut prepared = BTreeMap::new();
    for index in seeds.named_only.iter().flat_map(&named) {
        if let std::collections::btree_map::Entry::Vacant(entry) = prepared.entry(index) {
            entry.insert(script_local_binding(&module, index, ctx)?);
        }
    }

    let mut followed = HashSet::default();
    let mut pending = seeds.with_dependencies.into_iter().collect::<Vec<_>>();
    while let Some(name) = pending.pop() {
        for index in named(&name) {
            if !followed.insert(index) {
                continue;
            }
            let binding = match prepared.entry(index) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(script_local_binding(&module, index, ctx)?)
                }
            };
            if let Some(binding) = binding {
                pending.extend(binding.refs.iter().cloned());
            }
        }
    }

    ctx.script_local_bindings = prepared.into_values().flatten().collect();
    Ok(())
}

/// The declarations that the component's setup aliases rename, by their new name.
fn renamed_declarations(
    ctx: &VueRecoveryContext,
    module: &ModuleDeclarations,
) -> HashMap<Atom, Vec<usize>> {
    let mut renamed: HashMap<Atom, Vec<usize>> = HashMap::default();
    for rename in setup_alias_renames(ctx) {
        let (name, ctxt) = &rename.old;
        if ctx.top_level_binding_ctxts.get(name) == Some(ctxt) {
            renamed
                .entry(rename.new)
                .or_default()
                .extend(module.named(name));
        }
    }
    renamed
}

fn script_local_binding(
    module: &ModuleDeclarations,
    index: usize,
    ctx: &VueRecoveryContext,
) -> Result<Option<VueSetupLocalBinding>> {
    let ModuleDeclaration { bindings, stmt, .. } = &module.declarations[index];
    if is_component_declaration(stmt, ctx) {
        return Ok(None);
    }
    let mut cleaned_stmt = clean_setup_stmt(stmt, ctx);
    let mut source = print_clean_setup_stmt(&cleaned_stmt, ctx)?;
    if is_transpiler_runtime_helper_source(&source) {
        return Ok(None);
    }
    if let Some(aliases) = ctx.script_import_aliases.get(&index) {
        let mut stmt = stmt.clone();
        rename_bindings(&mut stmt, &binding_renames(aliases, ctx));
        cleaned_stmt = clean_setup_stmt(&stmt, ctx);
        source = print_clean_setup_stmt(&cleaned_stmt, ctx)?;
    }
    if source.is_empty() {
        return Ok(None);
    }
    Ok(Some(VueSetupLocalBinding {
        bindings: bindings.clone(),
        emitted_bindings: emitted_stmt_bindings(&source, ctx, bindings),
        refs: stmt_ident_refs(&cleaned_stmt),
        source,
        import_refs: stmt_import_refs(&cleaned_stmt, &ctx.script_imports),
        stmt: cleaned_stmt,
        module_scope: true,
        template_selectable: true,
        setup_order: 0,
        always_emit: false,
        preserve_ref_values: false,
    }))
}

fn is_component_declaration(stmt: &Stmt, ctx: &VueRecoveryContext) -> bool {
    let Stmt::Decl(Decl::Var(var)) = stmt else {
        return false;
    };
    var.decls
        .iter()
        .filter_map(|declarator| declarator.init.as_deref())
        .any(|init| component_name_from_init(init, &ctx.component_bindings).is_some())
}

fn is_transpiler_runtime_helper_source(source: &str) -> bool {
    source.contains("suspendedStart")
        && source.contains("_invoke")
        && (source.contains("@@iterator") || source.contains("__await"))
}
