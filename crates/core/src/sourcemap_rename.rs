use crate::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::Result;
use sourcemap::SourceMap;
use swc_core::atoms::Atom;
use swc_core::common::{sync::Lrc, BytePos, Mark, SourceMap as SwcSourceMap, SyntaxContext};
use swc_core::ecma::ast::{Ident, MemberProp, Module, PropName};
use swc_core::ecma::transforms::base::resolver;
use swc_core::ecma::visit::{Visit, VisitMut, VisitMutWith, VisitWith};

use crate::driver::line_index::LineIndex;
use crate::js_names::is_valid_identifier_name;
use crate::rules::rename_utils::{rename_bindings_in_module, BindingId, BindingRename};

/// Parse a source map from raw bytes.
pub fn parse_sourcemap(data: &[u8]) -> Result<SourceMap> {
    SourceMap::from_reader(BufReader::new(data))
        .map_err(|e| anyhow::anyhow!("failed to parse source map: {e}"))
}

/// Extract every original source entry from a source map as `(relative_path, content)` pairs.
///
/// The paths are sanitized (bundler prefixes stripped, path traversal prevented)
/// and resolved relative to `out_dir`. No filesystem writes are performed.
pub fn extract_source_entries(sm: &SourceMap, out_dir: &Path) -> Vec<(PathBuf, String)> {
    let count = sm.get_source_count();
    let mut entries = Vec::new();

    for i in 0..count {
        let Some(source_path) = sm.get_source(i) else {
            continue;
        };
        let Some(content) = sm.get_source_contents(i) else {
            continue;
        };

        let out_path = resolve_source_path(out_dir, source_path);
        entries.push((out_path, content.to_string()));
    }

    entries
}

/// Map a source map entry path to an output path under `out_dir`.
///
/// Source map paths often start with `../` (relative to the bundle's location)
/// or carry webpack's URL schemes: `webpack://` in emitted maps, and
/// `webpack-internal://` in maps of `eval` devtool builds. We strip these and
/// resolve the result under `out_dir`, never escaping it: `..` segments, a
/// root, and a drive are dropped, with `/` and `\` both read as separators
/// (see [`crate::driver::sanitize_relative_path`]).
pub fn resolve_source_path(out_dir: &Path, source: &str) -> PathBuf {
    let stripped = ["webpack-internal://", "webpack://"]
        .into_iter()
        .find_map(|scheme| source.strip_prefix(scheme))
        .unwrap_or(source);
    // Join the cleaned name once rather than pushing segments: on Windows,
    // pushing a segment such as `D:` replaces the whole path.
    let relative = crate::driver::sanitize_relative_path(stripped, "");
    if relative.is_empty() {
        out_dir.to_path_buf()
    } else {
        out_dir.join(relative)
    }
}

/// Apply source-map-driven identifier renaming to `module`.
///
/// Strategy:
/// 1. For every identifier, look up its generated position in the source map,
///    map it to the original source file + position, and take the mapping's
///    name or the identifier at that position in `sourcesContent`.
/// 2. Vote on the original name per binding `(sym, SyntaxContext)`.
/// 3. Give each binding its plurality winner, unique within its own scope.
///    The resolver gives every binding of a scope that scope's context, so
///    bindings that share a context are siblings. A bundler can merge many
///    original files into one scope (a module's top level, or the function
///    that holds a concatenated module), so two siblings can claim the same
///    name; the first by position keeps it and the rest take `name_2`,
///    `name_3`, and so on. Bindings in different scopes may share a name, as
///    they did in the original source.
/// 4. Check the result by resolving the renamed module again. A rename that
///    would change which binding any identifier refers to (a nested
///    declaration capturing an outer reference or a global, or a minified
///    name that collides with an original one) is dropped, and the remaining
///    renames are planned again.
///
/// `module` must have been parsed from the file `sm` maps: identifier spans
/// are read as positions in that file.
pub fn apply_sourcemap_renames(
    module: &mut Module,
    sm: &SourceMap,
    cm: &Lrc<SwcSourceMap>,
    unresolved_mark: Mark,
) {
    // Index the generated source once so a BytePos becomes a source map
    // (line, UTF-16 column) with binary searches, not the O(col) scan that
    // cm.lookup_char_pos() performs on a long minified line.
    let src_file = cm.lookup_source_file(module.span.lo);
    let start_pos = src_file.start_pos.0;
    let generated_lines = LineIndex::new(&src_file.src);
    let position = |pos: BytePos| generated_lines.position(pos.0.checked_sub(start_pos)?);
    apply_sourcemap_renames_at(module, sm, unresolved_mark, &position);
}

