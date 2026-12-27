//! The `vpi_*` functions that the VPI application calls.

use std::ffi::{CStr, CString, VaList, c_void};
use std::mem::MaybeUninit;
use std::ptr::NonNull;

use vogls::bits::arithmetic::FvLogicValue;
use vogls::{Bits, BitsFormatBase, VectorSize};

use crate::ffi::*;
use crate::objects::{Callback, Obj};
use crate::runtime::{Phase, VpiResult, vpi_call, with_ctx};
use crate::tree::{NodeId, NodeKind};
use crate::value;

/// The C string `s`, if it is not null and is UTF-8.
///
/// # Safety
///
/// `s` must be null or point to a NUL-terminated string that lives for `'a`.
unsafe fn cstr<'a>(s: CStrPtr) -> Option<&'a str> {
    // SAFETY: Guaranteed by the caller.
    unsafe { CStr::from_ptr(s?.as_ptr()) }.to_str().ok()
}

/// Retrieve information about VPI routine errors.
///
/// See IEEE Std 1364-2005 27.1.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_chk_error(info: Option<&mut MaybeUninit<s_vpi_error_info>>) -> PLI_INT32 {
    with_ctx(|c| {
        let Some(message) = &c.rt.last_error else {
            return 0;
        };
        if let Some(info) = info {
            // @Incomplete: No error code, file or line; every error is a run-time vpiError.
            info.write(s_vpi_error_info {
                state: VpiErrorState::RUN,
                level: VpiErrorLevel::ERROR,
                message: cstr_ptr(message),
                product: cstr_ptr(crate::PRODUCT),
                code: cstr_ptr(c""),
                file: cstr_ptr(c""),
                line: 0,
            });
        }
        VpiErrorLevel::ERROR.0
    })
    .unwrap_or(0)
}

/// Every object has only one handle.
///
/// See IEEE Std 1364-2005 27.2.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_compare_objects(obj1: vpiHandle, obj2: vpiHandle) -> PLI_INT32 {
    vpi_call(|c| {
        if obj1 != obj2 || !c.rt.objects.contains(obj1) {
            return 0;
        }

        1i32
    })
    .unwrap_or(0)
}

/// Pass information from the application code to the simulator.
///
/// See IEEE Std 1364-2005 27.3.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_control(operation: VpiControl, varargs: ...) -> VpiResult {
    _ = varargs;
    match operation {
        // Stops once the current timestep ended.
        VpiControl::STOP => vpi_call(|c| {
            let now = c.view.state.time;
            c.view.set_max_time(Some(now));
            VpiResult::Ok
        })
        .unwrap_or(VpiResult::Err),
        VpiControl::FINISH => vpi_call(|c| {
            c.rt.finishing = true;
            c.view.finish();
            VpiResult::Ok
        })
        .unwrap_or(VpiResult::Err),

        // @Incomplete: vpiReset and others are unsupported
        VpiControl::RESET => VpiResult::Err,
        VpiControl::SET_INTERACTIVE_SCOPE => VpiResult::Err,
        _ => VpiResult::Err,
    }
}

/// Flush the output channel of the simulator.
///
/// Returns 0 if successful, unlike most other functions.
///
/// See IEEE Std 1364-2005 27.4.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_flush() -> PLI_INT32 {
    // @Incomplete: This should be the output of the `World`.
    0
}

/// Free memory allocated by VPI routines.
///
/// Only iterators are freed: other handles stay valid.
///
/// See IEEE Std 1364-2005 27.5
#[unsafe(no_mangle)]
pub extern "C" fn vpi_free_object(object: vpiHandle) -> VpiResult {
    vpi_call(|c| {
        if let Some(object) = object
            && let Some(Obj::Iter { .. }) = c.rt.objects.get(object)
        {
            c.rt.objects.remove(object);
        }
        VpiResult::Ok
    })
    .unwrap_or(VpiResult::Err)
}

