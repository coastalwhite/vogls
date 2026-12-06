use vogls_ir::token_range::TokenRange;

use crate::arena::Arena;
use crate::ast::constant_expr::{ConstantBitSlice, ConstantExpr};
use crate::ast::expr::{BitSlice, BitSliceKind, Expr};
use crate::ast::module::BlockItemDeclaration;
use crate::ast::statement::{
    Block, BlockingAssignment, CaseItem, CaseItemPattern, CaseStatement, CaseStatementVariant,
    ConditionalStatement, Delay2, Delay3, DelayControl, DelayOrEventControl, DelayValue,
    EventControl, EventExpression, EventExpressionPrimary, EventTrigger, IfBranch, LoopStatement,
    LoopStatementVariant, MinTypMaxExpression, NetLValue, NetLValueFlat, NonBlockingAssignment,
    ParBlock, ProceduralTimingControl, ProceduralTimingControlStatement, SeqBlock, Statement,
    StatementContent, StatementOrNull, SystemTaskEnable, SystemTaskIdentifier, TaskEnable,
    VariableAssignment, VariableLValue, VariableLValueFlat, WaitStatement,
};
use crate::ast::{AstId, AstIdRange, AstItem, AttributeInstance, DecimalRef, HIdent, Identifier};
use crate::tokenizer::Token;

use super::{AstArenas, Consumable, ParserScratches, TokenWalker};
use super::{Diagnostics, utils::*};

impl<'a> Consumable<'a> for Statement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // statement ::=
        //   { attribute_instance } blocking_assignment ;
        //   | { attribute_instance } case_statement
        //   | { attribute_instance } conditional_statement
        //   | { attribute_instance } disable_statement
        //   | { attribute_instance } event_trigger
        //   | { attribute_instance } loop_statement
        //   | { attribute_instance } nonblocking_assignment ;
        //   | { attribute_instance } par_block
        //   | { attribute_instance } procedural_continuous_assignments ;
        //   | { attribute_instance } procedural_timing_control_statement
        //   | { attribute_instance } seq_block
        //   | { attribute_instance } system_task_enable
        //   | { attribute_instance } task_enable
        //   | { attribute_instance } wait_statement

        let attr_instances = parse_zero_or_more_while_next::<AttributeInstance>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics.as_deref_mut(),
            |t| t == T::LeftParenStar,
        )?;
        let content = StatementContent::consume(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            attr_instances,
            content,
        })
    }
}