/// [`apply_sourcemap_renames`] for a module whose spans are not positions
/// in the file `sm` maps. `position` turns an identifier's start into the
/// (line, UTF-16 column) of the same token in that file, or `None` when the
/// token has no proven position there; such an identifier casts no vote.
pub(crate) fn apply_sourcemap_renames_at(
    module: &mut Module,
    sm: &SourceMap,
    unresolved_mark: Mark,
    position: &dyn Fn(BytePos) -> Option<(u32, u32)>,
) {
    let renames = collect_sourcemap_renames(module, sm, unresolved_mark, position);
    rename_bindings_in_module(module, &renames);
}

fn collect_sourcemap_renames(
    module: &Module,
    sm: &SourceMap,
    unresolved_mark: Mark,
    position: &dyn Fn(BytePos) -> Option<(u32, u32)>,
) -> Vec<BindingRename> {
    // Index every original source once. A minified vendor file can be one
    // long line that many identifiers map into, so turning a (line, UTF-16
    // column) into a byte offset must not rescan the line on each lookup.
    let source_count = sm.get_source_count();
    let original_sources: Vec<Option<(&str, LineIndex)>> = (0..source_count)
        .map(|i| {
            sm.get_source_contents(i)
                .map(|content| (content, LineIndex::new(content)))
        })
        .collect();

    // Phase 1: scan every identifier and vote on its original name.
    let mut voter = NameVoter {
        sm,
        position,
        original_sources: &original_sources,
        unresolved_mark,
        votes: HashMap::default(),
    };
    module.visit_with(&mut voter);

    // Phase 2: pick each binding's winning name, in a fixed order so the
    // suffixes do not depend on hash iteration.
    let scopes = ScopeNames::collect(module, unresolved_mark);
    let mut wanted: Vec<(BindingId, Atom)> = voter
        .votes
        .iter()
        .filter_map(|(binding, votes)| {
            let winner = plurality_winner(votes)?;
            (winner != binding.0).then(|| (binding.clone(), winner))
        })
        .collect();
    wanted.sort_by_key(|(binding, _)| scopes.first_seen.get(binding).copied());

    // Phases 3 and 4: plan, check, and plan again without the renames that
    // changed resolution. Each round drops at least one rename.
    let mut dropped: HashSet<BindingId> = HashSet::default();
    loop {
        let renames = plan_scope_unique_renames(&wanted, &dropped, &scopes);
        let changed = renames_that_change_resolution(module, &renames);
        if changed.is_empty() {
            return renames;
        }
        dropped.extend(changed);
    }
}

/// Every name bound in each scope, keyed by the scope's context, and the
/// first position each binding appears at.
struct ScopeNames {
    names_by_scope: HashMap<SyntaxContext, HashSet<Atom>>,
    first_seen: HashMap<BindingId, u32>,
}

impl ScopeNames {
    fn collect(module: &Module, unresolved_mark: Mark) -> Self {
        struct Collector {
            unresolved_mark: Mark,
            names: ScopeNames,
        }

        impl Visit for Collector {
            fn visit_ident(&mut self, ident: &Ident) {
                if ident.ctxt == SyntaxContext::empty()
                    || ident.ctxt.outer() == self.unresolved_mark
                {
                    return;
                }
                self.names
                    .names_by_scope
                    .entry(ident.ctxt)
                    .or_default()
                    .insert(ident.sym.clone());
                let position = ident.span.lo.0;
                self.names
                    .first_seen
                    .entry((ident.sym.clone(), ident.ctxt))
                    .and_modify(|first| *first = (*first).min(position))
                    .or_insert(position);
            }
        }

        let mut collector = Collector {
            unresolved_mark,
            names: ScopeNames {
                names_by_scope: HashMap::default(),
                first_seen: HashMap::default(),
            },
        };
        module.visit_with(&mut collector);
        collector.names
    }
}

