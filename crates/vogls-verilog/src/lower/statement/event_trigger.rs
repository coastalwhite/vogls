use vogls_frontend::symbol_table::SymbolId;
use vogls_ir::bits::arithmetic::FvLogicValue;
use vogls_ir::{BasicBlockBuilder, Bits, INTEGER_VSIZE, SCALAR_VSIZE, VariableKey};

use crate::ast::AstId;
use crate::ast::constant_expr::ConstantExpr;
use crate::ast::expr::Expr;
use crate::ast::statement::EventTrigger;
use crate::elaborate::{VSymbol, VectorTransform};
use crate::lower::addressing::{AddressingContext, index_to_i32, lower_addressing};
use crate::lower::expression::lower_expr;
use crate::lower::try_resolve_hident;
use crate::lower::{LowerContext, MutLowerContext, eval_constant_expr};

pub(crate) fn lower_event_trigger<'a>(
    ctx: &LowerContext<'a, '_>,
    mctx: &mut MutLowerContext<'a>,
    scope: SymbolId,
    mut builder: BasicBlockBuilder,
    et: AstId<'a, EventTrigger<'a>>,
) -> Result<BasicBlockBuilder, ()> {
    pub struct ExprAddressingContext<'a, 'b> {
        pub ctx: &'b LowerContext<'a, 'b>,
        pub mctx: &'b mut MutLowerContext<'a>,
        pub builder: &'b mut BasicBlockBuilder,
        pub scope: SymbolId,
        pub loc: usize,
    }
    impl<'a, 'b> AddressingContext for ExprAddressingContext<'a, 'b> {
        type ConstantExpr = AstId<'a, ConstantExpr<'a>>;
        type Expr = AstId<'a, Expr<'a>>;

        type Var = VariableKey;
        type Bool = VariableKey;
        type Error = ();

        fn too_many_selects(&mut self) -> Self::Error {
            let tr = self.ctx.arenas.spans[self.loc];
            self.mctx
                .diagnostics
                .not_yet_implemented(tr, "cannot select from array or too many selects");
        }

        fn stride_overflow(&mut self) -> Self::Error {
            let tr = self.ctx.arenas.spans[self.loc];
            self.mctx
                .diagnostics
                .not_yet_implemented(tr, "stride overflow");
        }

        fn not_yet_implemented(&mut self, reason: &'static str) -> Self::Error {
            let tr = self.ctx.arenas.spans[self.loc];
            self.mctx.diagnostics.not_yet_implemented(tr, reason);
        }

        fn zero_width_part_select(&mut self) -> Self::Error {
            let tr = self.ctx.arenas.spans[self.loc];
            self.mctx
                .diagnostics
                .not_yet_implemented(tr, "zero-width selection");
        }

        fn eval_constant(&mut self, operand: Self::ConstantExpr) -> Result<i64, Self::Error> {
            let value = eval_constant_expr(
                &self.mctx.gl,
                self.ctx.arenas,
                &self.ctx.table,
                self.scope,
                &mut self.mctx.diagnostics,
                operand,
                None,
            )?;
            value.as_integer().ok_or_else(|| {
                self.mctx.diagnostics.not_yet_implemented(
                    self.ctx.arenas.get_span(operand),
                    "cannot convert to index",
                )
            })
        }

        fn eval_var(&mut self, operand: Self::Expr) -> Result<Self::Var, Self::Error> {
            let (var, ty) =
                lower_expr(self.ctx, self.mctx, self.scope, self.builder, operand, None)?;
            Ok(index_to_i32(self.mctx.gl(), self.builder, var, ty))
        }

        fn or_overflow(&mut self, lhs: Self::Bool, rhs: Self::Bool) -> Self::Bool {
            self.builder.or(self.mctx.gl(), lhs, rhs)
        }

        fn var_from_i64(&mut self, v: i64) -> Result<Self::Var, Self::Error> {
            Ok(self.builder.constant(
                self.mctx.gl(),
                Bits::new_u64(v as u64).truncate(INTEGER_VSIZE),
            ))
        }

        fn var_geq_nonzerou32(
            &mut self,
            lhs: Self::Var,
            rhs: std::num::NonZeroU32,
        ) -> Result<Self::Bool, Self::Error> {
            let rhs = self
                .builder
                .constant(self.mctx.gl(), Bits::new_u32(rhs.get()));
            Ok(self.builder.unsigned_ge(self.mctx.gl(), lhs, rhs))
        }

        fn var_mul_nonzerou32(
            &mut self,
            lhs: Self::Var,
            rhs: std::num::NonZeroU32,
        ) -> Result<Self::Var, Self::Error> {
            Ok(self
                .builder
                .multiply_constant(self.mctx.gl(), lhs, Bits::new_u32(rhs.get())))
        }

        fn var_add(&mut self, lhs: Self::Var, rhs: Self::Var) -> Result<Self::Var, Self::Error> {
            Ok(self.builder.plus(self.mctx.gl(), lhs, rhs))
        }

        fn var_sub_i64(&mut self, lhs: Self::Var, rhs: i64) -> Result<Self::Var, Self::Error> {
            Ok(self.builder.minus_constant(
                self.mctx.gl(),
                lhs,
                Bits::new_u64(rhs as u64).truncate(INTEGER_VSIZE),
            ))
        }
        fn var_revsub_u32(&mut self, lhs: Self::Var, rhs: u32) -> Result<Self::Var, Self::Error> {
            Ok(self
                .builder
                .revminus_constant(self.mctx.gl(), lhs, Bits::new_u32(rhs)))
        }
    }

    let symbol = try_resolve_hident(
        &mctx.gl,
        ctx.arenas,
        &ctx.table,
        scope,
        &mut mctx.diagnostics,
        *et.ident,
    )?;
    let VSymbol::Event(s) = &ctx.table[symbol].content else {
        mctx.diagnostics
            .not_yet_implemented(ctx.arenas.get_span(et), "not an event");
        return Err(());
    };
    if s.dims.len() != et.exprs.len() {
        mctx.diagnostics.not_yet_implemented(
            ctx.arenas.get_span(et),
            "number of dimensions does not match indices",
        );
        return Err(());
    }

    let result = lower_addressing::<ExprAddressingContext>(
        &mut ExprAddressingContext {
            scope,
            ctx,
            mctx,
            builder: &mut builder,
            loc: et.loc,
        },
        SCALAR_VSIZE,
        &s.dims,
        VectorTransform::default(),
        et.exprs.iter(),
        None,
    )?;

    let result = result.into_signal();
    let signal_size = mctx.gl.signals[s.signal].size;
    match result.partial(mctx.gl(), &mut builder, signal_size) {
        None => {
            let one = builder.constant_scalar(mctx.gl(), FvLogicValue::L1);
            builder.drive(mctx.gl(), s.signal, one);
            let zero = builder.constant_scalar(mctx.gl(), FvLogicValue::L0);
            builder.drive(mctx.gl(), s.signal, zero);
        }
        Some((offset, bounds)) => {
            let one = builder.constant_scalar(mctx.gl(), FvLogicValue::L1);
            builder.drive_opt_bounded_partial(mctx.gl(), s.signal, one, Some((offset, bounds)));
            let zero = builder.constant_scalar(mctx.gl(), FvLogicValue::L0);
            builder.drive_opt_bounded_partial(mctx.gl(), s.signal, zero, Some((offset, bounds)));
        }
    }

    Ok(builder)
}
