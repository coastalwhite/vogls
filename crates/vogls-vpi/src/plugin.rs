use std::sync::Arc;

use vogls::runtime::plugins::RuntimePlugin;
use vogls::{ElaboratedDesign, FinalizeContext, HandleOptions, SignalHandle, VoglsPlugin};

use crate::load::VpiLibrary;
use crate::runtime::{SignalRt, VpiRuntime};
use crate::tree::{NodeId, VpiTree};

/// Runs a VPI application, such as cocotb, alongside the simulation.
///
/// The startup routines of the application (see [`VpiLibrary`]) run at the start of the
/// simulation. The application sees the hierarchy of the design: modules, generate scopes,
/// signals and parameters. Memories, real variables and named blocks are not shown.
///
/// All shown signals can be read. A signal can be written when it is a port of a top-level
/// module, or when its full hierarchical name matches one of the `writable` globs. In a glob, `*`
/// matches any characters of a name and `?` one. A `*` at the start or the end of the glob also
/// matches any number of scopes. A `.` separates names; one in an escaped identifier is written as
/// `\.`.
///
/// `args` are the command-line arguments that the application sees, e.g. for plusargs.
#[derive(Clone)]
pub struct VpiPlugin {
    libs: Arc<[VpiLibrary]>,
    writable: Vec<String>,
    args: Vec<String>,
    tree: Option<Arc<VpiTree>>,
    handles: Vec<(NodeId, SignalHandle, bool)>,
}

impl VpiPlugin {
    /// # Safety
    ///
    /// The simulation calls the startup routines of `libs`, and the callbacks that they and later callbacks
    /// register. The caller must make sure that, for this plugin and all its clones together:
    ///
    /// - It is sound to call the routines and the callbacks as IEEE Std 1364-2005 describes. The
    ///   simulation keeps `libs` loaded for as long as it can call them.
    /// - The application uses the `vpi_*` functions as the standard describes. They trust the
    ///   pointers that they are given.
    /// - At most one simulation runs the application at a time, also when it is in several plugins. A
    ///   VPI application assumes that it is the only one in its process: its state is global, and the
    ///   `vpi_*` functions it calls are the ones of the process.
    /// - That simulation runs and finishes on the threads that the application allows. cocotb, for
    ///   instance, has to be called from the thread that ran its startup routines: it keeps holding
    ///   the Python GIL on that thread, so another thread waits for it forever.
    pub unsafe fn new(libs: Vec<VpiLibrary>, writable: Vec<String>, args: Vec<String>) -> Self {
        Self {
            libs: libs.into(),
            writable,
            args,
            tree: None,
            handles: Vec::new(),
        }
    }
}

impl VoglsPlugin for VpiPlugin {
    fn clone(&self) -> Box<dyn VoglsPlugin> {
        Box::new(Clone::clone(self))
    }

    fn register_handles(&mut self, design: &mut ElaboratedDesign<'_>) {
        let tree = VpiTree::build(design.table(), design.ident_table(), &self.writable);
        self.handles = tree
            .signals()
            .filter_map(|(node, signal)| {
                let handle = if signal.writable {
                    design.get_handle(signal.symbol, HandleOptions::ReadWrite)
                } else {
                    design.get_probe_handle(signal.symbol)
                }?;
                Some((node, handle, signal.writable))
            })
            .collect();
        self.tree = Some(Arc::new(tree));
    }

    fn finalize(self: Box<Self>, ctx: &FinalizeContext<'_>) -> Box<dyn RuntimePlugin> {
        let tree = self.tree.unwrap_or_default();
        let mut signals: Vec<Option<SignalRt>> = (0..tree.nodes.len()).map(|_| None).collect();
        for (node, handle, writable) in self.handles {
            let probe = ctx.probe_signal(handle);
            let probe_key = probe.as_ref().ok().map(|s| s.key());
            let probe = probe.map(|s| {
                let index = s.key().as_usize();
                (ctx.signal_to_heap[index], ctx.signal_mode[index], s.slice())
            });
            let drive = writable.then(|| ctx.drive_signal(handle)).flatten();
            signals[node] = Some(SignalRt {
                probe,
                probe_key,
                drive,
            });
        }
        // The exponent of the time unit of the simulation time, e.g. -12 for 1 ps.
        let precision = ctx.time_resolution.pow10_over_fs() as i32 - 15;
        Box::new(VpiRuntime::new(
            tree, signals, precision, self.libs, self.args,
        ))
    }
}