/// Get the value of an integer or boolean property of an object.
///
/// See IEEE Std 1364-2005 27.6.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get(property: VpiProperty, object: vpiHandle) -> PLI_INT32 {
    vpi_call(|c| {
        // @Incomplete: The time unit is the precision: the `timescale of each module is not kept.
        if matches!(
            property,
            VpiProperty::TIME_PRECISION | VpiProperty::TIME_UNIT
        ) {
            return c.rt.precision;
        }
        let tree = c.rt.tree.clone();
        let node = match c.rt.objects.get(object) {
            Some(Obj::Node(node)) => *node,
            Some(Obj::Int(_)) => {
                return match property {
                    VpiProperty::TYPE => VpiType::CONSTANT.0,
                    VpiProperty::CONST_TYPE => VpiConstType::DEC.0,
                    VpiProperty::SIZE => 32,
                    VpiProperty::SIGNED => 1,
                    _ => VPI_UNDEFINED,
                };
            }
            Some(Obj::Iter { .. }) if property == VpiProperty::TYPE => return VpiType::ITERATOR.0,
            Some(Obj::Callback(_)) if property == VpiProperty::TYPE => return VpiType::CALLBACK.0,
            _ => return VPI_UNDEFINED,
        };
        let n = &tree.nodes[node];
        match (&n.kind, property) {
            (NodeKind::Module { .. }, VpiProperty::TYPE) => VpiType::MODULE.0,
            (NodeKind::Module { .. }, VpiProperty::TOP_MODULE) => i32::from(n.parent.is_none()),
            (NodeKind::GenScope, VpiProperty::TYPE) => VpiType::GEN_SCOPE.0,
            (NodeKind::Signal(s), VpiProperty::TYPE) => {
                if s.net {
                    VpiType::NET.0
                } else {
                    VpiType::REG.0
                }
            }
            (NodeKind::Signal(s), VpiProperty::SIZE) => s.width as i32,
            (NodeKind::Signal(s), VpiProperty::SIGNED) => i32::from(s.signed),
            (NodeKind::Signal(s), VpiProperty::SCALAR) => i32::from(s.width == 1),
            (NodeKind::Signal(s), VpiProperty::VECTOR) => i32::from(s.width > 1),
            (NodeKind::Signal(s), VpiProperty::DIRECTION) => match s.direction {
                Some(vogls::ir::ConnectionDirection::In) => VpiDirection::INPUT.0,
                Some(vogls::ir::ConnectionDirection::Out) => VpiDirection::OUTPUT.0,
                Some(vogls::ir::ConnectionDirection::Both) => VpiDirection::INOUT.0,
                None => VpiDirection::NO_DIRECTION.0,
            },
            (NodeKind::Parameter { .. }, VpiProperty::TYPE) => VpiType::PARAMETER.0,
            (NodeKind::Parameter { bits, .. }, VpiProperty::SIZE) => bits.size().get() as i32,
            (NodeKind::Parameter { signed, .. }, VpiProperty::SIGNED) => i32::from(*signed),
            (NodeKind::Parameter { .. }, VpiProperty::CONST_TYPE) => VpiConstType::BINARY.0,
            // @Incomplete: A localparam is reported as a parameter.
            (NodeKind::Parameter { .. }, VpiProperty::LOCAL_PARAM) => 0,
            (_, VpiProperty::PACKED) => 0,
            _ => VPI_UNDEFINED,
        }
    })
    .unwrap_or(VPI_UNDEFINED)
}

/// Retrieve the data that a callback was registered with.
///
/// Its time and value stay valid until the next call.
///
/// See IEEE Std 1364-2005 27.7.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_cb_info(object: vpiHandle, info: Option<&mut MaybeUninit<s_cb_data>>) {
    vpi_call(|c| {
        let Some(info) = info else {
            c.error("vpi_get_cb_info: no callback data");
            return;
        };
        let Some(cb) = c.rt.objects.callback(object) else {
            c.error("vpi_get_cb_info: not a callback");
            return;
        };
        let time = c.rt.info_time.insert(cb.time.clone());
        c.rt.info_value = cb.value.clone();
        info.write(s_cb_data {
            time: Some(NonNull::from(time)),
            value: c.rt.info_value.as_mut().map(NonNull::from),
            ..cb.data
        });
    });
}