impl<'a> Consumable<'a> for StatementContent<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // statement ::=
        //   { attribute_instance } blocking_assignment ;
        //   | { attribute_instance } case_statement
        //   | { attribute_instance } conditional_statement
        //   | { attribute_instance } disable_statement
        //   | { attribute_instance } event_trigger
        //   | { attribute_instance } loop_statement
        //   | { attribute_instance } nonblocking_assignment ;
        //   | { attribute_instance } par_block
        //   | { attribute_instance } procedural_continuous_assignments ;
        //   | { attribute_instance } procedural_timing_control_statement
        //   | { attribute_instance } seq_block
        //   | { attribute_instance } system_task_enable
        //   | { attribute_instance } task_enable
        //   | { attribute_instance } wait_statement

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match peeked.kind {
            T::KeywordFork => {
                let par_block =
                    parse::<ParBlock>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::ParBlock(par_block))
            }
            T::KeywordBegin => {
                let seq_block =
                    parse::<SeqBlock>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::SeqBlock(seq_block))
            }
            T::Hash | T::AtSign => {
                let procedural_timing_control_statement = parse::<ProceduralTimingControlStatement>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    diagnostics.as_deref_mut(),
                )?;
                Ok(Self::ProceduralTimingControlStatement(
                    procedural_timing_control_statement,
                ))
            }
            T::KeywordForever | T::KeywordRepeat | T::KeywordWhile | T::KeywordFor => {
                Ok(Self::LoopStatement(parse::<LoopStatement>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    diagnostics.as_deref_mut(),
                )?))
            }
            T::KeywordCase | T::KeywordCaseX | T::KeywordCaseZ => {
                Ok(Self::CaseStatement(parse::<CaseStatement>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    diagnostics.as_deref_mut(),
                )?))
            }
            T::KeywordIf => Ok(Self::ConditionalStatement(parse::<ConditionalStatement>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?)),
            T::DollarIdent => Ok(Self::SystemTaskEnable(parse::<SystemTaskEnable>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?)),
            T::KeywordWait => Ok(Self::WaitStatement(parse::<WaitStatement>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?)),
            T::DashGreaterThan => Ok(Self::EventTrigger(parse::<EventTrigger>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?)),
            T::Ident => {
                // Peek past the hierarchical_identifier / lvalue.

                let start_offset = tkw.offset;
                tkw.offset += 1;

                loop {
                    while tkw.next_if_equals(T::LeftBrace) {
                        let Some(corresponding_brace) = tkw.find_next_same_depth(T::RightBrace)
                        else {
                            if let Some(d) = diagnostics {
                                d.no_corresponding(tkw.offset - 1, T::RightBrace);
                            }
                            return Err(());
                        };

                        tkw.offset = corresponding_brace + 1;
                    }

                    if *tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?.kind != T::Dot {
                        break;
                    }

                    tkw.offset += 1;
                    tkw.next_expect(T::Ident, diagnostics.as_deref_mut())?;
                }

                let next_offset = tkw.offset;
                tkw.offset = start_offset;

                match *tkw.try_get(next_offset, diagnostics.as_deref_mut())?.kind {
                    T::LeftParen | T::Semicolon => {
                        let task_enable =
                            parse::<TaskEnable>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                        Ok(Self::TaskEnable(task_enable))
                    }
                    T::Equals => {
                        let ba = parse::<BlockingAssignment>(
                            tkw,
                            sc,
                            arenas,
                            ast,
                            diagnostics.as_deref_mut(),
                        )?;
                        tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                        Ok(Self::BlockingAssignment(ba))
                    }
                    T::LessThanEquals => {
                        let nba = parse::<NonBlockingAssignment>(
                            tkw,
                            sc,
                            arenas,
                            ast,
                            diagnostics.as_deref_mut(),
                        )?;
                        tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                        Ok(Self::NonBlockingAssignment(nba))
                    }
                    _ => {
                        if let Some(d) = diagnostics {
                            d.incomplete(tkw.offset, "statement");
                        }
                        Err(())
                    }
                }
            }
            T::LeftBracket => {
                tkw.offset += 1;
                let Some(end) = tkw.find_next_same_depth(T::RightBracket) else {
                    if let Some(d) = diagnostics {
                        d.no_corresponding(tkw.offset - 1, T::RightBracket);
                    }
                    return Err(());
                };
                tkw.offset -= 1;

                match *tkw.try_get(end + 1, diagnostics.as_deref_mut())?.kind {
                    T::LessThanEquals => {
                        let nba = parse::<NonBlockingAssignment>(
                            tkw,
                            sc,
                            arenas,
                            ast,
                            diagnostics.as_deref_mut(),
                        )?;
                        tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                        Ok(Self::NonBlockingAssignment(nba))
                    }
                    T::Equals => {
                        let ba = parse::<BlockingAssignment>(
                            tkw,
                            sc,
                            arenas,
                            ast,
                            diagnostics.as_deref_mut(),
                        )?;
                        tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                        Ok(Self::BlockingAssignment(ba))
                    }
                    _ => {
                        if let Some(d) = diagnostics {
                            d.incomplete(tkw.offset, "statement");
                        }
                        Err(())
                    }
                }
            }
            T::KeywordEnd => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, T::KeywordEnd);
                }
                Err(())
            }
            _ => {
                if let Some(d) = diagnostics {
                    d.incomplete(tkw.offset, "statement");
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for NetLValue<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 506
        // net_lvalue ::=
        //   hierarchical_net_identifier [ { [ constant_expression ] } [ constant_range_expression ] ]
        // | { net_lvalue { , net_lvalue } }

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match *peeked.kind {
            T::Ident => Ok(Self(AstIdRange::single(parse::<NetLValueFlat>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?))),
            T::LeftBracket => {
                tkw.offset += 1;
                // @Incomplete: This actually allows recursive variable_lvalue.
                let lvalues = parse_one_or_more_delimited::<NetLValueFlat>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    T::Comma,
                    diagnostics.as_deref_mut(),
                )?;
                tkw.next_expect(T::RightBracket, diagnostics.as_deref_mut())?;
                Ok(Self(lvalues))
            }
            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, t);
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for NetLValueFlat<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 506
        // net_lvalue ::=
        //   hierarchical_net_identifier [ { [ constant_expression ] } [ constant_range_expression ] ]
        // | { net_lvalue { , net_lvalue } }
        let ident = HIdent::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let mut constant_range_expression = None;
        let mut items = Vec::new();
        let mut spans = Vec::new();

        while tkw.next_if_equals(T::LeftBrace) {
            let start = tkw.offset;
            let item = ConstantExpr::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            let end = tkw.offset;
            let token_range = TokenRange { start, end };

            if tkw.next_if_equals(T::RightBrace) {
                items.push(item);
                spans.push(token_range);
                continue;
            }

            let fst = push(arenas, ast, item, token_range);
            let kind = match *tkw.try_next(diagnostics.as_deref_mut())?.kind {
                T::Colon => BitSliceKind::MsbLsb,
                T::PlusColon => BitSliceKind::PlusWidth,
                T::MinusColon => BitSliceKind::MinusWidth,
                t => {
                    if let Some(d) = diagnostics {
                        d.unexpected_token(tkw.offset - 1, t);
                    }
                    return Err(());
                }
            };
            let snd = parse::<ConstantExpr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

            constant_range_expression = Some(push(
                arenas,
                ast,
                ConstantBitSlice { kind, fst, snd },
                TokenRange {
                    start,
                    end: tkw.offset,
                },
            ));
            tkw.next_expect(T::RightBrace, diagnostics.as_deref_mut())?;

            break;
        }

        let loc = arenas.add_tr_range(spans);
        let ptr_range = ast.extend(items);
        let constant_exprs = AstIdRange {
            node: ptr_range,
            loc,
        };

        Ok(Self {
            ident,
            constant_exprs,
            constant_range_expression,
        })
    }
}

