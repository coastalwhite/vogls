//! The design hierarchy as VPI shows it, built from the elaborated symbol table.

use std::fmt;
use std::ops::Range;

use vogls::frontend::ident_table::{IdentId, IdentTable};
use vogls::frontend::symbol_table::SymbolId;
use vogls::ir::ConnectionDirection;
use vogls::utils::VgHashMap;
use vogls::{Bits, VSymbol, VSymbolTable};
use vogls_verilog::elaborate::{GenBlocksMapping, ModuleSymbol};
use vogls_verilog::lower::VType;

use crate::pattern::Pattern;

pub type NodeId = usize;

/// A scope, signal or parameter that VPI can refer to.
pub struct Node {
    pub name: IdentId,
    pub parent: Option<NodeId>,
    pub children: Range<NodeId>,
    pub kind: NodeKind,
}

pub enum NodeKind {
    Module { def_name: IdentId },
    GenScope,
    Signal(SignalNode),
    Parameter { bits: Bits, signed: bool },
}

pub struct SignalNode {
    pub symbol: SymbolId,
    /// A net, rather than a variable.
    pub net: bool,
    pub width: u32,
    pub signed: bool,
    /// The declared range: `[left:right]`.
    pub left: i64,
    pub right: i64,
    pub direction: Option<ConnectionDirection>,
    /// Whether the signal can be written through VPI.
    pub writable: bool,
}

#[derive(Default)]
pub struct VpiTree {
    pub nodes: Vec<Node>,
    /// The top-level modules.
    pub roots: Range<NodeId>,
    /// The names of the nodes. This is a copy of the table of the design, which does not outlive the
    /// elaboration, with the names of the instances in a range and the text of the writable globs.
    pub idents: IdentTable,
    /// The nodes by their parent and name.
    by_name: VgHashMap<(Option<NodeId>, IdentId), NodeId>,
}

impl VpiTree {
    /// Builds the tree from the elaborated `table`.
    ///
    /// A signal is writable when it is a port of a top-level module or when its full name
    /// matches one of the `writable` globs.
    pub fn build(table: &VSymbolTable, idents: &IdentTable, writable: &[String]) -> Self {
        let mut tree = Self {
            // This keeps the identifiers of the design.
            idents: idents.clone(),
            ..Self::default()
        };
        let mut stack = Vec::new();
        for &root in table.roots() {
            let VSymbol::Module(module) = &table[root].content else {
                continue;
            };
            let scope = tree.push_module(None, table[root].name(), root, module);
            stack.push(scope);
        }
        tree.roots = 0..tree.nodes.len();

        // All children of a scope are added before any of their own children, so they are next to
        // each other and in order.
        while let Some(scope) = stack.pop() {
            let node = scope.node;
            let is_top = tree.nodes[node].parent.is_none();
            let ports: VgHashMap<SymbolId, ConnectionDirection> = scope
                .module
                .map(|module| module.ports.iter().copied().collect())
                .unwrap_or_default();
            let first_child = tree.nodes.len();
            for &child in table[scope.symbol].children() {
                let name = table[child].name();
                let is_unnamed = name == IdentTable::EMPTY_IDENT;
                match &table[child].content {
                    VSymbol::Module(module) => {
                        stack.push(tree.push_module(Some(node), name, child, module));
                    }
                    VSymbol::ModuleRange(module, transform) => {
                        for (i, &instance) in table[child].children().iter().enumerate() {
                            let index = transform.lsb + i as i64;
                            let name = tree.indexed_name(name, index);
                            stack.push(tree.push_module(Some(node), name, instance, module));
                        }
                    }
                    VSymbol::GenerateBlock(_) if !is_unnamed => {
                        let node = tree.push(Some(node), name, NodeKind::GenScope);
                        stack.push(Scope {
                            node,
                            symbol: child,
                            module: None,
                        });
                    }
                    VSymbol::GenerateBlocks(mapping) if !is_unnamed => {
                        for (i, &instance) in table[child].children().iter().enumerate() {
                            let index = match mapping {
                                GenBlocksMapping::Dense { lsb } => lsb + i as i64,
                                GenBlocksMapping::Sparse(indices) => match indices.iter().nth(i) {
                                    Some(index) => *index,
                                    None => continue,
                                },
                            };
                            let name = tree.indexed_name(name, index);
                            let node = tree.push(Some(node), name, NodeKind::GenScope);
                            stack.push(Scope {
                                node,
                                symbol: instance,
                                module: None,
                            });
                        }
                    }
                    VSymbol::Signal(signal) => {
                        // @Incomplete: Memories and real variables are not shown.
                        if !signal.dims.is_empty() || signal.ty == VType::Real {
                            continue;
                        }
                        let width = signal.ty.bit_length().get();
                        let lsb = signal.transform.lsb;
                        let msb = lsb + i64::from(width) - 1;
                        let (left, right) = if signal.transform.bit_reversed {
                            (lsb, msb)
                        } else {
                            (msb, lsb)
                        };
                        let direction = ports.get(&child).copied();
                        tree.push(
                            Some(node),
                            name,
                            NodeKind::Signal(SignalNode {
                                symbol: child,
                                net: signal.kind.is_net(),
                                width,
                                signed: signal.ty.is_signed(),
                                left,
                                right,
                                direction,
                                writable: is_top && direction.is_some(),
                            }),
                        );
                    }
                    VSymbol::Parameter(value) => {
                        tree.push(
                            Some(node),
                            name,
                            NodeKind::Parameter {
                                bits: value.clone().into_bits(),
                                signed: value.ty().is_signed(),
                            },
                        );
                    }
                    // @Incomplete: Named blocks
                    // @Incomplete: Unnamed generate blocks
                    // @Incomplete: Genvars
                    // @Incomplete: Tasks
                    // @Incomplete: Functions
                    // @Incomplete: Events
                    _ => {}
                }
            }
            tree.nodes[node].children = first_child..tree.nodes.len();
        }
        tree.mark_writable(writable);
        tree
    }