/// Give each wanted binding its name, or the first free `name_N`, so that no
/// two bindings of one scope end up with the same name. A binding that keeps
/// its current name holds that name in its scope.
fn plan_scope_unique_renames(
    wanted: &[(BindingId, Atom)],
    dropped: &HashSet<BindingId>,
    scopes: &ScopeNames,
) -> Vec<BindingRename> {
    let renamed: HashSet<&BindingId> = wanted
        .iter()
        .map(|(binding, _)| binding)
        .filter(|binding| !dropped.contains(*binding))
        .collect();
    let mut taken: HashMap<SyntaxContext, HashSet<Atom>> = HashMap::default();
    for (ctxt, names) in &scopes.names_by_scope {
        let kept = names
            .iter()
            .filter(|name| !renamed.contains(&((*name).clone(), *ctxt)))
            .cloned()
            .collect();
        taken.insert(*ctxt, kept);
    }

    let mut renames = Vec::new();
    for (binding, name) in wanted {
        if dropped.contains(binding) {
            continue;
        }
        let names = taken.entry(binding.1).or_default();
        let mut actual = name.clone();
        let mut suffix = 2;
        while names.contains(&actual) {
            actual = format!("{name}_{suffix}").into();
            suffix += 1;
        }
        names.insert(actual.clone());
        if actual != binding.0 {
            renames.push(BindingRename {
                old: binding.clone(),
                new: actual,
            });
        }
    }
    renames
}

/// The renamed bindings that would make an identifier resolve differently.
///
/// Applies `renames` to a copy, clears every context, and runs the resolver
/// again. Before and after, the identifiers must fall into the same groups:
/// two identifiers name the same binding afterwards exactly when they did
/// before. A group that splits or merges blames every renamed binding in it.
/// The copy only changes symbols, so its identifiers line up one to one with
/// the original's in visit order.
fn renames_that_change_resolution(
    module: &Module,
    renames: &[BindingRename],
) -> HashSet<BindingId> {
    if renames.is_empty() {
        return HashSet::default();
    }
    let rename_map: HashMap<BindingId, Atom> = renames
        .iter()
        .map(|rename| (rename.old.clone(), rename.new.clone()))
        .collect();

    let mut renamed = module.clone();
    renamed.visit_mut_with(&mut SymbolOnlyRename {
        renames: &rename_map,
    });
    renamed.visit_mut_with(&mut ClearContexts);
    renamed.visit_mut_with(&mut resolver(Mark::new(), Mark::new(), false));

    let before = IdentKeys::collect(module);
    let after = IdentKeys::collect(&renamed);
    if before.len() != after.len() {
        // The copy's shape differs, so nothing can be checked: keep none.
        return rename_map.into_keys().collect();
    }

    let mut after_by_before: HashMap<&BindingId, HashSet<&BindingId>> = HashMap::default();
    let mut before_by_after: HashMap<&BindingId, HashSet<&BindingId>> = HashMap::default();
    for (old, new) in before.iter().zip(&after) {
        after_by_before.entry(old).or_default().insert(new);
        before_by_after.entry(new).or_default().insert(old);
    }

    let mut blamed: HashSet<&BindingId> = HashSet::default();
    for (old, news) in &after_by_before {
        if news.len() > 1 {
            blamed.insert(old);
            for new in news {
                blamed.extend(&before_by_after[new]);
            }
        }
    }
    for olds in before_by_after.values() {
        if olds.len() > 1 {
            blamed.extend(olds);
        }
    }
    blamed
        .into_iter()
        .filter(|binding| rename_map.contains_key(*binding))
        .cloned()
        .collect()
}

/// Renames identifiers by resolver identity without changing the tree's
/// shape (no shorthand expansion, no added specifier names), so a copy stays
/// aligned with its original. Only for the resolution check: the output uses
/// `BindingRenamer`.
struct SymbolOnlyRename<'a> {
    renames: &'a HashMap<BindingId, Atom>,
}

impl VisitMut for SymbolOnlyRename<'_> {
    fn visit_mut_ident(&mut self, ident: &mut Ident) {
        if let Some(new) = self.renames.get(&(ident.sym.clone(), ident.ctxt)) {
            ident.sym = new.clone();
        }
    }
}

struct ClearContexts;

impl VisitMut for ClearContexts {
    fn visit_mut_syntax_context(&mut self, ctxt: &mut SyntaxContext) {
        *ctxt = SyntaxContext::empty();
    }
}

/// Every identifier's `(sym, ctxt)` in visit order.
struct IdentKeys(Vec<BindingId>);

impl IdentKeys {
    fn collect(module: &Module) -> Vec<BindingId> {
        let mut keys = IdentKeys(Vec::new());
        module.visit_with(&mut keys);
        keys.0
    }
}