impl<'a> Consumable<'a> for VariableLValue<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 506
        // variable_lvalue ::=
        //   hierarchical_variable_identifier [ { [ expression ] } [ range_expression ] ]
        //   | { variable_lvalue { , variable_lvalue } }

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match *peeked.kind {
            T::Ident => Ok(Self(AstIdRange::single(parse::<VariableLValueFlat>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?))),
            T::LeftBracket => {
                tkw.offset += 1;
                // @Incomplete: This actually allows recursive variable_lvalue.
                let lvalues = parse_one_or_more_delimited::<VariableLValueFlat>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    T::Comma,
                    diagnostics.as_deref_mut(),
                )?;
                tkw.next_expect(T::RightBracket, diagnostics.as_deref_mut())?;
                Ok(Self(lvalues))
            }
            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, t);
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for VariableLValueFlat<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 506
        // variable_lvalue ::=
        //   hierarchical_variable_identifier [ { [ expression ] } [ range_expression ] ]
        //   | { variable_lvalue { , variable_lvalue } }

        let ident = HIdent::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let mut range_expression = None;
        let mut items = Vec::new();
        let mut spans = Vec::new();
        while tkw.next_if_equals(T::LeftBrace) {
            let start = tkw.offset;
            let item = Expr::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            let end = tkw.offset;
            let token_range = TokenRange { start, end };

            if tkw.next_if_equals(T::RightBrace) {
                items.push(item);
                spans.push(token_range);
                continue;
            }

            let fst = push(arenas, ast, item, token_range);
            let kind = match *tkw.try_next(diagnostics.as_deref_mut())?.kind {
                T::Colon => BitSliceKind::MsbLsb,
                T::PlusColon => BitSliceKind::PlusWidth,
                T::MinusColon => BitSliceKind::MinusWidth,
                t => {
                    if let Some(d) = diagnostics {
                        d.unexpected_token(tkw.offset - 1, t);
                    }
                    return Err(());
                }
            };
            let snd = parse::<ConstantExpr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

            range_expression = Some(push(
                arenas,
                ast,
                match kind {
                    BitSliceKind::MsbLsb => BitSlice::MsbLsb(fst.into_constant(), snd),
                    BitSliceKind::PlusWidth => BitSlice::PlusWidth(fst, snd),
                    BitSliceKind::MinusWidth => BitSlice::MinusWidth(fst, snd),
                },
                TokenRange {
                    start,
                    end: tkw.offset,
                },
            ));
            tkw.next_expect(T::RightBrace, diagnostics.as_deref_mut())?;
            break;
        }

        let loc = arenas.add_tr_range(spans);
        let ptr_range = ast.extend(items);
        let exprs = AstIdRange {
            loc,
            node: ptr_range,
        };

        Ok(Self {
            ident,
            exprs,
            range_expression,
        })
    }
}

