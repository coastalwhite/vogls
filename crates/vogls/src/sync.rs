//! Contains Sync wrappers for the Design API.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use vogls_ir::LogicMode;
use vogls_verilog::arena::Arena;

use crate::elaborated_design::HandleOptions;
use crate::{LoweredDesign, SignalHandle, VoglsPlugin};

#[derive(Clone)]
pub struct ParsedDesign {
    arena: Arc<Mutex<Arena>>,
    design: crate::ParsedDesign<'static>,
}
impl ParsedDesign {
    pub fn parse(builder: crate::DesignBuilder) -> Result<Self, Box<crate::ParseError>> {
        let arena = Arena::new();
        let design = builder.parse(&arena)?;
        // SAFETY:
        // Design only borrows from `arena`, which has stable allocations and is kept
        // alive.
        //
        // NOTE: Drop order needs to guaranteed here, @TODO?
        let design = unsafe {
            std::mem::transmute::<crate::ParsedDesign<'_>, crate::ParsedDesign<'static>>(design)
        };
        let arena = Arc::new(std::sync::Mutex::new(arena));
        Ok(Self { arena, design })
    }

    pub fn elaborate(
        self,
        mode: LogicMode,
        top_level_module: Option<String>,
    ) -> Result<ElaboratedDesign, ()> {
        let Self { arena, design } = self;
        let design = design.elaborate(mode, top_level_module).map_err(|_| ())?;
        let design = ElaboratedDesign { arena, design };
        Ok(design)
    }
}

#[derive(Clone)]
pub struct ElaboratedDesign {
    // Kept around for ElaboratedDesign references to be sound.
    #[expect(unused)]
    arena: Arc<Mutex<Arena>>,

    design: crate::ElaboratedDesign<'static>,
}

impl ElaboratedDesign {
    pub fn handle<S: AsRef<str>>(
        &mut self,
        path: &[S],
        options: HandleOptions,
    ) -> Option<SignalHandle> {
        let symbol = self.design.resolve_path(path)?;
        self.design.get_handle(symbol, options)
    }

    pub fn annotate_sdf(&mut self, path: &Path, scope: Option<&str>) -> Result<(), String> {
        self.design
            .annotate_sdf(path, scope)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn annotate_specify(&mut self) -> Result<(), String> {
        self.design
            .annotate_specify()
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn trace_vcd(&mut self, path: impl Into<PathBuf>) {
        self.design.trace_vcd(path);
    }

    /// Whether lowering optimizes the drive graph of the nets, e.g. by aliasing nets. On by
    /// default.
    pub fn set_drive_graph_opt(&mut self, optimize: bool) {
        self.design.drive_graph_opt = optimize;
    }

    pub fn lower(self, plugins: Vec<Box<dyn VoglsPlugin>>) -> Result<LoweredDesign, ()> {
        self.design.lower(plugins).map_err(|_| ())
    }
}
