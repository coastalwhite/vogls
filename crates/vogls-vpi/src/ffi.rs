#![allow(non_camel_case_types, dead_code)]

use std::ffi::{CStr, c_char, c_void};
use std::num::NonZeroUsize;
use std::ptr::NonNull;

pub type PLI_INT32 = i32;
pub type PLI_UINT32 = u32;
pub type PLI_BYTE8 = c_char;

/// A handle to a VPI object, or null. As in C, a pointer.
pub type vpiHandle = Option<Handle>;

/// A C string, or null without an including length.
pub type CStrPtr = Option<NonNull<PLI_BYTE8>>;

/// A handle to a VPI object, which is never null. The address is only a number, which
/// [`Objects`](crate::objects::Objects) gives a meaning; it points to nothing.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Handle(NonNull<PLI_UINT32>);

impl Handle {
    pub fn from_addr(addr: NonZeroUsize) -> Self {
        Self(NonNull::without_provenance(addr))
    }

    pub fn addr(self) -> NonZeroUsize {
        self.0.addr()
    }
}

// SAFETY: A `Handle` is an integer: it has no provenance and is never dereferenced.
unsafe impl Send for Handle {}
// SAFETY: See above.
unsafe impl Sync for Handle {}

/// The C string `s`, for a C string field. The field must not be written through.
pub fn cstr_ptr(s: &CStr) -> CStrPtr {
    Some(NonNull::from(s).cast())
}

#[repr(C)]
#[derive(Debug, Clone)]
pub struct s_vpi_time {
    pub type_: VpiTimeType,
    pub high: PLI_UINT32,
    pub low: PLI_UINT32,
    pub real: f64,
}