impl<'a> Consumable<'a> for BlockingAssignment<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 497
        // blocking_assignment ::= variable_lvalue = [ delay_or_event_control ] expression

        let variable_lvalue =
            parse::<VariableLValue>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::Equals, diagnostics.as_deref_mut())?;
        let delay_or_event_control = try_parse::<DelayOrEventControl>(tkw, sc, arenas, ast);
        let expression = parse::<Expr>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            variable_lvalue,
            delay_or_event_control,
            expression,
        })
    }
}

impl<'a> Consumable<'a> for NonBlockingAssignment<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 497
        // nonblocking_assignment ::= variable_lvalue <= [ delay_or_event_control ] expression

        let variable_lvalue =
            parse::<VariableLValue>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::LessThanEquals, diagnostics.as_deref_mut())?;
        let delay_or_event_control = try_parse::<DelayOrEventControl>(tkw, sc, arenas, ast);
        let expression = parse::<Expr>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            variable_lvalue,
            delay_or_event_control,
            expression,
        })
    }
}

impl<'a> Consumable<'a> for ParBlock<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 497
        // par_block ::= fork [ : block_identifier { block_item_declaration } ] { statement } join

        tkw.next_expect(T::KeywordFork, diagnostics.as_deref_mut())?;
        let mut block = None;
        if tkw.next_if_equals(T::Colon) {
            block = Some(parse::<Block>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?);
        }
        let statements = parse_zero_or_more_while_next::<Statement>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics.as_deref_mut(),
            |t| t != T::KeywordJoin,
        )?;
        tkw.next_expect(T::KeywordJoin, diagnostics)?;

        Ok(Self { block, statements })
    }
}

impl<'a> Consumable<'a> for SeqBlock<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // seq_block ::= begin [ : block_identifier { block_item_declaration } ] { statement } end

        tkw.next_expect(T::KeywordBegin, diagnostics.as_deref_mut())?;
        let mut block = None;
        if tkw.next_if_equals(T::Colon) {
            block = Some(parse::<Block>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?);
        }
        let statements = parse_zero_or_more_while_next::<Statement>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics.as_deref_mut(),
            |t| t != T::KeywordEnd,
        )?;
        tkw.next_expect(T::KeywordEnd, diagnostics)?;

        Ok(Self { block, statements })
    }
}

impl<'a> Consumable<'a> for Block<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // block_identifier { block_item_declaration }

        let block_identifier =
            item_parse::<Identifier>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let block_item_decls = parse_zero_or_more_while_next::<BlockItemDeclaration>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics,
            |t| {
                matches!(
                    t,
                    T::KeywordReg
                        | T::KeywordInteger
                        | T::KeywordTime
                        | T::KeywordReal
                        | T::KeywordRealtime
                        | T::KeywordEvent
                        | T::KeywordLocalParam
                        | T::KeywordParameter
                )
            },
        )?;

        Ok(Self {
            block_identifier,
            block_item_decls,
        })
    }
}

impl<'a> Consumable<'a> for DelayOrEventControl<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // delay_or_event_control ::=
        //   delay_control
        //   | event_control
        //   | repeat ( expression ) event_control

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match *peeked.kind {
            T::Hash => {
                let delay_control =
                    parse::<DelayControl>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::DelayControl(delay_control))
            }
            T::AtSign => {
                let event_control =
                    parse::<EventControl>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::EventControl(event_control))
            }
            T::KeywordRepeat => {
                if let Some(d) = diagnostics {
                    d.incomplete(tkw.offset, "delay_or_event_control repeat");
                }
                Err(())
            }
            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, t);
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for DelayControl<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // delay_control ::=
        //   # delay_value
        // | # ( mintypmax_expression )

        tkw.next_expect(T::Hash, diagnostics.as_deref_mut())?;

        if tkw.next_if_equals(T::LeftParen) {
            let mintypmax =
                parse::<MinTypMaxExpression>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
            Ok(Self::MinTypMax(mintypmax))
        } else {
            let delay_value = parse::<DelayValue>(tkw, sc, arenas, ast, diagnostics)?;
            Ok(Self::DelayValue(delay_value))
        }
    }
}