    /// Makes the signals whose full name matches one of the `globs` writable.
    fn mark_writable(&mut self, globs: &[String]) {
        // The pattern compares identifiers, so this is after all names are in the table.
        let pattern = Pattern::compile(globs, &mut self.idents);
        let mut path = Vec::new();
        for id in 0..self.nodes.len() {
            if !matches!(self.nodes[id].kind, NodeKind::Signal(_)) {
                continue;
            }
            fill_path(&self.nodes, id, &mut path);
            if let NodeKind::Signal(signal) = &mut self.nodes[id].kind {
                signal.writable |= pattern.matches(&path);
            }
        }
    }

    /// The node with the hierarchical `name` in `scope`, or from the top level without a scope.
    pub fn lookup(&self, scope: Option<NodeId>, name: &str) -> Option<NodeId> {
        let child = |scope, name| {
            let name = self.idents.get(name)?;
            self.by_name.get(&(scope, name)).copied()
        };
        // An escaped identifier can contain a `.`, so every `.` may or may not be a separator.
        let mut stack = vec![(scope, name)];
        while let Some((scope, name)) = stack.pop() {
            if let Some(node) = child(scope, name) {
                return Some(node);
            }
            for (dot, _) in name.match_indices('.') {
                if let Some(node) = child(scope, &name[..dot]) {
                    stack.push((Some(node), &name[dot + 1..]));
                }
            }
        }
        None
    }

    /// The full hierarchical name of `node`.
    pub fn full_name(&self, node: NodeId) -> impl fmt::Display {
        let mut path = Vec::new();
        fill_path(&self.nodes, node, &mut path);
        fmt::from_fn(move |f| {
            for (i, &name) in path.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                f.write_str(&self.idents[name])?;
            }
            Ok(())
        })
    }

    pub fn signals(&self) -> impl Iterator<Item = (NodeId, &SignalNode)> {
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(id, node)| match &node.kind {
                NodeKind::Signal(signal) => Some((id, signal)),
                _ => None,
            })
    }

    /// The name of the instance at `index` of the range `name`.
    fn indexed_name(&mut self, name: IdentId, index: i64) -> IdentId {
        let name = format!("{}[{index}]", &self.idents[name]);
        self.idents.get_or_insert(&name)
    }

    /// Adds an instance of `module`, without its children.
    fn push_module<'a>(
        &mut self,
        parent: Option<NodeId>,
        name: IdentId,
        symbol: SymbolId,
        module: &'a ModuleSymbol,
    ) -> Scope<'a> {
        let def_name = module.module;
        let node = self.push(parent, name, NodeKind::Module { def_name });
        Scope {
            node,
            symbol,
            module: Some(module),
        }
    }

    fn push(&mut self, parent: Option<NodeId>, name: IdentId, kind: NodeKind) -> NodeId {
        let id = self.nodes.len();
        self.by_name.insert((parent, name), id);
        self.nodes.push(Node {
            name,
            parent,
            // Set once the children are added, see `build`.
            children: 0..0,
            kind,
        });
        id
    }
}