/// Get data from the save/restart location of the simulator.
///
/// Returns the number of bytes retrieved.
///
/// See IEEE Std 1364-2005 27.8.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_data(
    _id: PLI_INT32,
    _data: Option<NonNull<PLI_BYTE8>>,
    _num_bytes: PLI_INT32,
) -> PLI_INT32 {
    // @Incomplete: Saving and restarting a simulation is not supported, so there is never any data.
    vpi_call(|c| c.error("vpi_get_data: save and restart are not supported by Vogls"));
    0
}

/// Retrieve the delays or pulse limits of an object.
///
/// See IEEE Std 1364-2005 27.9.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_delays(_object: vpiHandle, _delay: Option<&mut s_vpi_delay>) {
    // @Incomplete: The delays of the design are not available to plugins.
    vpi_call(|c| c.error("vpi_get_delays: delays are not supported by Vogls"));
}

/// Get the value of a string property of an object.
///
/// The string stays valid until the next call.
///
/// See IEEE Std 1364-2005 27.10.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_str(property: VpiProperty, object: vpiHandle) -> CStrPtr {
    vpi_call(|c| {
        let type_ = match c.rt.objects.get(object) {
            Some(Obj::Node(_)) => None,
            Some(Obj::Int(_)) => Some("vpiConstant"),
            Some(Obj::Iter { .. }) => Some("vpiIterator"),
            Some(Obj::Callback(_)) => Some("vpiCallback"),
            _ => return None,
        };
        if let Some(type_) = type_ {
            if property != VpiProperty::TYPE {
                return None;
            }
            c.rt.str_buf = CString::new(type_).unwrap();
            return cstr_ptr(&c.rt.str_buf);
        }
        let node = c.rt.objects.node(object).unwrap();
        let tree = c.rt.tree.clone();
        let n = &tree.nodes[node];
        let full_name;
        let s = match (property, &n.kind) {
            (VpiProperty::NAME, _) => &tree.idents[n.name],
            (VpiProperty::FULL_NAME, _) => {
                full_name = tree.full_name(node).to_string();
                &full_name
            }
            (VpiProperty::DEF_NAME, NodeKind::Module { def_name }) => &tree.idents[*def_name],
            (VpiProperty::TYPE, kind) => match kind {
                NodeKind::Module { .. } => "vpiModule",
                NodeKind::GenScope => "vpiGenScope",
                NodeKind::Signal(s) if s.net => "vpiNet",
                NodeKind::Signal(_) => "vpiReg",
                NodeKind::Parameter { .. } => "vpiParameter",
            },
            // @Incomplete: No vpiFile, and vpiDefName only for modules.
            _ => return None,
        };
        c.rt.str_buf = CString::new(s.replace('\0', "")).unwrap();
        cstr_ptr(&c.rt.str_buf)
    })
    .flatten()
}

/// Retrieve information about a user-defined system task/function callback.
///
/// See IEEE Std 1364-2005 27.11.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_systf_info(
    _object: vpiHandle,
    _info: Option<&mut MaybeUninit<s_vpi_systf_data>>,
) {
    // @Incomplete: `vpi_register_systf` is a stub, so no handle refers to a system task.
    vpi_call(|c| c.error("vpi_get_systf_info: not a user-defined system task or function"));
}

/// Retrieve the current simulation time.
///
/// See IEEE Std 1364-2005 27.12.
///
/// # Safety
///
/// `time` should either be `None` or `time.type_` should be initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_get_time(_obj: vpiHandle, time: Option<&mut MaybeUninit<s_vpi_time>>) {
    let Some(time) = time else {
        return;
    };

    vpi_call(|c| {
        let now = c.view.state.time;
        let p = time.as_mut_ptr();
        let type_ = unsafe { (&raw const (*p).type_).read() };
        // @Incomplete: Time should be in the object's module time unit.
        match type_ {
            // @Incomplete: Scaled real time is in ticks
            VpiTimeType::SCALED_REAL => unsafe { (&raw mut (*p).real).write(now as f64) },

            // @Incomplete: Should this branch just be VpiTimeType::SIM?
            _ => unsafe {
                (&raw mut (*p).type_).write(VpiTimeType::SIM);
                (&raw mut (*p).high).write((now >> 32) as u32);
                (&raw mut (*p).low).write((now & 0xFFFF_FFFF) as u32);
            },
        }
    });
}