impl<'a> Consumable<'a> for Delay3<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 491
        // delay3 ::=
        //   # delay_value
        // | # ( mintypmax_expression [ , mintypmax_expression [ , mintypmax_expression ] ] )

        tkw.next_expect(T::Hash, diagnostics.as_deref_mut())?;

        if tkw.next_if_equals(T::LeftParen) {
            let fst =
                parse::<MinTypMaxExpression>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

            if tkw.next_if_equals(T::RightParen) {
                return Ok(Self::Single(fst));
            }

            tkw.next_expect(T::Comma, diagnostics.as_deref_mut())?;
            let snd =
                parse::<MinTypMaxExpression>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

            if tkw.next_if_equals(T::RightParen) {
                return Ok(Self::Double(fst, snd));
            }

            tkw.next_expect(T::Comma, diagnostics.as_deref_mut())?;
            let trd =
                parse::<MinTypMaxExpression>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;

            Ok(Self::Triple(fst, snd, trd))
        } else {
            Ok(Self::Value(parse::<DelayValue>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics,
            )?))
        }
    }
}

impl<'a> Consumable<'a> for Delay2<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 491
        // delay2 ::=
        //   # delay_value
        // | # ( mintypmax_expression [ , mintypmax_expression ] )

        tkw.next_expect(T::Hash, diagnostics.as_deref_mut())?;

        if tkw.next_if_equals(T::LeftParen) {
            let lhs =
                parse::<MinTypMaxExpression>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            let mut rhs = None;
            if tkw.next_if_equals(T::Comma) {
                rhs = Some(parse::<MinTypMaxExpression>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    diagnostics.as_deref_mut(),
                )?);
            }

            tkw.next_expect(T::RightParen, diagnostics)?;

            Ok(Self::Tuple(lhs, rhs))
        } else {
            Ok(Self::Value(parse::<DelayValue>(
                tkw,
                sc,
                arenas,
                ast,
                diagnostics,
            )?))
        }
    }
}

impl<'a> Consumable<'a> for DelayValue {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 491
        // delay_value ::=
        //   unsigned_number
        // | real_number
        // | identifier

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match peeked.kind {
            T::Decimal => {
                let decimal =
                    DecimalRef::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::UnsignedNumber(decimal))
            }
            T::Real => {
                let real = f64::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::RealNumber(real))
            }
            T::Ident => {
                let ident = Identifier::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::Identifier(ident))
            }
            _ => {
                if let Some(d) = diagnostics {
                    d.incomplete(tkw.offset, "delay_value");
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for MinTypMaxExpression<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 505
        // mintypmax_expression ::=
        //   expression
        // | expression : expression : expression

        let min_typical = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        if tkw.next_if_equals(T::Colon) {
            let typical = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            tkw.next_expect(T::Colon, diagnostics.as_deref_mut())?;
            let max = parse::<Expr>(tkw, sc, arenas, ast, diagnostics)?;

            Ok(Self {
                typical,
                min_max: Some((min_typical, max)),
            })
        } else {
            Ok(Self {
                typical: min_typical,
                min_max: None,
            })
        }
    }
}

impl<'a> Consumable<'a> for EventTrigger<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // event_trigger ::= -> hierarchical_event_identifier { [ expression ] } ;

        #[derive(Clone, Copy)]
        #[repr(transparent)]
        struct BracedExpr<'a>(Expr<'a>);
        impl<'a> Consumable<'a> for BracedExpr<'a> {
            fn consume(
                tkw: &mut TokenWalker<'_>,
                sc: &mut ParserScratches<'a>,
                arenas: &mut AstArenas,
                ast: &'a Arena,
                mut diagnostics: Option<&mut Diagnostics>,
            ) -> Result<Self, ()> {
                tkw.next_expect(T::LeftBrace, diagnostics.as_deref_mut())?;
                let expr = Expr::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::RightBrace, diagnostics)?;

                Ok(Self(expr))
            }
        }

        tkw.next_expect(T::DashGreaterThan, diagnostics.as_deref_mut())?;
        let ident = parse::<HIdent>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let exprs = parse_zero_or_more_while::<BracedExpr>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics.as_deref_mut(),
            |tkw| tkw.is_next_equal_to(T::LeftBrace),
        )?;
        let exprs = unsafe { exprs.transmute() };
        tkw.next_expect(T::Semicolon, diagnostics)?;

        Ok(Self { ident, exprs })
    }
}

