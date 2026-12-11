//! This module implements the logic for `defparam` statements.
//!
//! Currently (and probably long into the future), only `defparam` that override parameters below
//! them in the hierarchy are supported. A `defparam` is evaluate once after all the other symbols
//! at that level have been finalized. We keep a list of "pending" `defparams`, which are reparented
//! every down a new step in their path is initialized.

use std::fmt;
use std::sync::Arc;

use vogls_frontend::ident_table::IdentId;
use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::GlobalContext;
use vogls_ir::token_range::TokenRange;
use vogls_utils::VgHashMap;

use crate::ast::constant_expr::ConstantMinTypMaxExpression;
use crate::ast::module::DefParamAssignment;
use crate::ast::{AstId, AstItem, HIdent, HIdentComponent, Identifier};
use crate::lower::{
    Diagnostics, LowerContext, VValue, eval_constant_expr, resolve_hident, resolve_hier_symbol_id,
    unwrap_get_module, unwrap_get_module_mut, vvalue_to_index,
};
use crate::parser::AstArenas;

use super::{VSymbol, VSymbolTable};

/// The `defparam`s of a design during elaboration.
#[derive(Default)]
pub struct Defparams<'a> {
    /// The `defparam`s of the current level with their scope, evaluated once all symbols of the
    /// level are final.
    lvl: Vec<(SymbolId, AstId<'a, DefParamAssignment<'a>>)>,

    /// Evaluated `defparam`s on their way down to the instance they target, keyed by the deepest
    /// scope on their path that exists so far.
    pending: VgHashMap<SymbolId, Vec<PendingDefparam<'a>>>,
}

impl<'a> Defparams<'a> {
    /// Forgets the `defparam`s of the previous level, they are not evaluated if it had an error.
    pub fn clear_level(&mut self) {
        self.lvl.clear();
    }

    /// Adds a `defparam` in `scope` of the current level.
    pub fn push(&mut self, scope: SymbolId, id: AstId<'a, DefParamAssignment<'a>>) {
        self.lvl.push((scope, id));
    }

    /// Evaluates the value and path indices of the `defparam`s of the current level, and sends them
    /// on their way down to the instance they target.
    pub fn evaluate_level(
        &mut self,
        gl: &mut GlobalContext,
        ctx: &mut LowerContext<'a, '_>,
        diagnostics: &mut Diagnostics,
    ) -> Result<(), ()> {
        if self.lvl.is_empty() {
            return Ok(());
        }

        let mut error = false;
        for &(scope, id) in &self.lvl {
            match evaluate_defparam(gl, ctx, scope, id, diagnostics) {
                Ok(pending) => self.pending.entry(scope).or_default().push(pending),
                Err(()) => error = true,
            }
        }

        // A level has a single scope, except for an array of instances, where each instance is a
        // scope.
        for i in 0..self.lvl.len() {
            let scope = self.lvl[i].0;
            if self.lvl[..i].iter().all(|&(s, _)| s != scope) {
                error |= advance_defparams(&mut self.pending, ctx, scope, diagnostics).is_err();
            }
        }

        self.lvl.clear();
        if error { Err(()) } else { Ok(()) }
    }

    /// Moves the `defparam`s pending at `scope` further down.
    pub fn advance(
        &mut self,
        ctx: &mut LowerContext<'a, '_>,
        scope: SymbolId,
        diagnostics: &mut Diagnostics,
    ) -> Result<(), ()> {
        advance_defparams(&mut self.pending, ctx, scope, diagnostics)
    }

    /// Reports the `defparam`s that never reached their target, at the end of elaboration.
    pub fn report_unreached(
        &mut self,
        gl: &GlobalContext,
        ctx: &LowerContext<'a, '_>,
        diagnostics: &mut Diagnostics,
    ) -> Result<(), ()> {
        if self.pending.is_empty() {
            return Ok(());
        }

        let mut unreached = self
            .pending
            .drain()
            .flat_map(|(_, pending)| pending)
            .collect::<Vec<_>>();
        unreached.sort_by_key(|p| p.origin.start);
        for p in unreached {
            let path = p.path(ctx.arenas).to_string();
            let at = ctx.arenas.get_span(p.target);
            if resolve_hident(gl, ctx.arenas, &ctx.table, p.scope, *p.target).is_some() {
                diagnostics.defparam_target_not_below(at, path);
            } else {
                diagnostics.defparam_target_not_found(at, path);
            }
        }
        Err(())
    }
}

/// A step on the path from the scope of a `defparam` down to the instance it targets.
#[derive(Clone, Copy)]
struct DefparamStep {
    name: AstItem<Identifier>,
    index: Option<(i64, TokenRange)>,
}

/// A `defparam` with a known value that is not yet applied to the instance it targets.
struct PendingDefparam<'a> {
    steps: Vec<DefparamStep>,
    /// The number of `steps` already taken.
    taken: usize,
    param: AstItem<Identifier>,
    value: VValue,

    /// Resolution of two defparam statements is done by looking at the source location. What, who,
    /// why, wtf!
    origin: TokenRange,

    /// The scope that contains the `defparam`.
    scope: SymbolId,
    target: AstId<'a, HIdent<'a>>,
}

