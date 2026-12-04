use std::fmt;

use vogls_bits::SixBitSize;
use vogls_bits::arithmetic::{fv_bitwise_and_elem, fv_bitwise_or_elem, fv_bitwise_xor_elem};
use vogls_bits::shift::{
    fv_logical_shift_left, fv_logical_shift_right, fv_shift_arith_right, tv_shift_arith_right,
};
use vogls_ir::{LogicMode, SCALAR_VSIZE};
use vogls_runtime::RuntimeState;

use super::reg::{Reg, RegInfo, Regs};
use super::{
    Bytecode, BytecodeEncoder, BytecodeInstruction, BytecodeListeners, BytecodeOpcode, ColdContext,
    Schedule, SignedImmediate, write_padded_mnemonic,
};

pub struct IType {
    pub rd: Reg,
    pub rs: Reg,
    pub size: SixBitSize,
    pub imm10: SignedImmediate<10>,
}
pub struct ITypeTvSelect {
    pub rd: Reg,
    pub rcond: Reg,
    pub rs: Reg,
    pub size: SixBitSize,
    pub imm6: SignedImmediate<6>,
}
pub struct ITypeFvSelect {
    pub rd: Reg,
    pub rcond: Reg,
    pub rs: Reg,
    pub size: SixBitSize,
    pub spc_imm3: SignedImmediate<3>,
    pub val_imm3: SignedImmediate<3>,
}

pub struct TvAndi(pub IType);
pub struct TvOri(pub IType);
pub struct TvXori(pub IType);
pub struct TvAddi(pub IType);
pub struct TvSubi(pub IType);
pub struct TvMuli(pub IType);
pub struct TvRevSubi(pub IType);
pub struct TvMini(pub IType);
pub struct TvMaxi(pub IType);
pub struct TvUleqi(pub IType);
pub struct TvUgeqi(pub IType);
pub struct TvCeqi(pub IType);
pub struct TvCnei(pub IType);
pub struct TvSlli(pub IType);
pub struct TvSlri(pub IType);
pub struct TvSari(pub IType);

pub struct FvAndi(pub IType);
pub struct FvOri(pub IType);
pub struct FvXori(pub IType);
pub struct FvAddi(pub IType);
pub struct FvSubi(pub IType);
pub struct FvMuli(pub IType);
pub struct FvRevSubi(pub IType);
pub struct FvMini(pub IType);
pub struct FvMaxi(pub IType);
pub struct FvUleqi(pub IType);
pub struct FvUgeqi(pub IType);
pub struct FvCeqi(pub IType);
pub struct FvCnei(pub IType);
pub struct FvBitwiseCeqi(pub IType);
pub struct FvSlli(pub IType);
pub struct FvSlri(pub IType);
pub struct FvSari(pub IType);

pub struct TvSelectITrue(pub ITypeTvSelect);
pub struct TvSelectIFalse(pub ITypeTvSelect);
pub struct FvSelectITrue(pub ITypeFvSelect);
pub struct FvSelectIFalse(pub ITypeFvSelect);

impl IType {
    #[inline(always)]
    fn extract(c: Bytecode) -> Self {
        let v = c.0;
        Self {
            rd: Reg::new_masked(v >> 8),
            rs: Reg::new_masked(v >> 12),
            size: SixBitSize::new_masked(v >> 16),
            imm10: SignedImmediate::new_shifted(v, 22),
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rd as u32) << 8)
                | ((self.rs as u32) << 12)
                | (self.size.encode() << 16)
                | (self.imm10.encode() << 22),
        )
    }
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            rd,
            rs,
            imm10,
            size,
        } = self;
        write!(f, "{rd}, {rs}, {imm10}, |{size}|")
    }
}