/// Get the user data of an instance of a system task or function.
///
/// See IEEE Std 1364-2005 27.13.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_userdata(_object: vpiHandle) -> Option<NonNull<c_void>> {
    // @Incomplete: `vpi_register_systf` is a stub, so no handle refers to a system task.
    vpi_call(|c| c.error("vpi_get_userdata: not a system task or function"));
    None
}

/// Retrieve the simulation value of an object.
///
/// Its string or vector stays valid until the next call.
///
/// See IEEE Std 1364-2005 27.14.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_value(object: vpiHandle, value: Option<&mut s_vpi_value>) {
    let Some(value) = value else {
        vpi_call(|c| c.error("vpi_get_value: no value"));
        return;
    };
    vpi_call(|c| {
        let (bits, signed) = match c.rt.objects.get(object) {
            Some(Obj::Node(node)) => {
                let node = *node;
                let Some(bits) = c.read(node) else {
                    c.error("vpi_get_value: the object has no value");
                    return;
                };
                (bits, c.rt.is_signed(node))
            }
            Some(Obj::Int(i)) => (value::from_int(VectorSize::new(32).unwrap(), *i), true),
            _ => {
                c.error("vpi_get_value: the object has no value");
                return;
            }
        };
        if !c.rt.value_buf.fill(&bits, signed, value) {
            c.error("vpi_get_value: unsupported value format");
        }
    });
}

/// Retrieve information about Verilog simulation execution.
///
/// See IEEE Std 1364-2005 27.15.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_get_vlog_info(info: Option<&mut MaybeUninit<s_vpi_vlog_info>>) -> VpiResult {
    let Some(info) = info else {
        return VpiResult::Err;
    };

    let ret = vpi_call(|c| {
        let argv = &c.rt.args.argv;
        info.write(s_vpi_vlog_info {
            argc: (argv.len() - 1) as PLI_INT32,
            argv: Some(NonNull::from(argv.as_slice()).cast()),
            product: cstr_ptr(crate::PRODUCT),
            version: cstr_ptr(crate::VERSION),
        });
    });

    if ret.is_none() {
        // Failure: not called from within a hook.
        return VpiResult::Err;
    }
    VpiResult::Ok
}

/// Obtain a handle to an object with a one-to-one relationship.
///
/// See IEEE Std 1364-2005 27.16.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_handle(type_: VpiType, reference: vpiHandle) -> vpiHandle {
    vpi_call(|c| {
        let node = c.rt.objects.node(reference)?;
        let tree = c.rt.tree.clone();
        match type_ {
            VpiType::LEFT_RANGE | VpiType::RIGHT_RANGE => {
                let NodeKind::Signal(signal) = &tree.nodes[node].kind else {
                    return None;
                };
                let left = type_ == VpiType::LEFT_RANGE;
                if let Some(&handle) = c.rt.range_handles.get(&(node, left)) {
                    return Some(handle);
                }
                let bound = if left { signal.left } else { signal.right };
                let handle = c.rt.objects.insert(Obj::Int(bound as i32));
                c.rt.range_handles.insert((node, left), handle);
                Some(handle)
            }
            VpiType::SCOPE | VpiType::PARENT => tree.nodes[node]
                .parent
                .map(|parent| c.rt.node_handle(parent)),
            VpiType::MODULE => {
                let mut at = tree.nodes[node].parent;
                while let Some(p) = at {
                    if matches!(tree.nodes[p].kind, NodeKind::Module { .. }) {
                        return Some(c.rt.node_handle(p));
                    }
                    at = tree.nodes[p].parent;
                }
                None
            }
            // @Incomplete: Only ranges, scopes and modules: no ports, drivers or loads.
            _ => None,
        }
    })
    .flatten()
}

/// Get a handle to an object using its index number within a parent object.
///
/// See IEEE Std 1364-2005 27.17.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_handle_by_index(_object: vpiHandle, _index: PLI_INT32) -> vpiHandle {
    // @Incomplete: Bit selects and array elements.
    None
}