fn evaluate_defparam<'a>(
    gl: &mut GlobalContext,
    ctx: &mut LowerContext<'a, '_>,
    scope: SymbolId,
    id: AstId<'a, DefParamAssignment<'a>>,
    diagnostics: &mut Diagnostics,
) -> Result<PendingDefparam<'a>, ()> {
    let DefParamAssignment { ident, expr } = &*id;
    let HIdent {
        components,
        ident: param,
    } = &**ident;
    let origin = ctx.arenas.get_span(id);

    if components.is_empty() {
        diagnostics.not_yet_implemented(
            ctx.arenas.get_span(*ident),
            "defparam of a parameter in its own scope",
        );
        return Err(());
    }

    let ConstantMinTypMaxExpression::Single(expr) = &**expr else {
        diagnostics.not_yet_implemented(ctx.arenas.get_span(*expr), "mintypmax defparam value");
        return Err(());
    };
    let value = eval_constant_expr(gl, ctx.arenas, &ctx.table, scope, diagnostics, *expr, None)?;

    // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 196: the index of a hierarchical name
    // is evaluated in the scope that contains the name, so these are evaluated here and not on the
    // way down.
    let mut steps = Vec::with_capacity(components.len());
    for component in components.iter() {
        let HIdentComponent {
            ident,
            constant_expr,
        } = &*component;
        let mut index = None;
        if let Some(constant_expr) = constant_expr {
            let at = ctx.arenas.get_span(*constant_expr);
            let value = eval_constant_expr(
                gl,
                ctx.arenas,
                &ctx.table,
                scope,
                diagnostics,
                *constant_expr,
                None,
            )?;
            let Some(value) = vvalue_to_index(&value) else {
                diagnostics.scope_index_not_integer(at);
                return Err(());
            };
            index = Some((value, at));
        }
        steps.push(DefparamStep {
            name: *ident,
            index,
        });
    }

    let own_scope_steps = steps_to_own_scope(&ctx.table, scope, &steps);
    steps.drain(..own_scope_steps);

    Ok(PendingDefparam {
        steps,
        taken: 0,
        param: *param,
        value,
        origin,
        scope,
        target: *ident,
    })
}

/// The number of leading `steps` that lead up and back down to `scope` itself, `0` if none do.
///
/// A path can start above the defparam and still lead below it, like `defparam tb.dut.P = 1` in
/// module `tb`, or `top.mid.u.P` in instance `top.mid`. Such a path is found by searching it for
/// the name of `scope`, and walking back from there as long as each step names the next ancestor.
fn steps_to_own_scope(table: &VSymbolTable, scope: SymbolId, steps: &[DefparamStep]) -> usize {
    'candidate: for k in 0..steps.len().saturating_sub(1) {
        // Walk back from step `k`, which should name `scope`, to the first step.
        let mut sid = Some(scope);
        let mut named = scope;
        for step in steps[..=k].iter().rev() {
            let Some(n) = sid.and_then(|sid| step_names(table, step, sid)) else {
                continue 'candidate;
            };
            named = n;
            sid = table[n].parent();
        }

        let resolved = resolve_hier_symbol_id(scope, table, steps[0].name.item.0);
        let is_root = table[named].parent().is_none();
        if resolved == Some(named) || (resolved.is_none() && is_root) {
            return k + 1;
        }
    }
    0
}

/// The scope that `step` resolves to by name when it leads to `sid`, if it does. That is `sid`
/// itself, or for an element of an array of instances or of loop generate blocks, the array.
fn step_names(table: &VSymbolTable, step: &DefparamStep, sid: SymbolId) -> Option<SymbolId> {
    let array = table[sid].parent().filter(|&parent| {
        matches!(
            table[parent].content,
            VSymbol::ModuleRange(..) | VSymbol::GenerateBlocks(_)
        )
    });
    match (array, step.index) {
        (None, None) => (table[sid].name() == step.name.item.0).then_some(sid),
        (Some(array), Some((index, _))) => {
            let symbol = &table[array];
            let num_children = symbol.children().len();
            let position = match &symbol.content {
                VSymbol::ModuleRange(_, transform) => transform.child_position(index, num_children),
                VSymbol::GenerateBlocks(mapping) => mapping.child_position(index, num_children),
                _ => unreachable!("filtered above"),
            };
            let is_named = symbol.name() == step.name.item.0
                && position.and_then(|i| symbol.children().get(i)) == Some(&sid);
            is_named.then_some(array)
        }
        (Some(_), None) | (None, Some(_)) => None,
    }
}