impl ITypeTvSelect {
    #[inline(always)]
    fn extract(c: Bytecode) -> Self {
        let v = c.0;
        Self {
            rd: Reg::new_masked(v >> 8),
            rcond: Reg::new_masked(v >> 12),
            rs: Reg::new_masked(v >> 16),
            size: SixBitSize::new_masked(v >> 20),
            imm6: SignedImmediate::new_shifted(v, 26),
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rd as u32) << 8)
                | ((self.rcond as u32) << 12)
                | ((self.rs as u32) << 16)
                | (self.size.encode() << 20)
                | (self.imm6.encode() << 26),
        )
    }

    fn source_operands(&self, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register("rs", self.rs, LogicMode::TwoValue, Some(self.size.into())),
            RegInfo::register("rcond", self.rcond, LogicMode::TwoValue, Some(SCALAR_VSIZE)),
        ]);
    }

    fn dest_operands(&self, operands: &mut Vec<RegInfo>) {
        operands.push(RegInfo::register(
            "rd",
            self.rd,
            LogicMode::TwoValue,
            Some(self.size.into()),
        ));
    }
}
impl ITypeFvSelect {
    #[inline(always)]
    fn extract(c: Bytecode) -> Self {
        let v = c.0;
        Self {
            rd: Reg::new_masked(v >> 8),
            rcond: Reg::new_masked(v >> 12),
            rs: Reg::new_masked(v >> 16),
            size: SixBitSize::new_masked(v >> 20),
            spc_imm3: SignedImmediate::new_shifted(v << 3, 29),
            val_imm3: SignedImmediate::new_shifted(v, 29),
        }
    }
    #[inline(always)]
    fn encode(&self, opcode: BytecodeOpcode) -> Bytecode {
        Bytecode(
            opcode as u32
                | ((self.rd as u32) << 8)
                | ((self.rcond as u32) << 12)
                | ((self.rs as u32) << 16)
                | (self.size.encode() << 20)
                | (self.spc_imm3.encode() << 26)
                | (self.val_imm3.encode() << 29),
        )
    }

    fn source_operands(&self, operands: &mut Vec<RegInfo>) {
        operands.extend([
            RegInfo::register("rs", self.rs, LogicMode::FourValue, Some(self.size.into())),
            RegInfo::register("rcond", self.rcond, LogicMode::TwoValue, Some(SCALAR_VSIZE)),
        ]);
    }

    fn dest_operands(&self, operands: &mut Vec<RegInfo>) {
        operands.push(RegInfo::register(
            "rd",
            self.rd,
            LogicMode::FourValue,
            Some(self.size.into()),
        ));
    }
}

macro_rules! impl_bitwise {
    ($variant:ident, $mnemonic:literal, $rd_mode:ident, $rs_mode:ident) => {
        #[inline(always)]
        fn extract(v: Bytecode) -> Self {
            debug_assert_eq!(v.opcode(), BytecodeOpcode::$variant as u8);
            Self(IType::extract(v))
        }
        fn encode(&self) -> Bytecode {
            self.0.encode(BytecodeOpcode::$variant)
        }
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write_padded_mnemonic(f, $mnemonic)?;
            self.0.fmt(f)
        }
        fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
            operands.push(RegInfo::register(
                "rs",
                self.0.rs,
                LogicMode::$rs_mode,
                Some(self.0.size.into()),
            ));
        }
        fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
            operands.push(RegInfo::register(
                "rd",
                self.0.rd,
                LogicMode::$rd_mode,
                Some(self.0.size.into()),
            ));
        }
    };
}