impl Visit for IdentKeys {
    fn visit_ident(&mut self, ident: &Ident) {
        self.0.push((ident.sym.clone(), ident.ctxt));
    }
}

/// The most-voted name; ties go to the name that sorts first.
fn plurality_winner(votes: &HashMap<Atom, usize>) -> Option<Atom> {
    votes
        .iter()
        .max_by(|(a_name, a_count), (b_name, b_count)| {
            a_count.cmp(b_count).then_with(|| b_name.cmp(a_name))
        })
        .map(|(name, _)| name.clone())
}

// ---------------------------------------------------------------------------
// Visitor that tallies source-map name votes per binding
// ---------------------------------------------------------------------------

struct NameVoter<'a> {
    sm: &'a SourceMap,
    /// An identifier's line and UTF-16 column in the generated file.
    position: &'a dyn Fn(BytePos) -> Option<(u32, u32)>,
    /// Content and line index of each original source, by source id.
    original_sources: &'a [Option<(&'a str, LineIndex)>],
    /// Identifiers with this mark as their outermost SyntaxContext are global/unresolved
    /// references (e.g. `Object`, `Symbol`).  We never rename these.
    unresolved_mark: Mark,
    votes: HashMap<BindingId, HashMap<Atom, usize>>,
}

impl Visit for NameVoter<'_> {
    fn visit_ident(&mut self, ident: &swc_core::ecma::ast::Ident) {
        if ident.span.is_dummy() {
            return;
        }

        // Skip global/unresolved references — resolver() stamps them with unresolved_mark.
        // Renaming globals like `Object` or `Symbol` via source-map lookup produces noise.
        if ident.ctxt.outer() == self.unresolved_mark {
            return;
        }

        // Source map columns count UTF-16 code units, not bytes.
        let Some((sm_line, sm_col)) = (self.position)(ident.span.lo) else {
            return;
        };

        // Clone early so `self` is no longer borrowed before the mutable vote access.
        let Some(orig_name) = self.lookup_original_name(sm_line, sm_col).map(Atom::from) else {
            return;
        };

        if orig_name.is_empty() || orig_name == ident.sym {
            return;
        }
        if !is_valid_identifier_name(orig_name.as_ref()) {
            return;
        }

        let binding_id: BindingId = (ident.sym.clone(), ident.ctxt);
        let vote_map = self.votes.entry(binding_id).or_default();
        *vote_map.entry(orig_name).or_insert(0) += 1;
    }

    // Property keys are not bindings — skip them.
    fn visit_prop_name(&mut self, prop: &PropName) {
        if let PropName::Computed(computed) = prop {
            computed.visit_with(self);
        }
    }

    fn visit_member_prop(&mut self, prop: &MemberProp) {
        if let MemberProp::Computed(c) = prop {
            c.expr.visit_with(self);
        }
    }
}

impl NameVoter<'_> {
    fn lookup_original_name(&self, gen_line: u32, gen_col: u32) -> Option<&str> {
        let token = self.sm.lookup_token(gen_line, gen_col)?;

        // Try the `names` array first (present in some source maps, empty in esbuild).
        if let Some(name) = token.get_name() {
            if !name.is_empty() {
                return Some(name);
            }
        }

        // Fall back: extract the identifier from the original source content.
        let src_idx = token.get_src_id() as usize;
        let (content, lines) = self.original_sources.get(src_idx)?.as_ref()?;
        let start = lines.offset(content, token.get_src_line(), token.get_src_col())?;
        extract_identifier_at(&content[start as usize..])
    }
}

// ---------------------------------------------------------------------------
// Identifier extraction — zero allocation
// ---------------------------------------------------------------------------

/// Extract the JS identifier at the start of `text`, Unicode letters
/// included (`café`, `名前`). A Unicode escape sequence is not decoded: the
/// scan stops at the backslash.
fn extract_identifier_at(text: &str) -> Option<&str> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if !Ident::is_valid_start(first) {
        return None;
    }
    let end = chars
        .find(|&(_, ch)| !is_ident_continue(ch))
        .map_or(text.len(), |(i, _)| i);
    Some(&text[..end])
}

/// ECMAScript IdentifierPart: ID_Continue, `$`, ZWNJ and ZWJ.
#[inline]
fn is_ident_continue(ch: char) -> bool {
    Ident::is_valid_continue(ch) || ch == '\u{200C}' || ch == '\u{200D}'
}