/// Replaces the contents of `path` with the names from the top-level module down to `node`.
fn fill_path(nodes: &[Node], node: NodeId, path: &mut Vec<IdentId>) {
    path.clear();
    let mut at = Some(node);
    while let Some(node) = at {
        path.push(nodes[node].name);
        at = nodes[node].parent;
    }
    path.reverse();
}

/// A scope whose children still have to be added to the tree.
struct Scope<'a> {
    node: NodeId,
    symbol: SymbolId,
    /// The module that this is an instance of, or `None` for a generate scope.
    module: Option<&'a ModuleSymbol>,
}

#[cfg(test)]
mod tests {
    use vogls::design::Arena;
    use vogls::{DesignBuilder, LogicMode, NeverWorld};

    use super::{NodeId, NodeKind, Range, VpiTree};

    /// Writes the full names of `nodes` and everything below them, with a `*` for writable signals.
    fn dump(tree: &VpiTree, nodes: Range<NodeId>, out: &mut Vec<String>) {
        for id in nodes {
            let node = &tree.nodes[id];
            let name = tree.full_name(id).to_string();
            assert_eq!(tree.lookup(None, &name), Some(id));
            let writable = matches!(&node.kind, NodeKind::Signal(s) if s.writable);
            out.push(format!("{name}{}", if writable { "*" } else { "" }));
            dump(tree, node.children.clone(), out);
        }
    }

    #[test]
    fn hierarchy() {
        let source = "
module leaf (input i); wire w; endmodule
module mid (input i); leaf a (i); wire x; leaf b (i); endmodule
module top (input i);
  parameter P = 1;
  mid m (i);
  leaf r [1:0] (i);
  genvar g;
  generate for (g = 0; g < 2; g = g + 1) begin : gen wire t; leaf l (i); end endgenerate
  wire last;
  wire \\e.x ;
endmodule";
        let arena = Arena::new();
        let mut builder = DesignBuilder::new();
        builder
            .add_source_str_in_world(&mut NeverWorld, source)
            .unwrap();
        let parsed = builder.parse(&arena).unwrap();
        let Ok(design) = parsed.elaborate(LogicMode::TwoValue, Some("top")) else {
            panic!("failed to elaborate");
        };
        let writable = ["top.m.b.w".to_string()];
        let tree = VpiTree::build(design.table(), design.ident_table(), &writable);

        let mut names = Vec::new();
        dump(&tree, tree.roots.clone(), &mut names);
        let expected = [
            "top",
            "top.i*",
            "top.P",
            "top.m",
            "top.m.i",
            "top.m.a",
            "top.m.a.i",
            "top.m.a.w",
            "top.m.x",
            "top.m.b",
            "top.m.b.i",
            "top.m.b.w*",
            "top.r[0]",
            "top.r[0].i",
            "top.r[0].w",
            "top.r[1]",
            "top.r[1].i",
            "top.r[1].w",
            "top.last",
            "top.e.x",
            "top.gen[0]",
            "top.gen[0].g",
            "top.gen[0].t",
            "top.gen[0].l",
            "top.gen[0].l.i",
            "top.gen[0].l.w",
            "top.gen[1]",
            "top.gen[1].g",
            "top.gen[1].t",
            "top.gen[1].l",
            "top.gen[1].l.i",
            "top.gen[1].l.w",
        ];
        assert_eq!(names, expected);

        let scope = tree.lookup(None, "top.m");
        assert_eq!(tree.lookup(scope, "a.w"), tree.lookup(None, "top.m.a.w"));
        assert_eq!(tree.lookup(scope, "top.m"), None);
        assert_eq!(tree.lookup(None, "m.a"), None);
    }
}