/// Obtain a handle to a subobject using an array of indices and a reference object.
///
/// See IEEE Std 1364-2005 27.18.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_handle_by_multi_index(
    _object: vpiHandle,
    _num_index: PLI_INT32,
    _index_array: Option<NonNull<PLI_INT32>>,
) -> vpiHandle {
    // @Incomplete: Bit selects and array elements.
    vpi_call(|c| c.error("vpi_handle_by_multi_index: selects are not supported by Vogls"));
    None
}

/// Get a handle to an object with a specific name.
///
/// See IEEE Std 1364-2005 27.19.
///
/// # Safety
///
/// `name` must be null or point to a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_handle_by_name(name: CStrPtr, scope: vpiHandle) -> vpiHandle {
    // SAFETY: Guaranteed by the caller.
    let name = unsafe { cstr(name) }?;
    vpi_call(|c| {
        let tree = c.rt.tree.clone();
        let scope = c.rt.objects.node(scope);
        let node = tree.lookup(scope, name).or_else(|| tree.lookup(None, name));
        node.map(|node| c.rt.node_handle(node))
    })
    .flatten()
}

/// Obtain a handle for an object in a many-to-one relationship.
///
/// See IEEE Std 1364-2005 27.20.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_handle_multi(
    _type: VpiType,
    _ref1: vpiHandle,
    _ref2: vpiHandle,
    _refs: ...
) -> vpiHandle {
    // @Incomplete: The only such object is the path between two ports, `vpiInterModPath`.
    vpi_call(|c| c.error("vpi_handle_multi: intermodule paths are not supported by Vogls"));
    None
}

/// Obtain an iterator handle to objects with a one-to-many relationship.
///
/// An iterator without items is null.
///
/// See IEEE Std 1364-2005 27.21.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_iterate(type_: VpiType, reference: vpiHandle) -> vpiHandle {
    vpi_call(|c| {
        let tree = c.rt.tree.clone();
        let nodes: Vec<NodeId> = if reference.is_none() {
            match type_ {
                // @Incomplete: Without a reference, only the top-level modules.
                VpiType::MODULE => tree.roots.clone().collect(),
                _ => Vec::new(),
            }
        } else {
            let node = c.rt.objects.node(reference)?;
            let children = tree.nodes[node].children.clone();
            match type_ {
                VpiType::NET => children
                    .filter(|&n| matches!(&tree.nodes[n].kind, NodeKind::Signal(s) if s.net))
                    .collect(),
                VpiType::REG => children
                    .filter(|&n| matches!(&tree.nodes[n].kind, NodeKind::Signal(s) if !s.net))
                    .collect(),
                VpiType::PARAMETER => children
                    .filter(|&n| matches!(tree.nodes[n].kind, NodeKind::Parameter { .. }))
                    .collect(),
                VpiType::MODULE => children
                    .filter(|&n| matches!(tree.nodes[n].kind, NodeKind::Module { .. }))
                    .collect(),
                VpiType::INTERNAL_SCOPE => children
                    .filter(|&n| {
                        matches!(
                            tree.nodes[n].kind,
                            NodeKind::Module { .. } | NodeKind::GenScope
                        )
                    })
                    .collect(),
                // @Incomplete: No ports, memories, named blocks or primitives.
                _ => Vec::new(),
            }
        };
        if nodes.is_empty() {
            return None;
        }
        let items = nodes.into_iter().map(|n| c.rt.node_handle(n)).collect();
        Some(c.rt.objects.insert(Obj::Iter { items, pos: 0 }))
    })
    .flatten()
}

/// Close one or more files opened by [`vpi_mcd_open`].
///
/// Returns 0 if successful, and otherwise the channels that were not closed.
///
/// See IEEE Std 1364-2005 27.22.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_mcd_close(mcd: PLI_UINT32) -> PLI_UINT32 {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_close: files are not supported by Vogls"));
    mcd
}

/// Flush the output buffers of one or more files.
///
/// Returns 0 if successful, unlike most other functions.
///
/// See IEEE Std 1364-2005 27.23.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_mcd_flush(_mcd: PLI_UINT32) -> PLI_INT32 {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_flush: files are not supported by Vogls"));
    1
}