fn advance_defparams<'a>(
    pending_defparams: &mut VgHashMap<SymbolId, Vec<PendingDefparam<'a>>>,
    ctx: &mut LowerContext<'a, '_>,
    scope: SymbolId,
    diagnostics: &mut Diagnostics,
) -> Result<(), ()> {
    let Some(pending) = pending_defparams.remove(&scope) else {
        return Ok(());
    };

    let mut error = false;
    let mut arrived = Vec::new();
    'pending: for mut p in pending {
        let mut at = scope;
        while let Some(&DefparamStep { name, index }) = p.steps.get(p.taken) {
            // A path only stops at an array of instances when its instances did not exist yet, the
            // name of the step is then already resolved. The instances are unlinked, so the name
            // cannot resolve to anything else below the array.
            let child = if let VSymbol::ModuleRange(..) = ctx.table[at].content {
                at
            } else {
                let Some(child) = ctx.table.resolve(at, name.item.0) else {
                    break;
                };
                child
            };

            let symbol = &ctx.table[child];
            let children = symbol.children();
            let (position, index, index_at) = match (&symbol.content, index) {
                (VSymbol::ModuleRange(..) | VSymbol::GenerateBlocks(_), None) => {
                    diagnostics.scope_index_required(ctx.arenas, name);
                    error = true;
                    continue 'pending;
                }
                (_, None) => {
                    at = child;
                    p.taken += 1;
                    continue;
                }
                // The instances of an array are created in the level of the array.
                (VSymbol::ModuleRange(..), Some(_)) if children.is_empty() => {
                    at = child;
                    break;
                }
                (VSymbol::ModuleRange(_, transform), Some((index, at))) => {
                    (transform.child_position(index, children.len()), index, at)
                }
                (VSymbol::GenerateBlocks(mapping), Some((index, at))) => {
                    (mapping.child_position(index, children.len()), index, at)
                }
                (_, Some(_)) => {
                    diagnostics.scope_not_indexable(ctx.arenas, name);
                    error = true;
                    continue 'pending;
                }
            };
            let Some(element) = position.and_then(|i| children.get(i).copied()) else {
                diagnostics.scope_index_out_of_range(index_at, name.item.0, index);
                error = true;
                continue 'pending;
            };
            at = element;
            p.taken += 1;
        }

        if p.taken == p.steps.len() {
            if !matches!(ctx.table[at].content, VSymbol::Module(_)) {
                let path = p.path(ctx.arenas).to_string();
                diagnostics.defparam_target_not_an_instance(ctx.arenas.get_span(p.target), path);
                error = true;
                continue;
            }
            if at == scope {
                arrived.push(p);
                continue;
            }
        }
        pending_defparams.entry(at).or_default().push(p);
    }

    error |= apply_defparams(ctx, scope, arrived, diagnostics).is_err();
    if error { Err(()) } else { Ok(()) }
}

fn apply_defparams(
    ctx: &mut LowerContext<'_, '_>,
    scope: SymbolId,
    mut arrived: Vec<PendingDefparam<'_>>,
    diagnostics: &mut Diagnostics,
) -> Result<(), ()> {
    if arrived.is_empty() {
        return Ok(());
    }

    // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 180
    //
    // """
    // In the case of multiple defparams for a single parameter, the parameter takes the value of
    // the last defparam statement encountered in the source text.
    // """
    //
    // All sources end up in one token stream, so the position of the tokens is the source order.
    arrived.sort_by_key(|p| p.origin.start);

    let mut error = false;
    let mut overrides: Vec<(IdentId, VValue)> = Vec::with_capacity(arrived.len());
    let module = unwrap_get_module(&ctx.table, scope);
    for (i, p) in arrived.iter().enumerate() {
        let name = p.param.item.0;
        let is_parameter = module
            .parameters
            .iter()
            .any(|&param| ctx.table[param].name() == name);
        if !is_parameter {
            diagnostics.defparam_not_a_parameter(ctx.arenas.get_item_span(p.param), name);
            error = true;
            continue;
        }

        if let Some(previous) = arrived[..i].iter().rev().find(|q| q.param.item.0 == name) {
            // The same statement, reached from more than one instance of its module.
            if previous.origin == p.origin {
                if previous.value != p.value {
                    diagnostics.defparam_conflict(p.origin, name);
                    error = true;
                }
                continue;
            }
            diagnostics.warn_multiple_defparams(p.origin, &ctx.arenas.ident_table[name]);
        }
        overrides.push((name, p.value.clone()));
    }

    let module = unwrap_get_module_mut(&mut ctx.table, scope);
    let names = Arc::make_mut(&mut module.parameter_overrides);
    let values = Arc::make_mut(&mut module.parameter_override_values);
    for (name, value) in overrides {
        match names.get(&name) {
            Some(&i) => values[i] = value,
            None => {
                names.insert(name, values.len());
                values.push(value);
            }
        }
    }

    if error { Err(()) } else { Ok(()) }
}

impl PendingDefparam<'_> {
    fn path<'p>(&'p self, arenas: &'p AstArenas) -> DefparamPath<'p> {
        DefparamPath {
            defparam: self,
            arenas,
        }
    }
}

struct DefparamPath<'p> {
    defparam: &'p PendingDefparam<'p>,
    arenas: &'p AstArenas,
}

impl fmt::Display for DefparamPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ident_table = &self.arenas.ident_table;
        for step in &self.defparam.steps {
            f.write_str(&ident_table[step.name.item.0])?;
            if let Some((index, _)) = step.index {
                write!(f, "[{index}]")?;
            }
            f.write_str(".")?;
        }
        f.write_str(&ident_table[self.defparam.param.item.0])
    }
}