impl<'a> Consumable<'a> for EventControl<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // event_control ::=
        //   @ hierarchical_event_identifier
        // | @ ( event_expression )
        // | @*
        // | @ (*)

        tkw.next_expect(T::AtSign, diagnostics.as_deref_mut())?;
        if tkw.next_if_equals(T::Star) || tkw.next_if_equals(T::LeftParenStarRightParen) {
            return Ok(Self::Star);
        }
        if tkw.is_next_equal_to(T::Ident) {
            let ident = item_parse::<HIdent>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
            let node = ast.add(Expr::Ident(ident.item, AstIdRange::default(), None));
            let node = AstId {
                node,
                loc: ident.loc,
            };
            let expr = ast.add(EventExpressionPrimary::Expression(node));
            let expr = AstId {
                node: expr,
                loc: ident.loc,
            };
            return Ok(Self::EventExpression(EventExpression(AstIdRange::single(
                expr,
            ))));
        }
        tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
        let event_expression =
            EventExpression::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::RightParen, diagnostics)?;

        Ok(Self::EventExpression(event_expression))
    }
}

impl<'a> Consumable<'a> for EventExpressionPrimary<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // event_expression ::=
        //   expression
        // | posedge expression
        // | negedge expression
        // | event_expression or event_expression
        // | event_expression, event_expression

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        Ok(match peeked.kind {
            T::KeywordPosedge => {
                tkw.offset += 1;
                let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Self::Posedge(expr)
            }
            T::KeywordNegedge => {
                tkw.offset += 1;
                let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Self::Negedge(expr)
            }
            _ => {
                let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics)?;
                Self::Expression(expr)
            }
        })
    }
}

impl<'a> Consumable<'a> for EventExpression<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // event_expression ::=
        //   expression
        // | posedge expression
        // | negedge expression
        // | event_expression or event_expression
        // | event_expression, event_expression

        parse_one_or_more_delimited_one_of::<EventExpressionPrimary>(
            tkw,
            sc,
            arenas,
            ast,
            &[T::KeywordOr, T::Comma],
            diagnostics,
        )
        .map(Self)
    }
}

impl<'a> Consumable<'a> for ProceduralTimingControl<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // procedural_timing_control ::=
        //   delay_control
        // | event_control

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        match *peeked.kind {
            T::Hash => {
                let delay_control =
                    parse::<DelayControl>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::DelayControl(delay_control))
            }
            T::AtSign => {
                let event_control =
                    parse::<EventControl>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                Ok(Self::EventControl(event_control))
            }
            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, t);
                }
                Err(())
            }
        }
    }
}

impl<'a> Consumable<'a> for SystemTaskEnable<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // system_task_enable ::= system_task_identifier [ ( [ expression ] { , [ expression ] } ) ] ;

        let system_task_identifier =
            item_parse::<SystemTaskIdentifier>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let mut expressions = AstIdRange::default();
        if tkw.next_if_equals(T::LeftParen) {
            if !tkw.next_if_equals(T::RightParen) {
                let mut items = Vec::new();
                let mut spans = Vec::new();

                loop {
                    if tkw.next_if_equals(T::Comma) {
                        items.push(None);
                        spans.push(TokenRange::at(tkw.offset));
                        continue;
                    }

                    let start = tkw.offset;
                    let item = Expr::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                    let token_range = TokenRange {
                        start,
                        end: tkw.offset,
                    };
                    items.push(Some(item));
                    spans.push(token_range);

                    if tkw.next_if_equals(T::RightParen) {
                        break;
                    }
                    tkw.next_expect(T::Comma, diagnostics.as_deref_mut())?;
                }

                let items = ast.extend(items);
                let loc = arenas.add_tr_range(spans);
                expressions = AstIdRange { node: items, loc };
            }
        }
        tkw.next_expect(T::Semicolon, diagnostics)?;

        Ok(Self {
            system_task_identifier,
            expressions,
        })
    }
}

impl<'a> Consumable<'a> for SystemTaskIdentifier {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        _sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        _ast: &'a Arena,
        diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;
        let t = tkw.next_expect(T::DollarIdent, diagnostics)?;
        let (span, file) = (*t.span, *t.file);
        let content = &tkw.content(file)[span.start() + 1..span.end()];
        let ident_id = arenas.ident_table.get_or_insert(content);
        Ok(Self(ident_id))
    }
}

impl<'a> Consumable<'a> for VariableAssignment<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 497
        // variable_assignment ::= variable_lvalue = expression

        let lvalue = parse::<VariableLValue>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::Equals, diagnostics.as_deref_mut())?;
        let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self { lvalue, expr })
    }
}