#[repr(C)]
pub struct s_vpi_delay {
    /// An array that the application allocates.
    pub da: Option<NonNull<s_vpi_time>>,
    pub no_of_delays: PLI_INT32,
    pub time_type: VpiTimeType,
    /// Whether there are minimum, typical and maximum delays.
    pub mtm_flag: PLI_INT32,
    /// Whether `vpi_put_delays` adds to the delays instead of replacing them.
    pub append_flag: PLI_INT32,
    /// Whether there are pulse limits.
    pub pulsere_flag: PLI_INT32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct s_vpi_vecval {
    /// Bit encoding (aval, bval): 00 = 0, 10 = 1, 11 = X, 01 = Z.
    pub aval: PLI_INT32,
    pub bval: PLI_INT32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union t_vpi_value_union {
    pub str_: CStrPtr,
    pub scalar: VpiScalar,
    pub integer: PLI_INT32,
    pub real: f64,
    pub time: Option<NonNull<s_vpi_time>>,
    pub vector: Option<NonNull<s_vpi_vecval>>,
    pub strength: Option<NonNull<c_void>>,
    pub misc: CStrPtr,
}

#[repr(C)]
#[derive(Clone)]
pub struct s_vpi_value {
    pub format: VpiVal,
    pub value: t_vpi_value_union,
}

pub type CbRoutine = unsafe extern "C" fn(NonNull<s_cb_data>) -> PLI_INT32;

#[repr(C)]
#[derive(Clone)]
pub struct s_cb_data {
    pub reason: CbReason,
    pub cb_rtn: Option<CbRoutine>,
    pub obj: vpiHandle,
    pub time: Option<NonNull<s_vpi_time>>,
    pub value: Option<NonNull<s_vpi_value>>,
    pub index: PLI_INT32,
    pub user_data: Option<NonNull<PLI_BYTE8>>,
}

/// A routine of a user-defined system task or function, which gets its `user_data`.
pub type SystfRoutine = unsafe extern "C" fn(Option<NonNull<PLI_BYTE8>>) -> PLI_INT32;

#[repr(C)]
pub struct s_vpi_systf_data {
    /// A system task or a system function.
    pub type_: PLI_INT32,
    /// The type that a system function returns.
    pub sysfunctype: PLI_INT32,
    /// The name, which starts with `$`.
    pub tfname: CStrPtr,
    pub calltf: Option<SystfRoutine>,
    pub compiletf: Option<SystfRoutine>,
    pub sizetf: Option<SystfRoutine>,
    pub user_data: Option<NonNull<PLI_BYTE8>>,
}

#[repr(C)]
pub struct s_vpi_vlog_info {
    pub argc: PLI_INT32,
    /// A null-terminated array of C strings.
    pub argv: Option<NonNull<CStrPtr>>,
    pub product: CStrPtr,
    pub version: CStrPtr,
}

#[repr(C)]
pub struct s_vpi_error_info {
    pub state: VpiErrorState,
    pub level: VpiErrorLevel,
    pub message: CStrPtr,
    pub product: CStrPtr,
    pub code: CStrPtr,
    pub file: CStrPtr,
    pub line: PLI_INT32,
}

/// Defines a newtype over `PLI_INT32` for one category of VPI constants.
macro_rules! vpi_consts {
    ($(#[$meta:meta])* $name:ident { $($(#[$cmeta:meta])* $c:ident = $v:expr,)* }) => {
        $(#[$meta])*
        #[repr(transparent)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name(pub PLI_INT32);

        impl $name {
            $($(#[$cmeta])* pub const $c: Self = Self($v);)*
        }
    };
}

vpi_consts! {
    /// Object types, and the relations between objects that `vpi_handle` and `vpi_iterate`
    /// follow. They share one numbering.
    VpiType {
        CONSTANT = 7,
        INTEGER_VAR = 25,
        ITERATOR = 27,
        MEMORY = 29,
        MODULE = 32,
        NAMED_EVENT = 34,
        NET = 36,
        PARAMETER = 41,
        REAL_VAR = 47,
        REG = 48,
        LEFT_RANGE = 79,
        PARENT = 81,
        RIGHT_RANGE = 83,
        SCOPE = 84,
        INTERNAL_SCOPE = 92,
        CALLBACK = 107,
        NET_ARRAY = 114,
        RANGE = 115,
        REG_ARRAY = 116,
        GEN_SCOPE_ARRAY = 133,
        GEN_SCOPE = 134,
        PACKAGE = 600,
        INSTANCE = 745,
    }
}

vpi_consts! {
    /// The properties of `vpi_get` and `vpi_get_str`.
    VpiProperty {
        TYPE = 1,
        NAME = 2,
        FULL_NAME = 3,
        SIZE = 4,
        TOP_MODULE = 7,
        DEF_NAME = 9,
        TIME_UNIT = 11,
        TIME_PRECISION = 12,
        DEF_FILE = 15,
        SCALAR = 17,
        VECTOR = 18,
        DIRECTION = 20,
        NET_TYPE = 22,
        CONST_TYPE = 40,
        SIGNED = 65,
        LOCAL_PARAM = 70,
        PACKED = 630,
    }
}

/// What `vpi_get` returns for a property that the object does not have.
pub const VPI_UNDEFINED: PLI_INT32 = -1;

vpi_consts! {
    /// What the `printf` functions return: the number of characters written, or
    /// [`VpiPrintResult::EOF`] on an error.
    VpiPrintResult {
        EOF = -1,
    }
}

vpi_consts! {
    /// The values of the [`VpiProperty::DIRECTION`] property.
    VpiDirection {
        INPUT = 1,
        OUTPUT = 2,
        INOUT = 3,
        NO_DIRECTION = 5,
    }
}

vpi_consts! {
    /// The values of the [`VpiProperty::CONST_TYPE`] property.
    VpiConstType {
        DEC = 1,
        BINARY = 3,
    }
}

vpi_consts! {
    /// The operations of `vpi_control`.
    VpiControl {
        STOP = 66,
        FINISH = 67,
        RESET = 68,
        SET_INTERACTIVE_SCOPE = 69,
    }
}

vpi_consts! {
    /// The types of [`s_vpi_time`].
    VpiTimeType {
        SCALED_REAL = 1,
        SIM = 2,
        SUPPRESS = 3,
    }
}

vpi_consts! {
    /// The formats of [`s_vpi_value`].
    VpiVal {
        BIN_STR = 1,
        OCT_STR = 2,
        DEC_STR = 3,
        HEX_STR = 4,
        SCALAR = 5,
        INT = 6,
        REAL = 7,
        STRING = 8,
        VECTOR = 9,
        STRENGTH = 10,
        TIME = 11,
        OBJ_TYPE = 12,
        SUPPRESS = 13,
    }
}

vpi_consts! {
    /// The flags of `vpi_put_value`: a delay mode, possibly with [`VpiDelay::RETURN_EVENT`].
    VpiDelay {
        NO_DELAY = 1,
        INERTIAL = 2,
        TRANSPORT = 3,
        PURE_TRANSPORT = 4,
        FORCE = 5,
        RELEASE = 6,
        CANCEL = 7,
        RETURN_EVENT = 0x1000,
    }
}

impl VpiDelay {
    /// The delay mode, without [`VpiDelay::RETURN_EVENT`].
    pub fn mode(self) -> Self {
        Self(self.0 & !Self::RETURN_EVENT.0)
    }
}

vpi_consts! {
    /// Scalar values.
    VpiScalar {
        ZERO = 0,
        ONE = 1,
        Z = 2,
        X = 3,
        H = 4,
        L = 5,
        DONT_CARE = 6,
    }
}

vpi_consts! {
    /// State when error happened.
    VpiErrorState {
        COMPILE = 1,
        PLI = 2,
        RUN = 3,
    }
}

vpi_consts! {
    /// Error severity levels.
    VpiErrorLevel {
        NOTICE = 1,
        WARNING = 2,
        ERROR = 3,
        SYSTEM = 4,
        INTERNAL = 5,
    }
}

vpi_consts! {
    /// Callback reasons.
    CbReason {
        VALUE_CHANGE = 1,
        STATEMENT = 2,
        FORCE = 3,
        RELEASE = 4,

        START_SIM_TIME = 5,
        READ_WRITE_SYNCH = 6,
        READ_ONLY_SYNCH = 7,
        NEXT_SIM_TIME = 8,
        AFTER_DELAY = 9,

        END_OF_COMPILE = 10,
        START_OF_SIMULATION = 11,
        END_OF_SIMULATION = 12,
    }
}