impl BytecodeInstruction for TvAndi {
    impl_bitwise!(TvAndi, "tv.andi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs] & i64::from(imm10.0) as u64);
    }
}
impl BytecodeInstruction for TvOri {
    impl_bitwise!(TvOri, "tv.ori", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs] | i64::from(imm10.0) as u64);
    }
}
impl BytecodeInstruction for TvXori {
    impl_bitwise!(TvXori, "tv.xori", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs] ^ i64::from(imm10.0) as u64);
    }
}
impl BytecodeInstruction for TvAddi {
    impl_bitwise!(TvAddi, "tv.addi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs].wrapping_add(size.mask(i64::from(imm10.0) as u64)));
    }
}
impl BytecodeInstruction for TvSubi {
    impl_bitwise!(TvSubi, "tv.subi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs].wrapping_sub(size.mask(i64::from(imm10.0) as u64)));
    }
}
impl BytecodeInstruction for TvRevSubi {
    impl_bitwise!(TvRevSubi, "tv.revsubi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(size.mask(i64::from(imm10.0) as u64).wrapping_sub(regs[rs]));
    }
}
impl BytecodeInstruction for TvMuli {
    impl_bitwise!(TvMuli, "tv.muli", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs].wrapping_mul(size.mask(i64::from(imm10.0) as u64)));
    }
}
impl BytecodeInstruction for TvMini {
    impl_bitwise!(TvMini, "tv.mini", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = regs[rs].min(size.mask(i64::from(imm10.0) as u64));
    }
}
impl BytecodeInstruction for TvMaxi {
    impl_bitwise!(TvMaxi, "tv.maxi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = regs[rs].max(size.mask(i64::from(imm10.0) as u64));
    }
}
impl BytecodeInstruction for TvUleqi {
    impl_bitwise!(TvUleqi, "tv.uleqi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        regs[rd] = u64::from(regs[rs] <= imm);
    }
}
impl BytecodeInstruction for TvUgeqi {
    impl_bitwise!(TvUgeqi, "tv.ugeqi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        regs[rd] = u64::from(regs[rs] >= imm);
    }
}
impl BytecodeInstruction for TvCeqi {
    impl_bitwise!(TvCeqi, "tv.ceqi", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = u64::from(regs[rs] == size.mask(i64::from(imm10.0) as u64));
    }
}
impl BytecodeInstruction for TvCnei {
    impl_bitwise!(TvCnei, "tv.cnei", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = u64::from(regs[rs] != size.mask(i64::from(imm10.0) as u64));
    }
}
impl BytecodeInstruction for TvSlli {
    impl_bitwise!(TvSlli, "tv.slli", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs].unbounded_shl(imm10.get_unsigned()));
    }
}
impl BytecodeInstruction for TvSlri {
    impl_bitwise!(TvSlri, "tv.slri", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        regs[rd] = size.mask(regs[rs].unbounded_shr(imm10.get_unsigned()));
    }
}
impl BytecodeInstruction for TvSari {
    impl_bitwise!(TvSari, "tv.sari", TwoValue, TwoValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;

        let src = regs[rs];
        let shmt = imm10.get_unsigned();
        let out = tv_shift_arith_right(src, shmt, size.to_vector_size());
        regs[rd] = out;
    }
}
impl BytecodeInstruction for FvAndi {
    impl_bitwise!(FvAndi, "fv.andi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        (regs[rd_spc], regs[rd_val]) =
            fv_bitwise_and_elem(regs[rs_spc], regs[rs_val], size.mask(u64::MAX), imm);
    }
}
impl BytecodeInstruction for FvOri {
    impl_bitwise!(FvOri, "fv.ori", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        (regs[rd_spc], regs[rd_val]) =
            fv_bitwise_or_elem(regs[rs_spc], regs[rs_val], size.mask(u64::MAX), imm);
    }
}
impl BytecodeInstruction for FvXori {
    impl_bitwise!(FvXori, "fv.xori", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        (regs[rd_spc], regs[rd_val]) =
            fv_bitwise_xor_elem(regs[rs_spc], regs[rs_val], size.mask(u64::MAX), imm);
    }
}
impl BytecodeInstruction for FvAddi {
    impl_bitwise!(FvAddi, "fv.addi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = mask & regs[rs_val].wrapping_add(imm);
        }
    }
}
impl BytecodeInstruction for FvSubi {
    impl_bitwise!(FvSubi, "fv.subi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = mask & regs[rs_val].wrapping_sub(imm);
        }
    }
}
impl BytecodeInstruction for FvMuli {
    impl_bitwise!(FvMuli, "fv.muli", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = mask & regs[rs_val].wrapping_mul(imm);
        }
    }
}
impl BytecodeInstruction for FvRevSubi {
    impl_bitwise!(FvRevSubi, "fv.revsubi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = mask & imm.wrapping_sub(regs[rs_val]);
        }
    }
}
impl BytecodeInstruction for FvMini {
    impl_bitwise!(FvMini, "fv.mini", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = imm.min(regs[rs_val]);
        }
    }
}
impl BytecodeInstruction for FvMaxi {
    impl_bitwise!(FvMaxi, "fv.maxi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = mask;
            regs[rd_val] = imm.max(regs[rs_val]);
        }
    }
}
impl BytecodeInstruction for FvUleqi {
    impl_bitwise!(FvUleqi, "fv.uleqi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = 1;
            regs[rd_val] = u64::from(regs[rs_val] <= imm);
        }
    }
}
impl BytecodeInstruction for FvUgeqi {
    impl_bitwise!(FvUgeqi, "fv.ugeqi", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let mask = size.mask(u64::MAX);
        let imm = i64::from(imm10.0) as u64 & mask;
        let (rd_spc, rd_val) = rd.to_spc_and_val();
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        if regs[rs_spc] != mask {
            regs[rd_spc] = 0;
            regs[rd_val] = 0;
        } else {
            regs[rd_spc] = 1;
            regs[rd_val] = u64::from(regs[rs_val] >= imm);
        }
    }
}
impl BytecodeInstruction for FvCeqi {
    impl_bitwise!(FvCeqi, "fv.ceqi", TwoValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        regs[rd] = u64::from((regs[rs_spc] == size.mask(u64::MAX)) & (regs[rs_val] == imm));
    }
}
impl BytecodeInstruction for FvCnei {
    impl_bitwise!(FvCnei, "fv.cnei", TwoValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = size.mask(i64::from(imm10.0) as u64);
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        regs[rd] = u64::from((regs[rs_spc] != size.mask(u64::MAX)) | (regs[rs_val] != imm));
    }
}
impl BytecodeInstruction for FvBitwiseCeqi {
    impl_bitwise!(FvBitwiseCeqi, "fv.bitwise_ceqi", TwoValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let imm = i64::from(imm10.0) as u64;
        let (rs_spc, rs_val) = rs.to_spc_and_val();
        regs[rd] = size.mask((regs[rs_spc] ^ !size.mask(u64::MAX)) & (regs[rs_val] ^ !imm));
    }
}
impl BytecodeInstruction for FvSlli {
    impl_bitwise!(FvSlli, "fv.slli", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let (rdspc, rdval) = rd.to_spc_and_val();
        let (rsspc, rsval) = rs.to_spc_and_val();
        let shift = imm10.get_unsigned();
        (regs[rdspc], regs[rdval]) =
            fv_logical_shift_left(regs[rsspc], regs[rsval], shift, size.into());
    }
}
impl BytecodeInstruction for FvSlri {
    impl_bitwise!(FvSlri, "fv.slri", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let (rdspc, rdval) = rd.to_spc_and_val();
        let (rsspc, rsval) = rs.to_spc_and_val();
        let shift = imm10.get_unsigned();
        (regs[rdspc], regs[rdval]) =
            fv_logical_shift_right(regs[rsspc], regs[rsval], shift, size.into());
    }
}
impl BytecodeInstruction for FvSari {
    impl_bitwise!(FvSari, "fv.sari", FourValue, FourValue);