impl<'a> Consumable<'a> for LoopStatement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 497
        // variable_assignment ::= variable_lvalue = expression

        let peeked = tkw.try_get(tkw.offset, diagnostics.as_deref_mut())?;
        let variant = match *peeked.kind {
            T::KeywordForever => {
                tkw.offset += 1;
                LoopStatementVariant::Forever
            }
            T::KeywordRepeat => {
                tkw.offset += 1;
                tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
                let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
                LoopStatementVariant::Repeat(expr)
            }
            T::KeywordWhile => {
                tkw.offset += 1;
                tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
                let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
                LoopStatementVariant::While(expr)
            }
            T::KeywordFor => {
                tkw.offset += 1;
                tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
                let initialization =
                    parse::<VariableAssignment>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                let condition = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::Semicolon, diagnostics.as_deref_mut())?;
                let step =
                    parse::<VariableAssignment>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
                LoopStatementVariant::For(initialization, condition, step)
            }

            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset, t);
                }
                return Err(());
            }
        };

        let statement = parse::<Statement>(tkw, sc, arenas, ast, diagnostics)?;
        Ok(Self { variant, statement })
    }
}

impl<'a> Consumable<'a> for CaseStatement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // case_statement ::=
        //   case ( expression )  case_item { case_item } endcase
        // | casez ( expression ) case_item { case_item } endcase
        // | casex ( expression ) case_item { case_item } endcase

        let t = tkw.try_next(diagnostics.as_deref_mut())?;
        let variant = match *t.kind {
            T::KeywordCase => CaseStatementVariant::Case,
            T::KeywordCaseX => CaseStatementVariant::CaseX,
            T::KeywordCaseZ => CaseStatementVariant::CaseZ,
            t => {
                if let Some(d) = diagnostics {
                    d.unexpected_token(tkw.offset - 1, t);
                }
                return Err(());
            }
        };

        tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
        let expr = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;

        let items = parse_one_or_more_while_next::<CaseItem>(
            tkw,
            sc,
            arenas,
            ast,
            diagnostics.as_deref_mut(),
            |t| t != T::KeywordEndCase,
        )?;
        tkw.next_expect(T::KeywordEndCase, diagnostics)?;

        Ok(Self {
            variant,
            expr,
            items,
        })
    }
}

impl<'a> Consumable<'a> for CaseItem<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // case_item ::=
        //   expression { , expression } : statement_or_null
        // | default [ : ] statement_or_null

        let start = tkw.offset;
        let (token_range, pattern) = if tkw.next_if_equals(T::KeywordDefault) {
            let token_range = TokenRange {
                start,
                end: tkw.offset,
            };
            tkw.next_if_equals(T::Colon);
            (token_range, CaseItemPattern::Default)
        } else {
            let Some(colon_offset) = tkw.find_next_same_depth(T::Colon) else {
                if let Some(d) = diagnostics {
                    d.no_corresponding(tkw.offset, T::Colon);
                }
                return Err(());
            };
            let mut expressions_tkw = tkw.end_at(colon_offset);
            let expressions = parse_one_or_more_delimited::<Expr>(
                &mut expressions_tkw,
                sc,
                arenas,
                ast,
                T::Comma,
                diagnostics.as_deref_mut(),
            )?;
            let token_range = TokenRange {
                start,
                end: expressions_tkw.offset,
            };
            tkw.offset = colon_offset + 1;
            (token_range, CaseItemPattern::Expressions(expressions))
        };
        let loc = arenas.spans.len();
        arenas.spans.push(token_range);
        let pattern = AstItem { item: pattern, loc };
        let statement_or_null = parse::<StatementOrNull>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            pattern,
            statement_or_null,
        })
    }
}

impl<'a> Consumable<'a> for StatementOrNull<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 498
        // statement_or_null ::= statement | { attribute_instance } ;

        let start = tkw.offset;
        while tkw.is_next_equal_to(T::LeftParenStar) {
            AttributeInstance::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        }
        // @Performance: Remove consumed data from the arenas afterwards.

        if tkw.is_next_equal_to(T::Semicolon) {
            let end = tkw.offset;
            tkw.offset = start;
            let attr_instances = parse_zero_or_more::<AttributeInstance>(
                &mut tkw.end_at(end),
                sc,
                arenas,
                ast,
                diagnostics.as_deref_mut(),
            )?;
            tkw.offset = end + 1;
            return Ok(Self::Attribute(attr_instances));
        }

        tkw.offset = start;
        let statement = parse::<Statement>(tkw, sc, arenas, ast, diagnostics)?;
        Ok(Self::Statement(statement))
    }
}