/// Get the name of a file represented by a channel descriptor.
///
/// See IEEE Std 1364-2005 27.24.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_mcd_name(_cd: PLI_UINT32) -> CStrPtr {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_name: files are not supported by Vogls"));
    None
}

/// Open a file for writing.
///
/// Returns its multichannel descriptor, or 0 on an error.
///
/// See IEEE Std 1364-2005 27.25.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_mcd_open(_file: CStrPtr) -> PLI_UINT32 {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_open: files are not supported by Vogls"));
    0
}

/// Write to one or more files.
///
/// Returns the number of characters written, or [`VpiPrintResult::EOF`] on an error.
///
/// See IEEE Std 1364-2005 27.26.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_mcd_printf(
    _mcd: PLI_UINT32,
    _format: CStrPtr,
    _args: ...
) -> VpiPrintResult {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_printf: files are not supported by Vogls"));
    VpiPrintResult::EOF
}

/// Write to one or more files, with varargs that are already started.
///
/// Returns the number of characters written, or [`VpiPrintResult::EOF`] on an error.
///
/// See IEEE Std 1364-2005 27.27.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_mcd_vprintf(
    _mcd: PLI_UINT32,
    _format: CStrPtr,
    _args: VaList<'_>,
) -> VpiPrintResult {
    // @Incomplete: MCDs
    vpi_call(|c| c.error("vpi_mcd_vprintf: files are not supported by Vogls"));
    VpiPrintResult::EOF
}

/// Write to the output channel of the simulator.
///
/// Returns the number of characters written, or [`VpiPrintResult::EOF`] on an error.
///
/// See IEEE Std 1364-2005 27.28.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_printf(_format: CStrPtr, _args: ...) -> VpiPrintResult {
    // @Incomplete: This should write to the `World`, which plugins cannot reach.
    vpi_call(|c| c.error("vpi_printf: printing is not supported by Vogls"));
    VpiPrintResult::EOF
}

/// Put data into the save/restart location of the simulator.
///
/// Returns the number of bytes written.
///
/// See IEEE Std 1364-2005 27.29.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_put_data(
    _id: PLI_INT32,
    _data: Option<NonNull<PLI_BYTE8>>,
    _num_bytes: PLI_INT32,
) -> PLI_INT32 {
    // @Incomplete: Saving and restarting a simulation is not supported.
    vpi_call(|c| c.error("vpi_put_data: save and restart are not supported by Vogls"));
    0
}

/// Set the delays or timing limits of an object.
///
/// See IEEE Std 1364-2005 27.30.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_put_delays(_object: vpiHandle, _delay: Option<&s_vpi_delay>) {
    // @Incomplete: The delays of the design are not available to plugins.
    vpi_call(|c| c.error("vpi_put_delays: delays are not supported by Vogls"));
}

/// Put user data into an instance of a system task or function.
///
/// See IEEE Std 1364-2005 27.31.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_put_userdata(
    _object: vpiHandle,
    _userdata: Option<NonNull<c_void>>,
) -> VpiResult {
    // @Incomplete: `vpi_register_systf` is a stub, so no handle refers to a system task.
    vpi_call(|c| c.error("vpi_put_userdata: not a system task or function"));
    VpiResult::Err
}