    #[inline(always)]
    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let IType {
            rd,
            rs,
            imm10,
            size,
        } = self.0;
        let (rdspc, rdval) = rd.to_spc_and_val();
        let (rsspc, rsval) = rs.to_spc_and_val();
        (regs[rdspc], regs[rdval]) =
            fv_shift_arith_right(regs[rsspc], regs[rsval], imm10.get_unsigned(), size.into());
    }
}

impl BytecodeInstruction for TvSelectITrue {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::TvSelectITrue as u8);
        Self(ITypeTvSelect::extract(v))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::TvSelectITrue)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ITypeTvSelect {
            rd,
            rcond,
            rs,
            size,
            imm6,
        } = self.0;
        write_padded_mnemonic(f, "tv.selecti.true")?;
        write!(f, "{rd}, {rcond}, {rs}, {imm6}, |{size}|")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.source_operands(operands);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.dest_operands(operands);
    }

    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let ITypeTvSelect {
            rd,
            rcond,
            rs,
            size,
            imm6,
        } = self.0;
        let cond = regs[rcond];
        let src = regs[rs];
        let imm = size.mask(i64::from(imm6.0) as u64);
        let result = if cond == 0 { imm } else { src };
        regs[rd] = result;
    }
}
impl BytecodeInstruction for TvSelectIFalse {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::TvSelectIFalse as u8);
        Self(ITypeTvSelect::extract(v))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::TvSelectIFalse)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ITypeTvSelect {
            rd,
            rcond,
            rs,
            size,
            imm6,
        } = self.0;
        write_padded_mnemonic(f, "tv.selecti.false")?;
        write!(f, "{rd}, {rcond}, {imm6}, {rs}, |{size}|")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.source_operands(operands);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.dest_operands(operands);
    }

    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let ITypeTvSelect {
            rd,
            rcond,
            rs,
            size,
            imm6,
        } = self.0;
        let cond = regs[rcond];
        let src = regs[rs];
        let imm = size.mask(i64::from(imm6.0) as u64);
        let result = if cond == 0 { src } else { imm };
        regs[rd] = result;
    }
}
impl BytecodeInstruction for FvSelectITrue {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::FvSelectITrue as u8);
        Self(ITypeFvSelect::extract(v))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::FvSelectITrue)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ITypeFvSelect {
            rd,
            rcond,
            rs,
            size,
            spc_imm3,
            val_imm3,
        } = self.0;
        write_padded_mnemonic(f, "fv.selecti.true")?;
        write!(f, "{rd}, {rcond}, {rs}, ({spc_imm3}, {val_imm3}), |{size}|")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.source_operands(operands);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.dest_operands(operands);
    }

    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let ITypeFvSelect {
            rd,
            rcond,
            rs,
            size,
            spc_imm3,
            val_imm3,
        } = self.0;

        let spc_imm = size.mask(i64::from(spc_imm3.0) as u64);
        let val_imm = size.mask(i64::from(val_imm3.0) as u64);

        let cond = regs[rcond];

        let (rsspc, rsval) = rs.to_spc_and_val();
        let spc_src = regs[rsspc];
        let val_src = regs[rsval];

        let spc = if cond == 0 { spc_imm } else { spc_src };
        let val = if cond == 0 { val_imm } else { val_src };
        let (rdspc, rdval) = rd.to_spc_and_val();
        regs[rdspc] = spc;
        regs[rdval] = val;
    }
}
impl BytecodeInstruction for FvSelectIFalse {
    fn extract(v: Bytecode) -> Self {
        debug_assert_eq!(v.opcode(), BytecodeOpcode::FvSelectIFalse as u8);
        Self(ITypeFvSelect::extract(v))
    }