impl<'a> Consumable<'a> for ConditionalStatement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // conditional_statement ::
        //   if ( expression ) statement_or_null
        //   [ else statement_or_null ]
        // | if_else_if_statement
        // if_else_if_statement ::=
        //   if ( expression ) statement_or_null
        //   { else if ( expression ) statement_or_null }
        //   [ else statement_or_null ]

        let if_branch = IfBranch::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

        let mut items = Vec::new();
        let mut spans = Vec::new();
        while tkw.next_if_equals(T::KeywordElse) {
            if tkw.is_next_equal_to(T::KeywordIf) {
                let start = tkw.offset;
                let item = IfBranch::consume(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
                let token_range = TokenRange {
                    start,
                    end: tkw.offset,
                };
                items.push(item);
                spans.push(token_range);
            } else {
                let else_branch = Some(parse::<StatementOrNull>(
                    tkw,
                    sc,
                    arenas,
                    ast,
                    diagnostics.as_deref_mut(),
                )?);
                let loc = arenas.add_tr_range(spans);
                let node = ast.extend(items);
                let else_ifs = AstIdRange { node, loc };
                return Ok(Self {
                    if_branch,
                    else_ifs,
                    else_branch,
                });
            }
        }

        let loc = arenas.add_tr_range(spans);
        let node = ast.extend(items);
        let else_ifs = AstIdRange { node, loc };
        Ok(Self {
            if_branch,
            else_ifs,
            else_branch: None,
        })
    }
}

impl<'a> Consumable<'a> for IfBranch<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        tkw.next_expect(T::KeywordIf, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
        let condition = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
        let statement = parse::<StatementOrNull>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            condition,
            statement,
        })
    }
}

impl<'a> Consumable<'a> for ProceduralTimingControlStatement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // procedural_timing_control_statement ::= procedural_timing_control statement_or_null

        let procedural_timing_control =
            parse::<ProceduralTimingControl>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;
        let statement_or_null = parse::<StatementOrNull>(tkw, sc, arenas, ast, diagnostics)?;

        Ok(Self {
            procedural_timing_control,
            statement_or_null,
        })
    }
}

impl<'a> Consumable<'a> for TaskEnable<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // task_enable ::= hierarchical_task_identifier [ ( expression { , expression } ) ] ;

        let ident = item_parse::<Identifier>(tkw, sc, arenas, ast, diagnostics.as_deref_mut())?;

        let mut exprs = AstIdRange::default();
        if tkw.next_if_equals(T::LeftParen) {
            exprs = parse_one_or_more_delimited::<Expr>(
                tkw,
                sc,
                arenas,
                ast,
                T::Comma,
                diagnostics.as_deref_mut(),
            )?;
            tkw.next_expect(T::RightParen, diagnostics.as_deref_mut())?;
        }
        tkw.next_expect(T::Semicolon, diagnostics)?;

        Ok(Self { ident, exprs })
    }
}

impl<'a> Consumable<'a> for WaitStatement<'a> {
    fn consume(
        tkw: &mut TokenWalker<'_>,
        sc: &mut ParserScratches<'a>,
        arenas: &mut AstArenas,
        ast: &'a Arena,
        mut diagnostics: Option<&mut Diagnostics>,
    ) -> Result<Self, ()> {
        use Token as T;

        // IEEE Std 1364-2005 (Revision of IEEE Std 1364-2001) p. 499
        // wait_statement ::= wait ( expression ) statement_or_null

        tkw.next_expect(T::KeywordWait, diagnostics.as_deref_mut())?;
        tkw.next_expect(T::LeftParen, diagnostics.as_deref_mut())?;
        let Some(end) = tkw.find_next_same_depth(T::RightParen) else {
            if let Some(d) = diagnostics {
                d.no_corresponding(tkw.offset - 1, T::RightParen);
            }
            return Err(());
        };

        let expression = parse::<Expr>(tkw, sc, arenas, ast, diagnostics.as_deref_mut());
        let expression_end = tkw.offset;
        tkw.offset = end + 1;
        let statement_or_null =
            parse::<StatementOrNull>(tkw, sc, arenas, ast, diagnostics.as_deref_mut());

        if end != expression_end {
            if let Some(d) = diagnostics {
                d.leftover_tokens(TokenRange {
                    start: expression_end,
                    end,
                })
            }
            return Err(());
        }

        let (expression, statement_or_null) = (expression?, statement_or_null?);

        Ok(Self {
            expression,
            statement_or_null,
        })
    }
}