/// Set a value on an object.
///
/// See IEEE Std 1364-2005 27.32.
///
/// # Safety
///
/// The string or vector that `value` points to, for the formats that have one, must be null or
/// valid: a NUL-terminated string, or the words of the size of the object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_put_value(
    object: vpiHandle,
    value: Option<&s_vpi_value>,
    _time: Option<&s_vpi_time>,
    flags: VpiDelay,
) -> vpiHandle {
    let Some(value) = value else {
        vpi_call(|c| c.error("vpi_put_value: no value"));
        return None;
    };
    vpi_call(|c| {
        // @Incomplete: Every delay mode writes now: no delay, and no event handle returned.
        if matches!(flags.mode(), VpiDelay::FORCE | VpiDelay::RELEASE) {
            c.error("vpi_put_value: forcing and releasing is not supported by Vogls");
            return;
        }
        let Some(node) = c.rt.objects.node(object) else {
            c.error("vpi_put_value: not a signal");
            return;
        };
        if matches!(c.rt.phase, Phase::ReadOnly | Phase::End) {
            c.error("vpi_put_value: writes are not allowed in the read-only phase");
            return;
        }
        let tree = c.rt.tree.clone();
        let n = &tree.nodes[node];
        let NodeKind::Signal(signal) = &n.kind else {
            c.error("vpi_put_value: not a signal");
            return;
        };
        let size = VectorSize::new(signal.width).unwrap();
        let Some(signal) = c.rt.signals[node].as_ref().and_then(|s| s.drive) else {
            let message = format!(
                "vpi_put_value: {} is not writable; make it writable with --vpi-writable",
                tree.full_name(node)
            );
            c.error(&message);
            eprintln!("VPI: {message}");
            return;
        };
        let from_digits = |s, base| value::from_digits(size, s, base);
        // SAFETY: The union member is the one that `format` selects.
        let bits = unsafe {
            match value.format {
                VpiVal::BIN_STR => {
                    cstr(value.value.str_).and_then(|s| from_digits(s, BitsFormatBase::Binary))
                }
                VpiVal::OCT_STR => {
                    cstr(value.value.str_).and_then(|s| from_digits(s, BitsFormatBase::Octal))
                }
                VpiVal::HEX_STR => {
                    cstr(value.value.str_).and_then(|s| from_digits(s, BitsFormatBase::LowerHex))
                }
                VpiVal::DEC_STR => {
                    cstr(value.value.str_).and_then(|s| from_digits(s, BitsFormatBase::Decimal))
                }
                VpiVal::STRING => cstr(value.value.str_).and_then(|s| value::from_string(size, s)),
                VpiVal::INT => Some(value::from_int(size, value.value.integer)),
                VpiVal::SCALAR => {
                    let logic = match value.value.scalar {
                        VpiScalar::ZERO | VpiScalar::L => FvLogicValue::L0,
                        VpiScalar::ONE | VpiScalar::H => FvLogicValue::L1,
                        VpiScalar::Z => FvLogicValue::Z,
                        _ => FvLogicValue::X,
                    };
                    Some(Bits::from(logic).truncate_or_zero_extend(size))
                }
                VpiVal::VECTOR => value.value.vector.map(|vector| {
                    let words = std::slice::from_raw_parts(
                        vector.as_ptr(),
                        size.get().div_ceil(32) as usize,
                    );
                    value::from_vecvals(size, words)
                }),
                _ => None,
            }
        };
        let Some(bits) = bits else {
            c.error("vpi_put_value: unsupported or malformed value");
            return;
        };
        c.view.commit_bits(signal.key(), signal.slice(), &bits);
    });
    None
}