    fn encode(&self) -> Bytecode {
        self.0.encode(BytecodeOpcode::FvSelectIFalse)
    }

    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ITypeFvSelect {
            rd,
            rcond,
            rs,
            size,
            spc_imm3,
            val_imm3,
        } = self.0;
        write_padded_mnemonic(f, "fv.selecti.false")?;
        write!(f, "{rd}, {rcond}, ({spc_imm3}, {val_imm3}), {rs}, |{size}|")
    }

    fn source_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.source_operands(operands);
    }

    fn dest_operands(&self, _code: &[Bytecode], _pc: u64, operands: &mut Vec<RegInfo>) {
        self.0.dest_operands(operands);
    }

    fn execute(
        self,
        _code: &[Bytecode],
        regs: &mut Regs,
        _pc: &mut u64,
        _state: &mut RuntimeState,
        _schedule: &mut Schedule,
        _listeners: &mut BytecodeListeners,
        _cldctx: &mut ColdContext,
    ) {
        let ITypeFvSelect {
            rd,
            rcond,
            rs,
            size,
            spc_imm3,
            val_imm3,
        } = self.0;

        let spc_imm = size.mask(i64::from(spc_imm3.0) as u64);
        let val_imm = size.mask(i64::from(val_imm3.0) as u64);

        let cond = regs[rcond];

        let (rsspc, rsval) = rs.to_spc_and_val();
        let spc_src = regs[rsspc];
        let val_src = regs[rsval];

        let spc = if cond == 0 { spc_src } else { spc_imm };
        let val = if cond == 0 { val_src } else { val_imm };
        let (rdspc, rdval) = rd.to_spc_and_val();
        regs[rdspc] = spc;
        regs[rdval] = val;
    }
}

