use vogls::design::RtSignal;

use super::{
    Core, DATA_MEMORY, DATA_MEMORY_ADDR, DataBuilder, DataPoints, Description, INSTRUCTION_MEMORY,
    INSTRUCTION_MEMORY_ADDR, REGISTER_NAMES, Sim, Testbench, lookup, signal,
};
use crate::TraceError;
use crate::program::ProgramSections;

const BOOT: u32 = 0x0000_0000;

/// The rows the explorer shows. `main_fsm` has 63 states, so they are grouped
/// by what they do to the instruction.
const GROUPS: [&str; 7] = ["IF", "ID", "EX", "MD", "MEM", "WB", "SYS"];

const IF: u8 = 0;
const ID: u8 = 1;
/// Computing a result, an address or a branch.
const EX: u8 = 2;
/// Waiting on the multiplier or the divider.
const MD: u8 = 3;
/// Waiting on a data access.
const MEM: u8 = 4;
/// Writing back the result.
const WB: u8 = 5;
/// Traps, interrupts, `xRET` and `wfi`.
const SYS: u8 = 6;

/// The group of every state of `main_fsm`, indexed by its encoding.
const STATE_GROUP: [u8; 64] = [
    IF,  // 0  FETCH
    ID,  // 1  DECODE
    EX,  // 2  MEM_ADDR
    MEM, // 3  MEM_READ
    WB,  // 4  MEM_WB
    MEM, // 5  MEM_WRITE
    EX,  // 6  EXEC_RTYPE
    WB,  // 7  ALU_WB
    EX,  // 8  EXEC_ITYPE
    EX,  // 9  JAL
    EX,  // 10 BRANCH
    EX,  // 11 JALR
    EX,  // 12 LUI
    EX,  // 13 AUIPC
    MD,  // 14 EXEC_MUL
    WB,  // 15 MUL_WB
    EX,  // 16 EXEC_SYSTEM
    WB,  // 17 SYSTEM_WB
    EX,  // 18 AMO_ADDR
    MEM, // 19 AMO_LR_READ
    WB,  // 20 AMO_LR_WB
    MEM, // 21 AMO_SC_WRITE
    WB,  // 22 AMO_SC_SUCCESS
    WB,  // 23 AMO_SC_FAIL
    MEM, // 24 AMO_OP_READ
    WB,  // 25 AMO_OP_WB
    EX,  // 26 AMO_OP_EXEC
    EX,  // 27 AMO_OP_ADDR
    MEM, // 28 AMO_OP_WRITE
    WB,  // 29 AMO_COMPLETE
    // 30 MRET_0 to 62 EBREAK_1: all the trap and return states.
    SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS,
    SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS, SYS,
    // 63 is not a state.
    SYS,
];

/// State 0, in which the instruction is still being fetched.
const FETCH: u32 = 0;

pub struct KianV;

pub struct KianVDesign {
    tb: Testbench,
    trap: RtSignal,
    state: RtSignal,
    /// The address being fetched, during FETCH.
    fetch_pc: RtSignal,
    /// The address of the instruction fetched last, in every other state.
    retired_pc: RtSignal,
    /// The register file, looked up only when registers were asked for.
    registers: Option<RtSignal>,
}

impl Core for KianV {
    type Design = KianVDesign;
    type State = Sim;
    type Params = ();

    fn description(&self, _params: &()) -> Description {
        Description {
            pipeline_stages: GROUPS.to_vec(),
            boot: BOOT,
            imem_addr: INSTRUCTION_MEMORY_ADDR,
            imem_size: INSTRUCTION_MEMORY,
            dmem_addr: DATA_MEMORY_ADDR,
            dmem_size: DATA_MEMORY,
        }
    }

    fn compile(&self, params: &(), points: DataPoints) -> Result<(KianVDesign, Sim), TraceError> {
        let want_regs = points.contains(DataPoints::REGISTERS);
        let (tb, sim, (trap, state, fetch_pc, retired_pc, registers)) = Testbench::compile(
            &[
                include_str!("../../instances/kianv/kianv.v"),
                include_str!("../../instances/kianv/tb.v"),
            ],
            [],
            "resetn",
            ["memory", "data_mem"],
            &self.description(params),
            |design, root| {
                let registers = want_regs.then(|| {
                    let cpu = lookup(design, root, "cpu");
                    let datapath = lookup(design, cpu, "datapath_unit_I");
                    let file = lookup(design, datapath, "register_file_I");
                    signal(design, file, "bank0")
                });
                let mut get = |name: &str| signal(design, root, name);
                (
                    get("trap_q"),
                    get("state"),
                    get("fetch_pc"),
                    get("retired_pc"),
                    registers,
                )
            },
        )?;

        let design = KianVDesign {
            trap: tb.resolve(trap)?,
            state: tb.resolve(state)?,
            fetch_pc: tb.resolve(fetch_pc)?,
            retired_pc: tb.resolve(retired_pc)?,
            registers: registers.map(|handle| tb.resolve(handle)).transpose()?,
            tb,
        };
        Ok((design, sim))
    }

    fn prologue(
        &self,
        design: &KianVDesign,
        state: &mut Sim,
        sections: &ProgramSections,
    ) -> Result<(), TraceError> {
        design.tb.reset(state, sections)
    }

    fn points(&self, design: &KianVDesign) -> DataPoints {
        match design.registers {
            Some(_) => DataPoints::PIPELINE.union(DataPoints::REGISTERS),
            None => DataPoints::PIPELINE,
        }
    }

    fn iterate_cycle(
        &self,
        design: &KianVDesign,
        state: &mut Sim,
        data: &mut Vec<DataBuilder>,
    ) -> Result<(), TraceError> {
        let tb = &design.tb;
        tb.step(state)?;

        if let Some(pt) = data.iter_mut().find_map(DataBuilder::as_pipeline) {
            let current = tb.get(state, design.state).extract_u32();
            let pc = match current {
                Some(FETCH) => tb.get(state, design.fetch_pc).extract_exact_u32(),
                Some(_) => tb.get(state, design.retired_pc).extract_exact_u32(),
                None => None,
            };
            let group = current.map(|s| STATE_GROUP[s as usize & 63]);
            for i in 0..GROUPS.len() {
                pt.push(i, pc.filter(|_| group == Some(i as u8)));
            }
        }
        if let (Some(rt), Some(registers)) = (
            data.iter_mut().find_map(DataBuilder::as_registers),
            design.registers,
        ) {
            rt.push(tb.words(state, registers, REGISTER_NAMES.len(), false));
        }
        Ok(())
    }

    fn is_trapped(&self, design: &KianVDesign, state: &Sim) -> bool {
        design.tb.is_one(state, design.trap)
    }
}