/// Register simulation-related callbacks.
///
/// See IEEE Std 1364-2005 27.33.
///
/// # Safety
///
/// The `time` and `value` of `cb_data` must each be null or point to a valid time and value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vpi_register_cb(cb_data: Option<&s_cb_data>) -> vpiHandle {
    let Some(data) = cb_data else {
        vpi_call(|c| c.error("vpi_register_cb: no callback data"));
        return None;
    };

    // SAFETY: The caller guarantees validity when they are not null.
    let time = unsafe { data.time.map(|time| time.read()) };
    // SAFETY: As above.
    let value = unsafe { data.value.map(|value| value.read()) };

    let time = time.unwrap_or(s_vpi_time {
        type_: VpiTimeType::SUPPRESS,
        high: 0,
        low: 0,
        real: 0.0,
    });

    vpi_call(|c| {
        let now = c.view.state.time;
        let reason = data.reason;
        let mut last = None;
        if reason == CbReason::VALUE_CHANGE {
            let Some(node) = c.rt.objects.node(data.obj) else {
                c.error("vpi_register_cb: cbValueChange needs a signal");
                return None;
            };
            last = c.read(node);
        }
        // For a `cbAfterDelay`.
        let delay = match time.type_ {
            // @Incomplete: A scaled real delay is in ticks, not in the module's time unit.
            VpiTimeType::SCALED_REAL => time.real.max(0.0) as u64,
            _ => (u64::from(time.high) << 32) | u64::from(time.low),
        };
        let handle = c.rt.objects.insert(Obj::Callback(Callback {
            data: s_cb_data {
                time: None,
                value: None,
                ..*data
            },
            time,
            value,
            timer: None,
            last,
        }));
        match reason {
            CbReason::VALUE_CHANGE => c.rt.value_change.push(handle),
            CbReason::NEXT_SIM_TIME => c.rt.next_time.push(handle),
            CbReason::START_OF_SIMULATION => c.rt.start.push(handle),
            CbReason::END_OF_SIMULATION => c.rt.end.push(handle),

            // @Incomplete: Delays
            CbReason::READ_WRITE_SYNCH => c.rt.read_write.push(handle),
            CbReason::READ_ONLY_SYNCH => c.rt.read_only.push(handle),

            CbReason::AFTER_DELAY => {
                let at = now.saturating_add(delay);
                if at == now && matches!(c.rt.phase, Phase::ReadOnly | Phase::End) {
                    c.rt.objects.remove(handle);
                    c.error("vpi_register_cb: the current time has ended");
                    return None;
                }
                c.rt.objects.callback(handle)?.timer = Some(at);
                c.rt.timers.entry(at).or_default().push(handle);
            }
            _ => {
                c.rt.objects.remove(handle);
                // @Incomplete: Only the callback reasons that cocotb uses.
                c.error("vpi_register_cb: unsupported callback reason");
                return None;
            }
        }
        Some(handle)
    })
    .flatten()
}

/// Register a user-defined system task or function.
///
/// See IEEE Std 1364-2005 27.34.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_register_systf(_data: Option<&s_vpi_systf_data>) -> vpiHandle {
    // @Incomplete: The startup routines run after the design is compiled, which is too late to add
    // system tasks.
    vpi_call(|c| {
        c.error("vpi_register_systf: user-defined system tasks are not supported by Vogls");
    });
    None
}

/// Remove a simulation-related callback registered with `vpi_register_cb()`.
///
/// See IEEE Std 1364-2005 27.35.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_remove_cb(handle: vpiHandle) -> VpiResult {
    vpi_call(|c| {
        let Some((handle, cb)) = handle.zip(c.rt.objects.callback(handle)) else {
            c.error("vpi_remove_cb: not a callback");
            return VpiResult::Err;
        };
        // The lists of callbacks can still have the handle, which refers to nothing from now on. A
        // timer is taken off its list, because it would still wake the simulation.
        if let Some(time) = cb.timer {
            c.remove_timer(handle, time);
        }
        c.rt.objects.remove(handle);
        VpiResult::Ok
    })
    .unwrap_or(VpiResult::Err)
}

/// Scan the Verilog HDL hierarchy for objects with a one-to-many relationship.
///
/// The iterator is freed once it returns null.
///
/// See IEEE Std 1364-2005 27.36.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_scan(iterator: vpiHandle) -> vpiHandle {
    vpi_call(|c| {
        let Some(iterator) = iterator else {
            c.error("vpi_scan: not an iterator");
            return None;
        };
        let next = match c.rt.objects.get_mut(iterator) {
            Some(Obj::Iter { items, pos }) => {
                let next = items.get(*pos).copied();
                *pos += 1;
                next
            }
            _ => {
                c.error("vpi_scan: not an iterator");
                return None;
            }
        };
        if next.is_none() {
            c.rt.objects.remove(iterator);
        }
        next
    })
    .flatten()
}

/// Write to the output channel of the simulator, with varargs that are already started.
///
/// Returns the number of characters written, or [`VpiPrintResult::EOF`] on an error.
///
/// See IEEE Std 1364-2005 27.37.
#[unsafe(no_mangle)]
pub extern "C" fn vpi_vprintf(_format: CStrPtr, _args: VaList<'_>) -> VpiPrintResult {
    // @Incomplete: This should write to the `World`, which plugins cannot reach.
    vpi_call(|c| c.error("vpi_vprintf: printing is not supported by Vogls"));
    VpiPrintResult::EOF
}