macro_rules! impl_bytecode_methods {
    ($(($name:ident, $op:ident))*) => {
        impl BytecodeEncoder {
            $(pub fn $name(&mut self, rd: Reg, rs: Reg, imm10: SignedImmediate<10>, size: SixBitSize) {
                self.data.push($op(IType { rd, rs, imm10, size }).encode());
            })*
        }
    };
}

impl_bytecode_methods! {
    (andi, TvAndi)
    (ori, TvOri)
    (xori, TvXori)
    (addi, TvAddi)
    (subi, TvSubi)
    (muli, TvMuli)
    (revsubi, TvRevSubi)
    (mini, TvMini)
    (maxi, TvMaxi)
    (uleqi, TvUleqi)
    (ugeqi, TvUgeqi)
    (ceqi, TvCeqi)
    (cnei, TvCnei)
    (slli, TvSlli)
    (slri, TvSlri)
    (sari, TvSari)
    (fv_andi, FvAndi)
    (fv_ori, FvOri)
    (fv_xori, FvXori)
    (fv_addi, FvAddi)
    (fv_subi, FvSubi)
    (fv_muli, FvMuli)
    (fv_revsubi, FvRevSubi)
    (fv_mini, FvMini)
    (fv_maxi, FvMaxi)
    (fv_uleqi, FvUleqi)
    (fv_ugeqi, FvUgeqi)
    (fv_ceqi, FvCeqi)
    (fv_cnei, FvCnei)
    (fv_bitwise_ceqi, FvBitwiseCeqi)
    (fv_slli, FvSlli)
    (fv_slri, FvSlri)
    (fv_sari, FvSari)
}

impl BytecodeEncoder {
    pub fn ugeq(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.uleq(rd, rs2, rs1)
    }
    pub fn ultq(&mut self, rd: Reg, rs1: Reg, rs2: Reg) {
        self.uleq(rd, rs2, rs1)
    }

    pub fn fv_ugeq(&mut self, rd: Reg, rs1: Reg, rs2: Reg, size: SixBitSize) {
        self.fv_uleq(rd, rs2, rs1, size)
    }
    pub fn fv_ultq(&mut self, rd: Reg, rs1: Reg, rs2: Reg, size: SixBitSize) {
        self.fv_uleq(rd, rs2, rs1, size)
    }

    pub fn contains_special(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        self.cnei(rd, rs, SignedImmediate::MINUS_ONE, size)
    }
    pub fn contains_no_special(&mut self, rd: Reg, rs: Reg, size: SixBitSize) {
        self.ceqi(rd, rs, SignedImmediate::MINUS_ONE, size)
    }

    pub fn tv_selecti_true(
        &mut self,
        rd: Reg,
        rcond: Reg,
        rs: Reg,
        imm6: SignedImmediate<6>,
        size: SixBitSize,
    ) {
        self.data.push(
            TvSelectITrue(ITypeTvSelect {
                rd,
                rcond,
                rs,
                size,
                imm6,
            })
            .encode(),
        );
    }
    pub fn tv_selecti_false(
        &mut self,
        rd: Reg,
        rcond: Reg,
        rs: Reg,
        imm6: SignedImmediate<6>,
        size: SixBitSize,
    ) {
        self.data.push(
            TvSelectIFalse(ITypeTvSelect {
                rd,
                rcond,
                rs,
                size,
                imm6,
            })
            .encode(),
        );
    }
    pub fn fv_selecti_true(
        &mut self,
        rd: Reg,
        rcond: Reg,
        rs: Reg,
        spc_imm3: SignedImmediate<3>,
        val_imm3: SignedImmediate<3>,
        size: SixBitSize,
    ) {
        self.data.push(
            FvSelectITrue(ITypeFvSelect {
                rd,
                rcond,
                rs,
                size,
                spc_imm3,
                val_imm3,
            })
            .encode(),
        );
    }
    pub fn fv_selecti_false(
        &mut self,
        rd: Reg,
        rcond: Reg,
        rs: Reg,
        spc_imm3: SignedImmediate<3>,
        val_imm3: SignedImmediate<3>,
        size: SixBitSize,
    ) {
        self.data.push(
            FvSelectIFalse(ITypeFvSelect {
                rd,
                rcond,
                rs,
                size,
                spc_imm3,
                val_imm3,
            })
            .encode(),
        );
    }
}
