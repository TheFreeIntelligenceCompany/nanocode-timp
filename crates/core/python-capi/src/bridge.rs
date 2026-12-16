use std::{
    cell::{Cell, RefCell, UnsafeCell},
    ffi::{CStr, CString, c_char, c_int, c_ulong, c_void},
    mem::{offset_of, size_of},
    ptr::{NonNull, addr_of, null, null_mut},
    slice,
    sync::atomic::{AtomicPtr, Ordering},
};

use rustpython_vm::{
    AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    builtins::{
        PyBaseExceptionRef, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PySlice, PyStr,
        PyTuple, PyType, PyTypeRef,
    },
    class::PyClassImpl,
    common::wtf8::{CodePoint, Wtf8Buf},
    pyclass,
    types::PyTypeFlags,
};

use crate::{
    abi::*,
    heap::{self, Kind},
};

const fn type_object(name: &'static CStr, basicsize: usize, flags: c_ulong) -> Type {
    Type {
        base: VarObject {
            base: Object {
                refcnt: IMMORTAL,
                ty: addr_of!(PyType_Type).cast::<Type>().cast_mut(),
            },
            size: 0,
        },
        name: name.as_ptr(),
        basicsize: basicsize as isize,
        itemsize: 0,
        dealloc: Some(dealloc),
        vectorcall_offset: 0,
        getattr: null(),
        setattr: null(),
        as_async: null(),
        repr: None,
        as_number: null_mut(),
        as_sequence: null_mut(),
        as_mapping: null_mut(),
        hash: None,
        call: None,
        str: None,
        getattro: None,
        setattro: None,
        as_buffer: null(),
        flags: flags | TPFLAGS_READY,
        doc: null(),
        traverse: null(),
        clear: null(),
        richcompare: None,
        weaklistoffset: 0,
        iter: None,
        iternext: None,
        methods: null_mut(),
        members: null_mut(),
        getset: null_mut(),
        base_type: null_mut(),
        dict: null_mut(),
        descr_get: null(),
        descr_set: null(),
        dictoffset: 0,
        init: None,
        alloc: Some(crate::types::PyType_GenericAlloc),
        new: None,
        free: Some(heap::PyObject_Free),
        is_gc: null(),
        bases: null_mut(),
        mro: null_mut(),
        cache: null_mut(),
        subclasses: null_mut(),
        weaklist: null_mut(),
        del: None,
        version_tag: 0,
        finalize: None,
        vectorcall: null(),
        watched: 0,
        versions_used: 0,
    }
}

macro_rules! static_types {
    ($($name:ident = $text:literal, $layout:ty, $flags:expr, $field:ident;)*) => {
        $(
            #[unsafe(no_mangle)]
            pub static $name: Shared<Type> = Shared(UnsafeCell::new(type_object($text, size_of::<$layout>(), $flags)));
        )*
        fn register_types(vm: &VirtualMachine) {
            $(
                register_type($name.get(), vm.ctx.types.$field);
                forward_slots($name.get(), vm.ctx.types.$field, vm);
            )*
        }
    };
}

static_types! {
    PyType_Type = c"type", Type, TPFLAGS_TYPE_SUBCLASS | TPFLAGS_BASETYPE, type_type;
    PyBaseObject_Type = c"object", Object, TPFLAGS_BASETYPE, object_type;
    PyLong_Type = c"int", Long, TPFLAGS_LONG_SUBCLASS | TPFLAGS_BASETYPE, int_type;
    PyBool_Type = c"bool", Long, TPFLAGS_LONG_SUBCLASS, bool_type;
    PyFloat_Type = c"float", Float, TPFLAGS_BASETYPE, float_type;
    PyComplex_Type = c"complex", Object, TPFLAGS_BASETYPE, complex_type;
    PyUnicode_Type = c"str", Compact, TPFLAGS_UNICODE_SUBCLASS | TPFLAGS_BASETYPE, str_type;
    PyBytes_Type = c"bytes", Bytes, TPFLAGS_BYTES_SUBCLASS | TPFLAGS_BASETYPE, bytes_type;
    PyByteArray_Type = c"bytearray", Object, TPFLAGS_BASETYPE, bytearray_type;
    PyMemoryView_Type = c"memoryview", Object, 0, memoryview_type;
    PyTuple_Type = c"tuple", Tuple, TPFLAGS_TUPLE_SUBCLASS | TPFLAGS_BASETYPE, tuple_type;
    PyList_Type = c"list", List, TPFLAGS_LIST_SUBCLASS | TPFLAGS_BASETYPE, list_type;
    PyDict_Type = c"dict", Dict, TPFLAGS_DICT_SUBCLASS | TPFLAGS_BASETYPE, dict_type;
    PySet_Type = c"set", Object, TPFLAGS_BASETYPE, set_type;
    PyFrozenSet_Type = c"frozenset", Object, TPFLAGS_BASETYPE, frozenset_type;
    PySlice_Type = c"slice", SliceObject, 0, slice_type;
    PyRange_Type = c"range", Object, 0, range_type;
    PyTraceBack_Type = c"traceback", Object, 0, traceback_type;
    PyModule_Type = c"module", Object, TPFLAGS_BASETYPE, module_type;
    PyProperty_Type = c"property", Object, TPFLAGS_BASETYPE, property_type;
    PyCapsule_Type = c"PyCapsule", Object, 0, capsule_type;
    PyCFunction_Type = c"builtin_function_or_method", Object, 0, builtin_function_or_method_type;
    PyMethod_Type = c"method", Object, 0, bound_method_type;
    PyMethodDescr_Type = c"method_descriptor", Object, 0, method_descriptor_type;
    PyGen_Type = c"generator", Object, 0, generator_type;
    PyStaticMethod_Type = c"staticmethod", Object, TPFLAGS_BASETYPE, staticmethod_type;
    PyClassMethod_Type = c"classmethod", Object, TPFLAGS_BASETYPE, classmethod_type;
    _PyNone_Type = c"NoneType", Object, 0, none_type;
    PyEllipsis_Type = c"ellipsis", Object, 0, ellipsis_type;
    _PyNotImplemented_Type = c"NotImplementedType", Object, 0, not_implemented_type;
    PyDictProxy_Type = c"mappingproxy", Object, 0, mappingproxy_type;
    PyGetSetDescr_Type = c"getset_descriptor", Object, 0, getset_type;
    PyMemberDescr_Type = c"member_descriptor", Object, 0, member_descriptor_type;
}

#[unsafe(no_mangle)]
pub static PyModuleDef_Type: Shared<Type> = Shared(UnsafeCell::new(type_object(
    c"moduledef",
    size_of::<ModuleDef>(),
    0,
)));

const fn singleton(ty: *const Shared<Type>) -> Object {
    Object {
        refcnt: IMMORTAL,
        ty: ty.cast::<Type>().cast_mut(),
    }
}

const fn boolean(value: bool) -> Long {
    Long {
        base: singleton(addr_of!(PyBool_Type)),
        tag: if value {
            1 << LONG_NON_SIZE_BITS
        } else {
            LONG_SIGN_ZERO
        },
        digits: [value as u32],
    }
}

#[unsafe(no_mangle)]
pub static _Py_NoneStruct: Shared<Object> =
    Shared(UnsafeCell::new(singleton(addr_of!(_PyNone_Type))));
#[unsafe(no_mangle)]
pub static _Py_EllipsisObject: Shared<Object> =
    Shared(UnsafeCell::new(singleton(addr_of!(PyEllipsis_Type))));
#[unsafe(no_mangle)]
pub static _Py_NotImplementedStruct: Shared<Object> =
    Shared(UnsafeCell::new(singleton(addr_of!(_PyNotImplemented_Type))));
#[unsafe(no_mangle)]
pub static _Py_TrueStruct: Shared<Long> = Shared(UnsafeCell::new(boolean(true)));
#[unsafe(no_mangle)]
pub static _Py_FalseStruct: Shared<Long> = Shared(UnsafeCell::new(boolean(false)));

macro_rules! exceptions {
    ($($name:ident = $field:ident,)*) => {
        $(
            #[unsafe(no_mangle)]
            pub static $name: Shared<*mut Object> = Shared(UnsafeCell::new(null_mut()));
        )*
        fn register_exceptions(vm: &VirtualMachine) {
            $(
                unsafe { *$name.get() = type_pointer(vm, vm.ctx.exceptions.$field).cast() };
            )*
        }
    };
}

exceptions! {
    PyExc_BaseException = base_exception_type,
    PyExc_Exception = exception_type,
    PyExc_SystemExit = system_exit,
    PyExc_KeyboardInterrupt = keyboard_interrupt,
    PyExc_GeneratorExit = generator_exit,
    PyExc_StopIteration = stop_iteration,
    PyExc_StopAsyncIteration = stop_async_iteration,
    PyExc_ArithmeticError = arithmetic_error,
    PyExc_FloatingPointError = floating_point_error,
    PyExc_OverflowError = overflow_error,
    PyExc_ZeroDivisionError = zero_division_error,
    PyExc_AssertionError = assertion_error,
    PyExc_AttributeError = attribute_error,
    PyExc_BufferError = buffer_error,
    PyExc_EOFError = eof_error,
    PyExc_ImportError = import_error,
    PyExc_ModuleNotFoundError = module_not_found_error,
    PyExc_LookupError = lookup_error,
    PyExc_IndexError = index_error,
    PyExc_KeyError = key_error,
    PyExc_MemoryError = memory_error,
    PyExc_NameError = name_error,
    PyExc_UnboundLocalError = unbound_local_error,
    PyExc_OSError = os_error,
    PyExc_EnvironmentError = os_error,
    PyExc_IOError = os_error,
    PyExc_BlockingIOError = blocking_io_error,
    PyExc_ChildProcessError = child_process_error,
    PyExc_ConnectionError = connection_error,
    PyExc_BrokenPipeError = broken_pipe_error,
    PyExc_FileExistsError = file_exists_error,
    PyExc_FileNotFoundError = file_not_found_error,
    PyExc_InterruptedError = interrupted_error,
    PyExc_IsADirectoryError = is_a_directory_error,
    PyExc_NotADirectoryError = not_a_directory_error,
    PyExc_PermissionError = permission_error,
    PyExc_ProcessLookupError = process_lookup_error,
    PyExc_TimeoutError = timeout_error,
    PyExc_ReferenceError = reference_error,
    PyExc_RuntimeError = runtime_error,
    PyExc_NotImplementedError = not_implemented_error,
    PyExc_RecursionError = recursion_error,
    PyExc_SyntaxError = syntax_error,
    PyExc_IndentationError = indentation_error,
    PyExc_TabError = tab_error,
    PyExc_SystemError = system_error,
    PyExc_TypeError = type_error,
    PyExc_ValueError = value_error,
    PyExc_UnicodeError = unicode_error,
    PyExc_UnicodeDecodeError = unicode_decode_error,
    PyExc_UnicodeEncodeError = unicode_encode_error,
    PyExc_UnicodeTranslateError = unicode_translate_error,
    PyExc_Warning = warning,
    PyExc_DeprecationWarning = deprecation_warning,
    PyExc_PendingDeprecationWarning = pending_deprecation_warning,
    PyExc_RuntimeWarning = runtime_warning,
    PyExc_SyntaxWarning = syntax_warning,
    PyExc_UserWarning = user_warning,
    PyExc_FutureWarning = future_warning,
    PyExc_ImportWarning = import_warning,
    PyExc_UnicodeWarning = unicode_warning,
    PyExc_BytesWarning = bytes_warning,
    PyExc_ResourceWarning = resource_warning,
    PyExc_EncodingWarning = encoding_warning,
}

thread_local! {
    static MACHINE: Cell<*const VirtualMachine> = const { Cell::new(null()) };
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static READY: Cell<bool> = const { Cell::new(false) };
    static ERROR: RefCell<Option<PyBaseExceptionRef>> = const { RefCell::new(None) };
    static PROXIES: RefCell<crate::address::AddressMap<usize>> = const { RefCell::new(crate::address::map()) };
    static STATIC_TYPES: RefCell<crate::address::AddressMap<PyTypeRef>> = const { RefCell::new(crate::address::map()) };
    static C_TYPES: RefCell<crate::address::AddressMap<usize>> = const { RefCell::new(crate::address::map()) };
    static PROXY_TYPES: RefCell<crate::address::AddressSet> = const { RefCell::new(crate::address::set()) };
    static QUEUE: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static PARKED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static PARKED_SCAN: Cell<usize> = const { Cell::new(1) };
    static PARKED_HELD: Cell<isize> = const { Cell::new(0) };
}

const PARKED_HELD_STEP: isize = 1 << 20;

fn forward_slots(pointer: *mut Type, class: &Py<PyType>, vm: &VirtualMachine) {
    let has = |name: &'static str| class.get_attr(vm.ctx.intern_str(name)).is_some();
    unsafe {
        if (*pointer).iter.is_none() && has("__iter__") {
            (*pointer).iter = Some(crate::extra::forward_iter);
        }
        if (*pointer).iternext.is_none() && has("__next__") {
            (*pointer).iternext = Some(crate::extra::forward_iternext);
        }
        // C code reads the number slots directly (pybind11 converts to bool
        // through nb_bool, PyIndex_Check reads nb_index), so a builtin type
        // gets the ones its class defines, forwarded to the runtime.
        let (bool_, int, float, index) = (
            has("__bool__"),
            has("__int__"),
            has("__float__"),
            has("__index__"),
        );
        if (*pointer).as_number.is_null() && (bool_ || int || float || index) {
            let mut number: crate::abi::NumberMethods = std::mem::zeroed();
            if bool_ {
                number.bool = Some(crate::extra::forward_bool);
            }
            if int {
                number.int = Some(crate::extra::forward_int);
            }
            if float {
                number.float = Some(crate::extra::forward_float);
            }
            if index {
                number.index = Some(crate::extra::forward_index);
            }
            // int, float and complex also get their arithmetic, which C code
            // calls through the type (numpy's as_integer_ratio shifts through
            // PyLong_Type.tp_as_number->nb_lshift).
            let types = &vm.ctx.types;
            if [
                types.int_type,
                types.float_type,
                types.complex_type,
                types.bool_type,
            ]
            .iter()
            .any(|builtin| class.is(*builtin))
            {
                use crate::api::*;
                let binary: [(&'static str, &mut crate::abi::Binary, crate::abi::Binary); 13] = [
                    ("__add__", &mut number.add, Some(PyNumber_Add)),
                    ("__sub__", &mut number.subtract, Some(PyNumber_Subtract)),
                    ("__mul__", &mut number.multiply, Some(PyNumber_Multiply)),
                    ("__mod__", &mut number.remainder, Some(PyNumber_Remainder)),
                    (
                        "__divmod__",
                        &mut number.divmod,
                        Some(crate::extra::PyNumber_Divmod),
                    ),
                    ("__lshift__", &mut number.lshift, Some(PyNumber_Lshift)),
                    ("__rshift__", &mut number.rshift, Some(PyNumber_Rshift)),
                    ("__and__", &mut number.and, Some(PyNumber_And)),
                    ("__xor__", &mut number.xor, Some(PyNumber_Xor)),
                    ("__or__", &mut number.or, Some(PyNumber_Or)),
                    (
                        "__floordiv__",
                        &mut number.floor_divide,
                        Some(PyNumber_FloorDivide),
                    ),
                    (
                        "__truediv__",
                        &mut number.true_divide,
                        Some(PyNumber_TrueDivide),
                    ),
                    (
                        "__matmul__",
                        &mut number.matrix_multiply,
                        Some(PyNumber_MatrixMultiply),
                    ),
                ];
                for (name, slot, forward) in binary {
                    if has(name) {
                        *slot = forward;
                    }
                }
                let unary: [(&'static str, &mut crate::abi::Unary, crate::abi::Unary); 4] = [
                    (
                        "__neg__",
                        &mut number.negative,
                        Some(crate::extra::PyNumber_Negative),
                    ),
                    (
                        "__pos__",
                        &mut number.positive,
                        Some(crate::extra::PyNumber_Positive),
                    ),
                    (
                        "__abs__",
                        &mut number.absolute,
                        Some(crate::extra::PyNumber_Absolute),
                    ),
                    (
                        "__invert__",
                        &mut number.invert,
                        Some(crate::extra::PyNumber_Invert),
                    ),
                ];
                for (name, slot, forward) in unary {
                    if has(name) {
                        *slot = forward;
                    }
                }
                if has("__pow__") {
                    number.power = Some(crate::extra::PyNumber_Power);
                }
            }
            (*pointer).as_number = Box::leak(Box::new(number));
        }
    }
    let types = &vm.ctx.types;
    let new: Constructor = [
        (types.str_type, Some(crate::extra::new_str as _)),
        (types.bytes_type, Some(crate::extra::new_bytes as _)),
        (types.float_type, Some(crate::extra::new_float as _)),
        (types.int_type, Some(crate::extra::new_int as _)),
        (types.complex_type, Some(crate::extra::new_complex as _)),
        (types.tuple_type, Some(crate::extra::new_tuple as _)),
    ]
    .into_iter()
    .find_map(|(builtin, new)| class.is(builtin).then_some(new))
    .flatten();
    let new = new.or_else(|| datetime_base(vm, class).then_some(crate::extra::new_datetime as _));
    unsafe {
        if (*pointer).new.is_none() {
            (*pointer).new = new;
        }
    }
    let unary: Option<(Unary, Unary)> = if class.is(types.str_type) {
        Some((Some(crate::extra::repr_str), Some(crate::extra::str_str)))
    } else if class.is(types.bytes_type) {
        Some((
            Some(crate::extra::repr_bytes),
            Some(crate::extra::str_bytes),
        ))
    } else {
        None
    };
    unsafe {
        if let Some((repr, text)) = unary {
            if (*pointer).repr.is_none() {
                (*pointer).repr = repr;
            }
            if (*pointer).str.is_none() {
                (*pointer).str = text;
            }
            if (*pointer).dealloc.is_none() {
                (*pointer).dealloc = Some(crate::extra::dealloc_free);
            }
        }
        if class.is(types.object_type) && (*pointer).hash.is_none() {
            (*pointer).hash = Some(crate::extra::hash_identity);
        }
    }
}

fn register_type(pointer: *mut Type, class: &'static Py<PyType>) {
    STATIC_TYPES.with_borrow_mut(|types| types.insert(pointer as usize, class.to_owned()));
    C_TYPES.with_borrow_mut(|types| {
        types.insert(class as *const Py<PyType> as usize, pointer as usize)
    });
}

pub fn register_c_type(pointer: *mut Type, class: &PyTypeRef) {
    STATIC_TYPES.with_borrow_mut(|types| types.insert(pointer as usize, class.clone()));
    C_TYPES.with_borrow_mut(|types| {
        types.insert(
            class.as_object() as *const PyObject as usize,
            pointer as usize,
        )
    });
}

pub fn proxy_type(pointer: *mut Type) -> bool {
    PROXY_TYPES.with_borrow(|types| types.contains(&(pointer as usize)))
}

pub fn static_type(pointer: *mut Type) -> Option<PyTypeRef> {
    STATIC_TYPES.with_borrow(|types| types.get(&(pointer as usize)).cloned())
}

unsafe extern "C" {
    fn nanocode_builtin_slots();
}

fn ready(vm: &VirtualMachine) {
    if READY.replace(true) {
        return;
    }
    let _ = CObject::make_static_type();
    let _ = crate::buffer::CBuffer::make_static_type();
    register_types(vm);
    rustpython_vm::gc_state::set_host_holds(rustpython_vm::gc_state::HostHolds {
        visit: visit_parked,
        release: release_parked,
    });
    unsafe { nanocode_builtin_slots() };
    let dict_offset = crate::types::function(vm, "__dictoffset__", |vm, args| {
        let class = args
            .args
            .first()
            .cloned()
            .ok_or_else(|| vm.new_type_error("__dictoffset__ needs a type".to_owned()))?
            .downcast::<PyType>()
            .map_err(|_| vm.new_type_error("__dictoffset__ needs a type".to_owned()))?;
        let offset = if class.fast_issubclass(vm.ctx.types.type_type) {
            offset_of!(Type, dict) as isize
        } else {
            unsafe { (*type_pointer(vm, &class)).dictoffset }
        };
        Ok(vm.ctx.new_int(offset).into())
    });
    if let Ok(property) = vm
        .ctx
        .types
        .property_type
        .as_object()
        .call((dict_offset,), vm)
    {
        vm.ctx
            .types
            .type_type
            .set_attr(vm.ctx.intern_str("__dictoffset__"), property);
    }
    let type_type = vm.ctx.types.type_type;
    if let Some(original) = type_type.get_direct_attr(vm.ctx.intern_str("__basicsize__")) {
        let basic_size = crate::types::function(vm, "__basicsize__", move |vm, args| {
            let class = args
                .args
                .first()
                .cloned()
                .ok_or_else(|| vm.new_type_error("__basicsize__ needs a type".to_owned()))?;
            if let Some(ty) = class.downcast_ref::<PyType>() {
                let key = ty.as_object() as *const PyObject as usize;
                if let Some(pointer) = C_TYPES.with_borrow(|types| types.get(&key).copied())
                    && !PROXY_TYPES.with_borrow(|types| types.contains(&pointer))
                    && ((ty.fast_issubclass(CObject::class(&vm.ctx))
                        && !ty.is(CObject::class(&vm.ctx)))
                        || (!datetime_base(vm, ty) && datetime_kind(vm, ty).is_some()))
                {
                    let size = unsafe { (*(pointer as *mut Type)).basicsize };
                    return Ok(vm.ctx.new_int(size).into());
                }
            }
            vm.call_get_descriptor_specific(&original, Some(&class), Some(type_type.as_object()))
                .unwrap_or_else(|| Ok(original.clone()))
        });
        if let Ok(property) = vm
            .ctx
            .types
            .property_type
            .as_object()
            .call((basic_size,), vm)
        {
            type_type.set_attr(vm.ctx.intern_str("__basicsize__"), property);
        }
    }
    let object = PyBaseObject_Type.get();
    for pointer in STATIC_TYPES.with_borrow(|types| types.keys().copied().collect::<Vec<_>>()) {
        let ty = pointer as *mut Type;
        if ty != object {
            unsafe {
                (*ty).base_type = if ty == PyBool_Type.get() {
                    PyLong_Type.get()
                } else {
                    object
                }
            };
        }
    }
    register_exceptions(vm);
}

pub fn machine<'a>() -> Option<&'a VirtualMachine> {
    let pointer = MACHINE.get();
    (!pointer.is_null()).then(|| unsafe { &*pointer })
}

pub fn enter<R>(vm: &VirtualMachine, f: impl FnOnce() -> R) -> R {
    ready(vm);
    let previous = MACHINE.replace(vm);
    DEPTH.set(DEPTH.get() + 1);
    let result = f();
    DEPTH.set(DEPTH.get() - 1);
    MACHINE.set(previous);
    if DEPTH.get() == 0 {
        sweep();
    }
    result
}

pub fn with_machine<R>(f: impl FnOnce() -> R) -> R {
    if !MACHINE.get().is_null() {
        return f();
    }
    let Some(vm) = rustpython_vm::vm::thread::try_with_current_vm(|vm| vm as *const VirtualMachine)
    else {
        return f();
    };
    MACHINE.set(vm);
    DEPTH.set(DEPTH.get() + 1);
    let result = f();
    DEPTH.set(DEPTH.get() - 1);
    MACHINE.set(null());
    result
}

pub fn set_error(error: PyBaseExceptionRef) {
    ERROR.with_borrow_mut(|slot| *slot = Some(error));
}

pub fn take_error() -> Option<PyBaseExceptionRef> {
    ERROR.with_borrow_mut(Option::take)
}

pub fn current_error() -> Option<PyBaseExceptionRef> {
    ERROR.with_borrow(Clone::clone)
}

pub fn guard<T>(failed: T, f: impl FnOnce(&VirtualMachine) -> PyResult<T>) -> T {
    let Some(vm) = machine() else {
        return failed;
    };
    match f(vm) {
        Ok(value) => value,
        Err(error) => {
            set_error(error);
            failed
        }
    }
}

pub fn object(f: impl FnOnce(&VirtualMachine) -> PyResult<PyObjectRef>) -> *mut Object {
    guard(null_mut(), |vm| f(vm).map(|value| owned(vm, value)))
}

fn owned(vm: &VirtualMachine, value: PyObjectRef) -> *mut Object {
    if let Some(text) = value.downcast_ref_if_exact::<PyStr>(vm)
        && value.strong_count() == 1
        && let Some(bytes) = text.to_str().map(str::as_bytes)
        && decodable(bytes)
    {
        if let Some(pointer) = decoded(bytes) {
            return pointer;
        }
        let pointer = new_unicode(PyUnicode_Type.get(), bytes.len(), 0, 1);
        if !pointer.is_null() {
            unsafe {
                unicode_data(pointer).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                heap::header(pointer).kind.set(Kind::Pending);
            }
            remember_decoded(bytes, pointer);
            return pointer;
        }
    }
    new_ref(vm, &value)
}

pub fn borrowed_object(f: impl FnOnce(&VirtualMachine) -> PyResult<PyObjectRef>) -> *mut Object {
    guard(null_mut(), |vm| f(vm).map(|value| borrowed(vm, &value)))
}

pub fn status(f: impl FnOnce(&VirtualMachine) -> PyResult<()>) -> c_int {
    guard(-1, |vm| f(vm).map(|()| 0))
}

pub fn truth(f: impl FnOnce(&VirtualMachine) -> PyResult<bool>) -> c_int {
    guard(-1, |vm| f(vm).map(c_int::from))
}

pub fn size(f: impl FnOnce(&VirtualMachine) -> PyResult<usize>) -> isize {
    guard(-1, |vm| f(vm).map(|value| value as isize))
}

fn immortal(pointer: *mut Object) -> bool {
    let count = unsafe { (*pointer).refcnt };
    if size_of::<isize>() > size_of::<u32>() {
        (count as i32) < 0
    } else {
        count == IMMORTAL
    }
}

pub unsafe fn incref(pointer: *mut Object) {
    if !immortal(pointer) {
        unsafe { (*pointer).refcnt += 1 };
    }
}

pub unsafe fn decref(pointer: *mut Object) {
    if immortal(pointer) {
        return;
    }
    unsafe {
        (*pointer).refcnt -= 1;
        if (*pointer).refcnt == 0 {
            crate::api::_Py_Dealloc(pointer);
        }
    }
}

pub unsafe fn xdecref(pointer: *mut Object) {
    if !pointer.is_null() {
        unsafe { decref(pointer) };
    }
}

pub unsafe fn flags(pointer: *mut Object) -> c_ulong {
    unsafe {
        let ty = (*pointer).ty;
        if ty.is_null() { 0 } else { (*ty).flags }
    }
}

pub fn none() -> *mut Object {
    _Py_NoneStruct.get()
}

fn truth_pointer(value: bool) -> *mut Object {
    if value {
        _Py_TrueStruct.get().cast()
    } else {
        _Py_FalseStruct.get().cast()
    }
}

pub fn arg(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<PyObjectRef> {
    if pointer.is_null() {
        return Err(vm.new_system_error("NULL object passed to the C API".to_owned()));
    }
    unsafe { to_rust(vm, pointer) }
}

fn strong(link: *const PyObject) -> PyObjectRef {
    unsafe { &*link }.to_owned()
}

fn own(object: &PyObject) -> *const PyObject {
    object.to_owned().into_raw().as_ptr()
}

unsafe fn disown(link: *const PyObject) {
    if let Some(pointer) = NonNull::new(link.cast_mut()) {
        drop(unsafe { PyObjectRef::from_raw(pointer) });
    }
}

pub unsafe fn to_rust(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<PyObjectRef> {
    if pointer == none() {
        return Ok(vm.ctx.none());
    }
    if pointer == _Py_TrueStruct.get().cast() {
        return Ok(vm.ctx.new_bool(true).into());
    }
    if pointer == _Py_FalseStruct.get().cast() {
        return Ok(vm.ctx.new_bool(false).into());
    }
    if pointer == _Py_EllipsisObject.get() {
        return Ok(vm.ctx.ellipsis.clone().into());
    }
    if pointer == _Py_NotImplementedStruct.get() {
        return Ok(vm.ctx.not_implemented.clone().into());
    }
    if unsafe { flags(pointer) } & TPFLAGS_TYPE_SUBCLASS != 0 {
        if let Some(class) = static_type(pointer.cast()) {
            return Ok(class.into());
        }
        if !PROXY_TYPES.with_borrow(|types| types.contains(&(pointer as usize))) {
            return crate::types::c_type(vm, pointer.cast()).map(Into::into);
        }
    }
    let header = unsafe { heap::header(pointer) };
    match header.kind.get() {
        Kind::Proxy => Ok(strong(header.link.get())),
        Kind::Pending => unsafe { materialize(vm, pointer) },
        Kind::Plain | Kind::Instance => instance(vm, pointer),
    }
}

fn instance(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<PyObjectRef> {
    let header = unsafe { heap::header(pointer) };
    if header.kind.get() == Kind::Instance && !header.link.get().is_null() {
        return Ok(strong(header.link.get()));
    }
    let class = crate::types::c_type(vm, unsafe { (*pointer).ty })?;
    let offset = unsafe { (*(*pointer).ty).dictoffset };
    let stored = if offset > 0 {
        let slot = unsafe { *pointer.cast::<u8>().offset(offset).cast::<*mut Object>() };
        if slot.is_null() {
            None
        } else {
            Some(arg(vm, slot)?.downcast::<PyDict>().map_err(|_| {
                vm.new_type_error("the instance dict slot does not hold a dict".to_owned())
            })?)
        }
    } else {
        None
    };
    let dict = stored.or_else(|| {
        class
            .slots
            .flags
            .has_feature(PyTypeFlags::HAS_DICT)
            .then(|| vm.ctx.new_dict())
    });
    // A C subclass of float laid out as float (numpy.float64) gets a float
    // payload, so float's own methods and math's functions read its value,
    // and the C object mirrors it as a proxy does; the bridge finds the C
    // object of any payload through its proxy map.
    if class.fast_issubclass(vm.ctx.types.float_type)
        && unsafe { (*(*pointer).ty).basicsize } == size_of::<Float>() as isize
    {
        let value = unsafe { (*pointer.cast::<Float>()).value };
        let object: PyObjectRef = PyRef::new_ref(PyFloat::from(value), class, dict).into();
        attach(pointer, &object);
        return Ok(object);
    }
    // The same for complex (numpy.complex128: a header, then real and imag).
    if class.fast_issubclass(vm.ctx.types.complex_type)
        && unsafe { (*(*pointer).ty).basicsize }
            == (size_of::<Object>() + 2 * size_of::<f64>()) as isize
    {
        let parts = unsafe {
            pointer
                .cast::<u8>()
                .add(size_of::<Object>())
                .cast::<[f64; 2]>()
                .read()
        };
        let value = nanocode_numeric::Complex64::new(parts[0], parts[1]);
        let object: PyObjectRef =
            PyRef::new_ref(rustpython_vm::builtins::PyComplex::from(value), class, dict).into();
        attach(pointer, &object);
        return Ok(object);
    }
    if class.fast_issubclass(vm.ctx.types.bytes_type)
        && unsafe { (*(*pointer).ty).basicsize <= (*PyBytes_Type.get()).basicsize }
    {
        let bytes = pointer.cast::<Bytes>();
        let length = unsafe { (*bytes).base.size.unsigned_abs() };
        let data = unsafe { slice::from_raw_parts((*bytes).data.as_ptr().cast::<u8>(), length) };
        let object: PyObjectRef = PyRef::new_ref(PyBytes::from(data.to_vec()), class, dict).into();
        attach(pointer, &object);
        return Ok(object);
    }
    let wrapper = PyRef::new_ref(
        CObject {
            pointer: AtomicPtr::new(pointer),
        },
        class,
        dict,
    );
    unsafe { incref(pointer) };
    header.kind.set(Kind::Instance);
    header.link.set(wrapper.as_object() as *const PyObject);
    Ok(wrapper.into())
}

fn attach(pointer: *mut Object, object: &PyObject) {
    let header = unsafe { heap::header(pointer) };
    header.kind.set(Kind::Proxy);
    header.link.set(own(object));
    PROXIES.with_borrow_mut(|proxies| {
        proxies.insert(object as *const PyObject as usize, pointer as usize)
    });
}

pub fn units(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<Wtf8Buf> {
    let ascii = pointer.cast::<Ascii>();
    let (length, state) = unsafe { ((*ascii).length.unsigned_abs(), (*ascii).state) };
    if state & COMPACT == 0 {
        return Err(vm.new_system_error("the C API reads only compact str objects".to_owned()));
    }
    let data = unsafe { pointer.cast::<u8>().add(unicode_header(state & ASCII != 0)) };
    let mut out = Wtf8Buf::with_capacity(length);
    match (state & KIND_MASK) >> KIND_SHIFT {
        1 if state & ASCII != 0 => out.push_str(&String::from_utf8_lossy(unsafe {
            slice::from_raw_parts(data, length)
        })),
        1 => unsafe { slice::from_raw_parts(data, length) }
            .iter()
            .for_each(|&unit| out.push_char(char::from(unit))),
        2 => unsafe { slice::from_raw_parts(data.cast::<u16>(), length) }
            .iter()
            .for_each(|&unit| out.push(code_point(u32::from(unit)))),
        _ => unsafe { slice::from_raw_parts(data.cast::<u32>(), length) }
            .iter()
            .for_each(|&unit| out.push(code_point(unit))),
    }
    Ok(out)
}

pub fn code_point(value: u32) -> CodePoint {
    CodePoint::from_u32(value).unwrap_or(CodePoint::from_char(char::REPLACEMENT_CHARACTER))
}

unsafe fn materialize(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<PyObjectRef> {
    let flags = unsafe { flags(pointer) };
    let object: PyObjectRef = if flags & TPFLAGS_UNICODE_SUBCLASS != 0 {
        vm.ctx.new_str(units(vm, pointer)?).into()
    } else if flags & TPFLAGS_BYTES_SUBCLASS != 0 {
        let bytes = pointer.cast::<Bytes>();
        let length = unsafe { (*bytes).base.size.unsigned_abs() };
        let data = unsafe { slice::from_raw_parts((*bytes).data.as_ptr().cast::<u8>(), length) };
        vm.ctx.new_bytes(data.to_vec()).into()
    } else if flags & TPFLAGS_TUPLE_SUBCLASS != 0 {
        let tuple = pointer.cast::<Tuple>();
        let length = unsafe { (*tuple).base.size.unsigned_abs() };
        let items = unsafe { (*tuple).items.as_ptr() };
        vm.ctx.new_tuple(collect(vm, items, length)?).into()
    } else if flags & TPFLAGS_LIST_SUBCLASS != 0 {
        let list = pointer.cast::<List>();
        let length = unsafe { (*list).base.size.unsigned_abs() };
        vm.ctx
            .new_list(collect(vm, unsafe { (*list).items }, length)?)
            .into()
    } else {
        return Err(vm.new_system_error("the C API cannot read this object yet".to_owned()));
    };
    attach(pointer, &object);
    Ok(object)
}

fn collect(
    vm: &VirtualMachine,
    items: *const *mut Object,
    length: usize,
) -> PyResult<Vec<PyObjectRef>> {
    (0..length)
        .map(|index| arg(vm, unsafe { *items.add(index) }))
        .collect()
}

pub fn borrowed(vm: &VirtualMachine, object: &PyObject) -> *mut Object {
    if vm.is_none(object) {
        return none();
    }
    if object.class().is(vm.ctx.types.bool_type) {
        return truth_pointer(object.is(&vm.ctx.true_value));
    }
    if object.is(&vm.ctx.ellipsis) {
        return _Py_EllipsisObject.get();
    }
    if object.is(&vm.ctx.not_implemented) {
        return _Py_NotImplementedStruct.get();
    }
    if let Some(wrapper) = object.downcast_ref::<CObject>() {
        return wrapper.pointer();
    }
    if let Some(class) = object.downcast_ref::<PyType>() {
        return type_pointer(vm, class).cast();
    }
    let key = object as *const PyObject as usize;
    if let Some(pointer) = PROXIES.with_borrow(|proxies| proxies.get(&key).copied()) {
        let pointer = pointer as *mut Object;
        refresh(vm, object, pointer);
        return pointer;
    }
    let pointer = proxy(vm, object);
    attach(pointer, object);
    queue(pointer);
    pointer
}

pub fn new_ref(vm: &VirtualMachine, object: &PyObject) -> *mut Object {
    let pointer = borrowed(vm, object);
    unsafe { incref(pointer) };
    pointer
}

fn allocate_object(size: usize, ty: *mut Type, refcnt: isize) -> *mut Object {
    let pointer = heap::allocate(size, true).cast::<Object>();
    if pointer.is_null() {
        panic!("the C API could not allocate {size} bytes");
    }
    unsafe { pointer.write(Object { refcnt, ty }) };
    pointer
}

pub const fn unicode_header(ascii: bool) -> usize {
    if ascii {
        size_of::<Ascii>()
    } else {
        size_of::<Compact>()
    }
}

pub fn unicode_kind(max: u32) -> (usize, bool) {
    if max <= u32::from(u8::MAX >> 1) {
        (size_of::<u8>(), true)
    } else if max <= u32::from(u8::MAX) {
        (size_of::<u8>(), false)
    } else if max <= u32::from(u16::MAX) {
        (size_of::<u16>(), false)
    } else {
        (size_of::<u32>(), false)
    }
}

pub fn new_unicode(ty: *mut Type, length: usize, max: u32, refcnt: isize) -> *mut Object {
    let (kind, ascii) = unicode_kind(max);
    let ascii_flag = if ascii { ASCII } else { 0 };
    let basicsize = if ty.is_null() {
        0
    } else {
        unsafe { (*ty).basicsize }.unsigned_abs()
    };
    let legacy = basicsize > size_of::<Compact>();
    let pointer = if legacy {
        let pointer = allocate_object(basicsize, ty, refcnt);
        let data = heap::allocate((length + 1) * kind, true);
        unsafe {
            *pointer
                .cast::<u8>()
                .add(size_of::<Compact>())
                .cast::<*mut u8>() = data.cast();
        }
        pointer
    } else {
        allocate_object(unicode_header(ascii) + (length + 1) * kind, ty, refcnt)
    };
    unsafe {
        let head = pointer.cast::<Ascii>();
        (*head).length = length as isize;
        (*head).hash = -1;
        (*head).state =
            ((kind as u32) << KIND_SHIFT) | if legacy { 0 } else { COMPACT } | ascii_flag;
    }
    pointer
}

const DECODED_SLOTS: usize = 1 << 16;
const DECODED_MAX: usize = 48;

thread_local! {
    static DECODED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

fn decoded_slot(bytes: &[u8]) -> usize {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    (hash ^ (hash >> 15)) as usize & (DECODED_SLOTS - 1)
}

fn decodable(bytes: &[u8]) -> bool {
    bytes.len() <= DECODED_MAX && bytes.is_ascii()
}

pub fn decoded(bytes: &[u8]) -> Option<*mut Object> {
    if !decodable(bytes) {
        return None;
    }
    let slot = decoded_slot(bytes);
    [slot, slot ^ 1].into_iter().find_map(|slot| {
        let pointer =
            DECODED.with_borrow(|table| table.get(slot).copied().unwrap_or(0)) as *mut Object;
        decoded_at(pointer, bytes)
    })
}

fn decoded_at(pointer: *mut Object, bytes: &[u8]) -> Option<*mut Object> {
    if pointer.is_null() || unsafe { (*pointer).ty } != PyUnicode_Type.get() {
        return None;
    }
    let ascii = pointer.cast::<Ascii>();
    let (length, state) = unsafe { ((*ascii).length.unsigned_abs(), (*ascii).state) };
    if state & (COMPACT | ASCII) != COMPACT | ASCII || length != bytes.len() {
        return None;
    }
    let data = unsafe { slice::from_raw_parts(unicode_data(pointer), length) };
    if data != bytes {
        return None;
    }
    unsafe { incref(pointer) };
    Some(pointer)
}

pub fn remember_decoded(bytes: &[u8], pointer: *mut Object) {
    if pointer.is_null() || !decodable(bytes) || immortal(pointer) {
        return;
    }
    DECODED.with_borrow_mut(|table| {
        if table.is_empty() {
            table.resize(DECODED_SLOTS, 0);
        }
        let slot = decoded_slot(bytes) & !1;
        table[slot + 1] = table[slot];
        table[slot] = pointer as usize;
    });
}

fn forget_decoded(pointer: *mut Object) {
    let ascii = pointer.cast::<Ascii>();
    let (length, state) = unsafe { ((*ascii).length.unsigned_abs(), (*ascii).state) };
    if length > DECODED_MAX || state & (COMPACT | ASCII) != COMPACT | ASCII {
        return;
    }
    let bytes = unsafe { slice::from_raw_parts(unicode_data(pointer), length) };
    let slot = decoded_slot(bytes) & !1;
    let _ = DECODED.try_with(|table| {
        if let Ok(mut table) = table.try_borrow_mut() {
            for slot in [slot, slot + 1] {
                if table.get(slot).copied() == Some(pointer as usize) {
                    table[slot] = 0;
                }
            }
        }
    });
}

pub fn unicode_data(pointer: *mut Object) -> *mut u8 {
    let state = unsafe { (*pointer.cast::<Ascii>()).state };
    if state & COMPACT == 0 {
        return unsafe {
            *pointer
                .cast::<u8>()
                .add(size_of::<Compact>())
                .cast::<*mut u8>()
        };
    }
    unsafe { pointer.cast::<u8>().add(unicode_header(state & ASCII != 0)) }
}

pub fn fill_unicode(pointer: *mut Object, points: impl Iterator<Item = u32>) {
    let state = unsafe { (*pointer.cast::<Ascii>()).state };
    let data = unicode_data(pointer);
    for (index, point) in points.enumerate() {
        unsafe {
            match (state & KIND_MASK) >> KIND_SHIFT {
                1 => data.add(index).write(point as u8),
                2 => data.cast::<u16>().add(index).write(point as u16),
                _ => data.cast::<u32>().add(index).write(point),
            }
        }
    }
}

pub fn str_object(ty: *mut Type, text: &PyStr, refcnt: isize) -> *mut Object {
    let bytes = text.as_bytes();
    if bytes.is_ascii() {
        let pointer = new_unicode(ty, bytes.len(), 0, refcnt);
        unsafe { unicode_data(pointer).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        return pointer;
    }
    let points = || text.as_wtf8().code_points().map(CodePoint::to_u32);
    let (length, max) = points().fold((0, 0), |(length, max), point| (length + 1, max.max(point)));
    let pointer = new_unicode(ty, length, max, refcnt);
    fill_unicode(pointer, points());
    pointer
}

pub fn bytes_object(ty: *mut Type, data: &[u8], refcnt: isize) -> *mut Object {
    let pointer = allocate_object(offset_of!(Bytes, data) + data.len() + 1, ty, refcnt);
    unsafe {
        let bytes = pointer.cast::<Bytes>();
        (*bytes).base.size = data.len() as isize;
        (*bytes).hash = -1;
        (*bytes)
            .data
            .as_mut_ptr()
            .cast::<u8>()
            .copy_from_nonoverlapping(data.as_ptr(), data.len());
    }
    pointer
}

pub fn tuple_object(ty: *mut Type, length: usize, refcnt: isize) -> *mut Object {
    let pointer = allocate_object(
        offset_of!(Tuple, items) + length * size_of::<*mut Object>(),
        ty,
        refcnt,
    );
    unsafe { (*pointer.cast::<Tuple>()).base.size = length as isize };
    pointer
}

pub fn list_object(ty: *mut Type, length: usize, refcnt: isize) -> *mut Object {
    let pointer = allocate_object(size_of::<List>(), ty, refcnt);
    let items = heap::allocate(length * size_of::<*mut Object>(), true).cast::<*mut Object>();
    unsafe {
        let list = pointer.cast::<List>();
        (*list).base.size = length as isize;
        (*list).items = items;
        (*list).allocated = length as isize;
    }
    pointer
}

pub unsafe fn list_push(pointer: *mut Object, item: *mut Object) {
    let list = pointer.cast::<List>();
    unsafe {
        let length = (*list).base.size.unsigned_abs();
        if length as isize == (*list).allocated {
            let capacity = (length * 2).max(length + 1);
            (*list).items =
                heap::resize((*list).items.cast(), capacity * size_of::<*mut Object>()).cast();
            (*list).allocated = capacity as isize;
        }
        *(*list).items.add(length) = item;
        (*list).base.size = (length + 1) as isize;
    }
}

fn long_digits(value: &nanocode_numeric::BigInt) -> (usize, Vec<u32>) {
    let (sign, words) = value.to_u32_digits();
    let mask = (1u64 << DIGIT_BITS) - 1;
    let mut digits = Vec::new();
    let mut acc = 0u64;
    let mut have = 0;
    for word in words {
        acc |= u64::from(word) << have;
        have += u32::BITS;
        while have >= DIGIT_BITS {
            digits.push((acc & mask) as u32);
            acc >>= DIGIT_BITS;
            have -= DIGIT_BITS;
        }
    }
    if acc != 0 {
        digits.push(acc as u32);
    }
    while digits.last() == Some(&0) {
        digits.pop();
    }
    let sign = match sign {
        _ if digits.is_empty() => LONG_SIGN_ZERO,
        nanocode_numeric::Sign::Minus => LONG_SIGN_NEGATIVE,
        _ => 0,
    };
    (sign, digits)
}

fn proxy(vm: &VirtualMachine, object: &PyObject) -> *mut Object {
    let ty = type_pointer(vm, object.class());
    if let Some(text) = object.downcast_ref::<PyStr>() {
        return str_object(ty, text, 0);
    }
    if let Some(bytes) = object.downcast_ref::<PyBytes>() {
        return bytes_object(ty, bytes.as_bytes(), 0);
    }
    if let Some(int) = object.downcast_ref::<PyInt>() {
        let (sign, digits) = long_digits(int.as_bigint());
        let pointer = allocate_object(
            offset_of!(Long, digits) + digits.len().max(1) * size_of::<u32>(),
            ty,
            0,
        );
        unsafe {
            let long = pointer.cast::<Long>();
            (*long).tag = (digits.len() << LONG_NON_SIZE_BITS) | sign;
            (*long)
                .digits
                .as_mut_ptr()
                .copy_from_nonoverlapping(digits.as_ptr(), digits.len());
        }
        return pointer;
    }
    if let Some(float) = object.downcast_ref::<PyFloat>() {
        let pointer = allocate_object(size_of::<Float>(), ty, 0);
        unsafe { (*pointer.cast::<Float>()).value = float.to_f64() };
        return pointer;
    }
    if let Some(tuple) = object.downcast_ref::<PyTuple>() {
        let items = tuple.as_slice();
        let pointer = tuple_object(ty, items.len(), 0);
        for (index, item) in items.iter().enumerate() {
            unsafe {
                *(*pointer.cast::<Tuple>()).items.as_mut_ptr().add(index) = new_ref(vm, item)
            };
        }
        return pointer;
    }
    if let Some(list) = object.downcast_ref::<PyList>() {
        let items: Vec<PyObjectRef> = list.borrow_vec().to_vec();
        let pointer = list_object(ty, 0, 0);
        for item in &items {
            unsafe { list_push(pointer, new_ref(vm, item)) };
        }
        return pointer;
    }
    if object.downcast_ref::<PyByteArray>().is_some() {
        let pointer = allocate_object(size_of::<ByteArray>(), ty, 0);
        refresh(vm, object, pointer);
        return pointer;
    }
    if let Some(dict) = object.downcast_ref::<PyDict>() {
        let pointer = allocate_object(size_of::<Dict>(), ty, 0);
        unsafe { (*pointer.cast::<Dict>()).used = dict.__len__() as isize };
        return pointer;
    }
    if let Some(slice) = object.downcast_ref::<PySlice>() {
        let pointer = allocate_object(size_of::<SliceObject>(), ty, 0);
        let part = |value: Option<&PyObjectRef>| {
            value.map_or_else(
                || {
                    unsafe { incref(none()) };
                    none()
                },
                |value| new_ref(vm, value),
            )
        };
        unsafe {
            let target = pointer.cast::<SliceObject>();
            (*target).start = part(slice.start.as_ref());
            (*target).stop = part(Some(&slice.stop));
            (*target).step = part(slice.step.as_ref());
        }
        return pointer;
    }
    if let Some(pointer) = datetime_object(vm, object, ty) {
        return pointer;
    }
    let types = &vm.ctx.types;
    let class = object.class();
    let slot = if class.is(types.builtin_function_or_method_type) {
        Some(0)
    } else if class.is(types.method_descriptor_type)
        || class.is(types.getset_type)
        || class.is(types.member_descriptor_type)
    {
        Some(3)
    } else {
        None
    };
    if let Some(slot) = slot {
        return described(vm, object, ty, slot);
    }
    allocate_object(size_of::<Object>(), ty, 0)
}

fn described_slot(ty: *mut Type) -> Option<usize> {
    if ty == PyCFunction_Type.get() {
        Some(0)
    } else if ty == PyMethodDescr_Type.get()
        || ty == PyGetSetDescr_Type.get()
        || ty == PyMemberDescr_Type.get()
    {
        Some(3)
    } else {
        None
    }
}

fn described(vm: &VirtualMachine, object: &PyObject, ty: *mut Type, slot: usize) -> *mut Object {
    let words = size_of::<MemberDef>()
        .max(size_of::<GetSetDef>())
        .max(size_of::<MethodDef>());
    let definition = heap::allocate(words, true).cast::<*const c_char>();
    let name = object
        .get_attr("__name__", vm)
        .ok()
        .and_then(|name| name.downcast::<PyStr>().ok())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = std::ffi::CString::new(name).unwrap_or_default();
    unsafe { *definition = name.into_raw() };
    let pointer = allocate_object(size_of::<Object>() + 5 * size_of::<usize>(), ty, 0);
    unsafe {
        *pointer.add(1).cast::<*mut std::ffi::c_void>().add(slot) = definition.cast();
    }
    pointer
}

unsafe extern "C" {
    fn _Py_datetime_type(which: c_int) -> *mut Type;
}

fn datetime_kind(vm: &VirtualMachine, class: &Py<PyType>) -> Option<c_int> {
    if unsafe { _Py_datetime_type(0) }.is_null() {
        let base = class
            .mro_map_collect(|base| base.to_owned())
            .into_iter()
            .find(|base| datetime_base(vm, base))?;
        return Some(match &*base.name() {
            "datetime" => 0,
            "date" => 1,
            "time" => 2,
            _ => 3,
        });
    }
    (0..4).find(|&which| {
        static_type(unsafe { _Py_datetime_type(which) })
            .or_else(|| {
                arg(vm, unsafe { _Py_datetime_type(which) }.cast())
                    .ok()
                    .and_then(|class| class.downcast::<PyType>().ok())
            })
            .is_some_and(|base| class.fast_issubclass(&base))
    })
}

fn field(vm: &VirtualMachine, object: &PyObject, name: &str) -> PyResult {
    object
        .get_attr(&*vm.ctx.new_str(format!("_{name}")), vm)
        .or_else(|_| object.get_attr(&*vm.ctx.new_str(name), vm))
}

fn datetime_fields(
    vm: &VirtualMachine,
    object: &PyObject,
    names: &[&'static str],
) -> PyResult<Vec<u32>> {
    names
        .iter()
        .map(|name| field(vm, object, name)?.try_into_value::<u32>(vm))
        .collect()
}

fn layout_size(ty: *mut Type, size: usize) -> usize {
    size.max(unsafe { (*ty).basicsize }.unsigned_abs())
}

pub fn datetime_instance(
    vm: &VirtualMachine,
    object: &PyObject,
    ty: *mut Type,
) -> PyResult<*mut Object> {
    let pointer = datetime_object(vm, object, ty).ok_or_else(|| {
        vm.new_type_error("tp_new of a datetime base made no datetime".to_owned())
    })?;
    attach(pointer, object);
    unsafe { incref(pointer) };
    Ok(pointer)
}

pub fn datetime_base(vm: &VirtualMachine, class: &Py<PyType>) -> bool {
    let module = class
        .as_object()
        .get_attr("__module__", vm)
        .ok()
        .and_then(|module| module.downcast::<PyStr>().ok());
    module.is_some_and(|module| matches!(&*module.to_string_lossy(), "datetime" | "_pydatetime"))
        && matches!(&*class.name(), "date" | "datetime" | "time" | "timedelta")
}

fn datetime_object(vm: &VirtualMachine, object: &PyObject, ty: *mut Type) -> Option<*mut Object> {
    let kind = datetime_kind(vm, object.class())?;
    let tzinfo = |pointer: *mut Object, hastzinfo: *mut c_char, slot: *mut *mut Object| {
        let tz = field(vm, object, "tzinfo")
            .ok()
            .filter(|tz| !vm.is_none(tz));
        unsafe {
            *hastzinfo = c_char::from(tz.is_some());
            *slot = tz.map_or(null_mut(), |tz| borrowed(vm, &tz));
        }
        pointer
    };
    let fold = || {
        field(vm, object, "fold")
            .and_then(|fold| fold.try_into_value::<u8>(vm))
            .unwrap_or(0)
    };
    match kind {
        0 | 1 => {
            let mut names = vec!["year", "month", "day"];
            if kind == 0 {
                names.extend(["hour", "minute", "second", "microsecond"]);
            }
            let values = datetime_fields(vm, object, &names).ok()?;
            let mut data = [0u8; 10];
            data[..2].copy_from_slice(&(values[0] as u16).to_be_bytes());
            data[2] = values[1] as u8;
            data[3] = values[2] as u8;
            if kind == 0 {
                data[4] = values[3] as u8;
                data[5] = values[4] as u8;
                data[6] = values[5] as u8;
                data[7..].copy_from_slice(&values[6].to_be_bytes()[1..]);
            }
            let pointer = allocate_object(layout_size(ty, size_of::<DateTimeObject<10>>()), ty, 0);
            let target = pointer.cast::<DateTimeObject<10>>();
            unsafe {
                (*target).hashcode = -1;
                (*target).data = data;
            }
            if kind == 1 {
                return Some(pointer);
            }
            unsafe { (*target).fold = fold() };
            Some(tzinfo(
                pointer,
                unsafe { &raw mut (*target).hastzinfo },
                unsafe { &raw mut (*target).tzinfo },
            ))
        }
        2 => {
            let values =
                datetime_fields(vm, object, &["hour", "minute", "second", "microsecond"]).ok()?;
            let mut data = [0u8; 6];
            data[0] = values[0] as u8;
            data[1] = values[1] as u8;
            data[2] = values[2] as u8;
            data[3..].copy_from_slice(&values[3].to_be_bytes()[1..]);
            let pointer = allocate_object(layout_size(ty, size_of::<DateTimeObject<6>>()), ty, 0);
            let target = pointer.cast::<DateTimeObject<6>>();
            unsafe {
                (*target).hashcode = -1;
                (*target).data = data;
                (*target).fold = fold();
            }
            Some(tzinfo(
                pointer,
                unsafe { &raw mut (*target).hastzinfo },
                unsafe { &raw mut (*target).tzinfo },
            ))
        }
        _ => {
            let field = |name: &'static str| {
                field(vm, object, name)
                    .and_then(|value| value.try_into_value::<c_int>(vm))
                    .ok()
            };
            let (days, seconds, microseconds) =
                (field("days")?, field("seconds")?, field("microseconds")?);
            let pointer = allocate_object(layout_size(ty, size_of::<DeltaObject>()), ty, 0);
            let target = pointer.cast::<DeltaObject>();
            unsafe {
                (*target).hashcode = -1;
                (*target).days = days;
                (*target).seconds = seconds;
                (*target).microseconds = microseconds;
            }
            Some(pointer)
        }
    }
}

pub fn refresh(vm: &VirtualMachine, object: &PyObject, pointer: *mut Object) {
    if let Some(list) = object.downcast_ref::<PyList>() {
        let items: Vec<PyObjectRef> = list.borrow_vec().to_vec();
        let target = pointer.cast::<List>();
        unsafe {
            let length = (*target).base.size.unsigned_abs();
            let old: Vec<*mut Object> = (0..length)
                .map(|index| *(*target).items.add(index))
                .collect();
            (*target).base.size = 0;
            for item in &items {
                list_push(pointer, new_ref(vm, item));
            }
            old.into_iter().for_each(|item| xdecref(item));
        }
    } else if let Some(dict) = object.downcast_ref::<PyDict>() {
        unsafe { (*pointer.cast::<Dict>()).used = dict.__len__() as isize };
    } else if let Some(array) = object.downcast_ref::<PyByteArray>() {
        let data = array.borrow_buf();
        let start = if data.is_empty() {
            crate::api::_PyByteArray_empty_string.as_ptr().cast_mut()
        } else {
            data.as_ptr().cast::<c_char>().cast_mut()
        };
        let target = pointer.cast::<ByteArray>();
        unsafe {
            (*target).base.size = data.len() as isize;
            (*target).alloc = data.len() as isize + 1;
            (*target).bytes = start;
            (*target).start = start;
        }
    }
}

fn subclass_flags(vm: &VirtualMachine, class: &Py<PyType>) -> c_ulong {
    let types = &vm.ctx.types;
    [
        (types.int_type, TPFLAGS_LONG_SUBCLASS),
        (types.list_type, TPFLAGS_LIST_SUBCLASS),
        (types.tuple_type, TPFLAGS_TUPLE_SUBCLASS),
        (types.bytes_type, TPFLAGS_BYTES_SUBCLASS),
        (types.str_type, TPFLAGS_UNICODE_SUBCLASS),
        (types.dict_type, TPFLAGS_DICT_SUBCLASS),
        (
            vm.ctx.exceptions.base_exception_type,
            TPFLAGS_BASE_EXC_SUBCLASS,
        ),
        (types.type_type, TPFLAGS_TYPE_SUBCLASS),
    ]
    .into_iter()
    .filter(|(base, _)| class.fast_issubclass(*base))
    .fold(TPFLAGS_BASETYPE | TPFLAGS_HEAPTYPE, |flags, (_, flag)| {
        flags | flag
    })
}

fn builtin_pointer(vm: &VirtualMachine, class: &Py<PyType>) -> Option<*mut Type> {
    let types = &vm.ctx.types;
    [
        (types.str_type, PyUnicode_Type.get()),
        (types.int_type, PyLong_Type.get()),
        (types.float_type, PyFloat_Type.get()),
        (types.dict_type, PyDict_Type.get()),
        (types.list_type, PyList_Type.get()),
        (types.tuple_type, PyTuple_Type.get()),
        (types.bytes_type, PyBytes_Type.get()),
    ]
    .into_iter()
    .find_map(|(builtin, pointer)| class.is(builtin).then_some(pointer))
}

/// Modules CPython implements in C whose classes nanocode defines in Python
/// (decimal is _pydecimal, datetime _pydatetime, zoneinfo _pyzoneinfo): their
/// classes are static types in CPython.
const C_ACCELERATED_MODULES: &[&str] = &["datetime", "decimal", "zoneinfo"];

/// The tp_name CPython gives the class: a static type's dotted "module.name"
/// (builtins drop the module), a heap type's bare __name__. RustPython's native
/// types are static; so are the Python stand-ins for C accelerator modules, so
/// messages built from tp_name read "decimal.Decimal" and "datetime.date" as
/// they do in CPython.
fn type_name(vm: &VirtualMachine, class: &Py<PyType>) -> String {
    if !class.slots.flags.has_feature(PyTypeFlags::HEAPTYPE) {
        return class.slot_name().to_string();
    }
    let name = class.name().to_string();
    let module = class
        .as_object()
        .get_attr("__module__", vm)
        .ok()
        .and_then(|module| module.downcast::<PyStr>().ok())
        .map(|module| module.to_string_lossy().into_owned());
    match module {
        Some(module) if C_ACCELERATED_MODULES.contains(&module.as_str()) => {
            format!("{module}.{name}")
        }
        _ => name,
    }
}

pub fn type_pointer(vm: &VirtualMachine, class: &Py<PyType>) -> *mut Type {
    ready(vm);
    if let Some(pointer) = builtin_pointer(vm, class) {
        return pointer;
    }
    let key = class.as_object() as *const PyObject as usize;
    if let Some(pointer) = C_TYPES.with_borrow(|types| types.get(&key).copied()) {
        return pointer as *mut Type;
    }
    let mut base = class
        .base
        .deref()
        .map_or(null_mut(), |base| type_pointer(vm, base));
    if !base.is_null() && static_type(base).is_some() {
        for other in class.bases.read().iter().skip(1) {
            let other = type_pointer(vm, other);
            if static_type(other).is_some() && unsafe { (*other).basicsize > (*base).basicsize } {
                base = other;
            }
        }
    }
    let name = CString::new(type_name(vm, class))
        .unwrap_or_default()
        .into_raw();
    let pointer = heap::allocate(size_of::<Type>(), true).cast::<Type>();
    let derived = !base.is_null()
        && static_type(base).is_some()
        && (class.fast_issubclass(CObject::class(&vm.ctx))
            || (!datetime_base(vm, class) && datetime_kind(vm, class).is_some()));
    let mut template = if derived {
        let mut copy = unsafe { base.read() };
        copy.base = type_object(c"", 0, 0).base;
        copy.flags |= TPFLAGS_BASETYPE | TPFLAGS_HEAPTYPE;
        copy.dict = null_mut();
        copy.bases = null_mut();
        copy.mro = null_mut();
        copy.cache = null_mut();
        copy.subclasses = null_mut();
        copy.weaklist = null_mut();
        copy
    } else {
        type_object(c"", size_of::<Object>(), subclass_flags(vm, class))
    };
    template.name = name;
    template.base_type = base;
    let metaclass = class.class();
    if !metaclass.is(vm.ctx.types.type_type) {
        template.base.base.ty = type_pointer(vm, metaclass);
    }
    unsafe { pointer.write(template) };
    if !derived {
        forward_slots(pointer, class, vm);
    }
    if derived {
        STATIC_TYPES.with_borrow_mut(|types| types.insert(pointer as usize, class.to_owned()));
    }
    attach(pointer.cast(), class.as_object());
    PROXIES.with_borrow_mut(|proxies| proxies.remove(&key));
    C_TYPES.with_borrow_mut(|types| types.insert(key, pointer as usize));
    PROXY_TYPES.with_borrow_mut(|types| types.insert(pointer as usize));
    let mro: Vec<PyObjectRef> = class.mro_map_collect(|cls| cls.to_owned().into());
    let bases: Vec<PyObjectRef> = class
        .bases
        .read()
        .iter()
        .map(|base| base.clone().into())
        .collect();
    unsafe {
        (*pointer).mro = new_ref(vm, vm.ctx.new_tuple(mro).as_object());
        (*pointer).bases = new_ref(vm, vm.ctx.new_tuple(bases).as_object());
    }
    pointer
}

pub fn text(pointer: *const c_char) -> Option<&'static str> {
    if pointer.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(pointer) }.to_str().ok()
}

fn queue(pointer: *mut Object) {
    if !unsafe { heap::header(pointer) }.queued.replace(true) {
        QUEUE.with_borrow_mut(|queue| queue.push(pointer as usize));
    }
}

pub unsafe extern "C" fn dealloc(pointer: *mut Object) {
    match unsafe { heap::header(pointer) }.kind.get() {
        Kind::Proxy => queue(pointer),
        _ => unsafe { destroy(pointer) },
    }
}

unsafe fn destroy(pointer: *mut Object) {
    let flags = unsafe { flags(pointer) };
    unsafe {
        if flags & TPFLAGS_TUPLE_SUBCLASS != 0 {
            let tuple = pointer.cast::<Tuple>();
            for index in 0..(*tuple).base.size.unsigned_abs() {
                xdecref(*(*tuple).items.as_ptr().add(index));
            }
        } else if flags & TPFLAGS_LIST_SUBCLASS != 0 {
            let list = pointer.cast::<List>();
            for index in 0..(*list).base.size.unsigned_abs() {
                xdecref(*(*list).items.add(index));
            }
            heap::release((*list).items.cast());
        } else if flags & TPFLAGS_UNICODE_SUBCLASS != 0 {
            forget_decoded(pointer);
            let state = (*pointer.cast::<Ascii>()).state;
            if state & ASCII == 0 {
                heap::release((*pointer.cast::<Compact>()).utf8.cast());
            }
            if state & COMPACT == 0 {
                heap::release(unicode_data(pointer).cast());
            }
        } else if (*pointer).ty == PySlice_Type.get() {
            let target = pointer.cast::<SliceObject>();
            xdecref((*target).start);
            xdecref((*target).stop);
            xdecref((*target).step);
        } else if let Some(slot) = described_slot((*pointer).ty)
            && heap::header(pointer).kind.get() == Kind::Proxy
        {
            let definition = *pointer.add(1).cast::<*mut *mut c_char>().add(slot);
            if !definition.is_null() {
                if !(*definition).is_null() {
                    drop(CString::from_raw(*definition));
                }
                heap::release(definition.cast());
            }
        }
        heap::release(pointer.cast());
    }
}

fn idle_link(address: usize) -> Option<NonNull<PyObject>> {
    let pointer = address as *mut Object;
    let header = unsafe { heap::header(pointer) };
    if unsafe { (*pointer).refcnt } != 0 || header.kind.get() != Kind::Proxy {
        return None;
    }
    NonNull::new(header.link.get().cast_mut())
}

thread_local! {
    static SWEEPING: Cell<bool> = const { Cell::new(false) };
    static COLLECTING_C: Cell<bool> = const { Cell::new(false) };
    static GC_TRACKED: RefCell<std::collections::BTreeSet<usize>> = const { RefCell::new(std::collections::BTreeSet::new()) };
}

pub fn track_gc(pointer: *mut c_void) {
    if pointer.is_null() || heap::is_static(pointer) {
        return;
    }
    let header = unsafe { heap::header(pointer) };
    if !header.tracked.replace(true) {
        let _ = GC_TRACKED.try_with(|set| {
            if let Ok(mut set) = set.try_borrow_mut() {
                set.insert(pointer as usize);
            }
        });
    }
}

pub fn untrack_gc(pointer: *mut c_void) {
    if pointer.is_null() || heap::is_static(pointer) {
        return;
    }
    let header = unsafe { heap::header(pointer) };
    header.tracked.set(false);
    let _ = GC_TRACKED.try_with(|set| {
        if let Ok(mut set) = set.try_borrow_mut() {
            set.remove(&(pointer as usize));
        }
    });
}

pub fn retrack_gc(old: *mut c_void, new: *mut c_void) {
    if old.is_null() || new.is_null() {
        return;
    }
    let _ = GC_TRACKED.try_with(|set| {
        if let Ok(mut set) = set.try_borrow_mut() {
            set.remove(&(old as usize));
            set.insert(new as usize);
        }
    });
}

type VisitProc = unsafe extern "C" fn(*mut Object, *mut c_void) -> c_int;
type TraverseProc = unsafe extern "C" fn(*mut Object, VisitProc, *mut c_void) -> c_int;
type ClearProc = unsafe extern "C" fn(*mut Object) -> c_int;

unsafe extern "C" fn sub_gc_ref(child: *mut Object, arg: *mut c_void) -> c_int {
    if !child.is_null() {
        let refs = unsafe { &mut *(arg.cast::<std::collections::HashMap<usize, isize>>()) };
        if let Some(count) = refs.get_mut(&(child as usize)) {
            *count -= 1;
        }
    }
    0
}

unsafe extern "C" fn mark_reachable(child: *mut Object, arg: *mut c_void) -> c_int {
    if !child.is_null() {
        let state = unsafe {
            &mut *(arg.cast::<(
                &std::collections::HashMap<usize, isize>,
                &mut std::collections::HashSet<usize>,
                &mut Vec<usize>,
            )>())
        };
        let addr = child as usize;
        if state.0.contains_key(&addr) && state.1.insert(addr) {
            state.2.push(addr);
        }
    }
    0
}

fn collect_c_cycles() {
    if COLLECTING_C.replace(true) {
        return;
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = COLLECTING_C.try_with(|flag| flag.set(false));
        }
    }
    let _guard = Guard;
    let candidates: Vec<usize> = match GC_TRACKED.try_with(|set| {
        set.try_borrow()
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }) {
        Ok(list) => list,
        Err(_) => return,
    };
    if candidates.is_empty() {
        return;
    }
    let mut gc_refs = std::collections::HashMap::with_capacity(candidates.len());
    for addr in candidates {
        let ptr = addr as *mut Object;
        let header = unsafe { heap::header(ptr) };
        if header.kind.get() != Kind::Plain {
            continue;
        }
        let refcnt = unsafe { (*ptr).refcnt };
        let ty = unsafe { (*ptr).ty };
        if refcnt > 0 && !ty.is_null() && !unsafe { (*ty).traverse }.is_null() {
            gc_refs.insert(addr, refcnt);
        }
    }
    if gc_refs.is_empty() {
        return;
    }
    let addrs: Vec<usize> = gc_refs.keys().copied().collect();
    for &addr in &addrs {
        let ptr = addr as *mut Object;
        let traverse = unsafe { (*(*ptr).ty).traverse };
        if !traverse.is_null() {
            let traverse: TraverseProc = unsafe { std::mem::transmute(traverse) };
            let _ = unsafe { traverse(ptr, sub_gc_ref, (&raw mut gc_refs).cast()) };
        }
    }
    let mut reachable = std::collections::HashSet::new();
    let mut queue = Vec::new();
    for (&addr, &count) in &gc_refs {
        if count > 0 && reachable.insert(addr) {
            queue.push(addr);
        }
    }
    while let Some(addr) = queue.pop() {
        let ptr = addr as *mut Object;
        let traverse = unsafe { (*(*ptr).ty).traverse };
        if !traverse.is_null() {
            let traverse: TraverseProc = unsafe { std::mem::transmute(traverse) };
            let mut state = (&gc_refs, &mut reachable, &mut queue);
            let _ = unsafe { traverse(ptr, mark_reachable, (&raw mut state).cast()) };
        }
    }
    let garbage: Vec<*mut Object> = addrs
        .into_iter()
        .filter(|addr| !reachable.contains(addr))
        .map(|addr| addr as *mut Object)
        .collect();
    for &ptr in &garbage {
        untrack_gc(ptr.cast());
        unsafe { incref(ptr) };
    }
    for &ptr in &garbage {
        let ty = unsafe { (*ptr).ty };
        if !ty.is_null() {
            let clear = unsafe { (*ty).clear };
            if !clear.is_null() {
                let clear: ClearProc = unsafe { std::mem::transmute(clear) };
                let _ = unsafe { clear(ptr) };
            }
        }
    }
    for ptr in garbage {
        unsafe { decref(ptr) };
    }
}

fn idle() -> Vec<usize> {
    if SWEEPING.get() {
        return Vec::new();
    }
    let mut idle: Vec<usize> = PARKED.with(|parked| {
        parked
            .try_borrow()
            .map(|parked| parked.clone())
            .unwrap_or_default()
    });
    QUEUE.with(|queue| {
        if let Ok(queue) = queue.try_borrow() {
            idle.extend(queue.iter().copied());
        }
    });
    idle.sort_unstable();
    idle.dedup();
    idle
}

fn visit_parked(visit: &mut dyn FnMut(NonNull<PyObject>)) {
    idle().into_iter().filter_map(idle_link).for_each(visit);
}

fn release_parked(dead: &dyn Fn(NonNull<PyObject>) -> bool) {
    let released: Vec<(*mut Object, *const PyObject)> = idle()
        .into_iter()
        .filter_map(|address| {
            idle_link(address)
                .filter(|&link| dead(link))
                .map(|link| (address as *mut Object, link.as_ptr().cast_const()))
        })
        .collect();
    if released.is_empty() {
        collect_c_cycles();
        return;
    }
    let gone: std::collections::BTreeSet<usize> = released
        .iter()
        .map(|&(pointer, _)| pointer as usize)
        .collect();
    let Ok(()) = PARKED.with(|parked| {
        parked
            .try_borrow_mut()
            .map(|mut parked| parked.retain(|address| !gone.contains(address)))
    }) else {
        return;
    };
    let Ok(()) = QUEUE.with(|queue| {
        queue
            .try_borrow_mut()
            .map(|mut queue| queue.retain(|address| !gone.contains(address)))
    }) else {
        return;
    };
    PROXIES.with_borrow_mut(|proxies| {
        for &(pointer, link) in &released {
            if proxies.get(&(link as usize)).copied() == Some(pointer as usize) {
                proxies.remove(&(link as usize));
            }
        }
    });
    for &(pointer, _) in &released {
        let header = unsafe { heap::header(pointer) };
        header.parked.set(false);
        header.queued.set(false);
        header.link.set(null());
        unsafe { destroy(pointer) };
    }
    for (_, link) in released {
        unsafe { disown(link) };
    }
    collect_c_cycles();
}

fn sweep() {
    if SWEEPING.replace(true) {
        return;
    }
    sweep_queued();
    SWEEPING.set(false);
}

fn sweep_queued() {
    let mut rescan = false;
    loop {
        let mut batch = QUEUE.with_borrow_mut(std::mem::take);
        let held = rustpython_vm::vm::limit::held();
        if let Some(held) = held
            && held < PARKED_HELD.get()
        {
            PARKED_HELD.set(held);
        }
        let grown = held.is_some_and(|held| held >= PARKED_HELD.get() + PARKED_HELD_STEP);
        let parked_len = PARKED.with_borrow(Vec::len);
        if parked_len > 0 && (rescan || grown || parked_len >= PARKED_SCAN.get()) {
            rescan = false;
            if let Some(held) = held {
                PARKED_HELD.set(held);
            }
            let parked = PARKED.with_borrow_mut(std::mem::take);
            let mut kept = Vec::new();
            for address in parked {
                let header = unsafe { heap::header(address as *mut Object) };
                let link = header.link.get();
                let live = unsafe { (*(address as *mut Object)).refcnt } != 0
                    || header.kind.get() != Kind::Proxy
                    || link.is_null();
                if live {
                    header.parked.set(false);
                } else if unsafe { &*link }.strong_count() > 1 {
                    kept.push(address);
                } else {
                    header.parked.set(false);
                    if !header.queued.replace(true) {
                        batch.push(address);
                        rescan = true;
                    }
                }
            }
            PARKED_SCAN.set((2 * kept.len()).max(1));
            PARKED.with_borrow_mut(|parked| parked.extend(kept));
        }
        if batch.is_empty() {
            return;
        }
        let mut dead = Vec::new();
        for pointer in batch {
            let pointer = pointer as *mut Object;
            let header = unsafe { heap::header(pointer) };
            header.queued.set(false);
            if unsafe { (*pointer).refcnt } != 0 || header.kind.get() != Kind::Proxy {
                continue;
            }
            if unsafe { &*header.link.get() }.strong_count() > 1 {
                if !header.parked.replace(true) {
                    PARKED.with_borrow_mut(|parked| parked.push(pointer as usize));
                }
                continue;
            }
            if header.parked.replace(false) {
                PARKED.with_borrow_mut(|parked| {
                    parked.retain(|&address| address != pointer as usize)
                });
            }
            dead.push((pointer, header.link.replace(null())));
        }
        PROXIES.with_borrow_mut(|proxies| {
            for (_, link) in &dead {
                proxies.remove(&(*link as usize));
            }
        });
        for (pointer, _) in &dead {
            unsafe { destroy(*pointer) };
        }
        for (_, link) in dead {
            unsafe { disown(link) };
        }
    }
}

pub fn finish(vm: &VirtualMachine, result: *mut Object) -> PyResult {
    if result.is_null() {
        return Err(take_error().unwrap_or_else(|| {
            vm.new_system_error("error return without exception set".to_owned())
        }));
    }
    let object = unsafe { to_rust(vm, result) };
    unsafe { decref(result) };
    take_error();
    object
}

pub fn check(_vm: &VirtualMachine, result: isize) -> PyResult<isize> {
    if result == -1
        && let Some(error) = take_error()
    {
        return Err(error);
    }
    Ok(result)
}

#[pyclass(module = "_capi", name = "object", traverse = "manual")]
#[derive(Debug, PyPayload)]
pub struct CObject {
    pointer: AtomicPtr<Object>,
}

unsafe extern "C" fn visit_cobject_child(child: *mut Object, arg: *mut c_void) -> c_int {
    if child.is_null() || heap::is_static(child) {
        return 0;
    }
    let header = unsafe { heap::header(child) };
    if header.kind.get() != Kind::Proxy || unsafe { (*child).refcnt } != 1 {
        return 0;
    }
    let link = header.link.get();
    if !link.is_null() {
        let tracer = unsafe { &mut *(arg.cast::<&mut rustpython_vm::object::TraverseFn<'_>>()) };
        tracer(unsafe { &*link });
    }
    0
}

unsafe impl rustpython_vm::object::Traverse for CObject {
    fn traverse(&self, tracer_fn: &mut rustpython_vm::object::TraverseFn<'_>) {
        let pointer = self.pointer();
        if pointer.is_null() || heap::is_static(pointer) {
            return;
        }
        if unsafe { (*pointer).refcnt } != 1 {
            return;
        }
        let ty = unsafe { (*pointer).ty };
        if ty.is_null() {
            return;
        }
        let traverse = unsafe { (*ty).traverse };
        if !traverse.is_null() {
            let traverse: TraverseProc = unsafe { std::mem::transmute(traverse) };
            let mut slot: &mut rustpython_vm::object::TraverseFn<'_> = tracer_fn;
            let _ = unsafe { traverse(pointer, visit_cobject_child, (&raw mut slot).cast()) };
        }
    }

    fn clear(&mut self, _out: &mut Vec<PyObjectRef>) {
        let pointer = self.pointer();
        if pointer.is_null() || heap::is_static(pointer) {
            return;
        }
        let header = unsafe { heap::header(pointer) };
        let link = header.link.get();
        if header.kind.get() != Kind::Instance
            || link.is_null()
            || unsafe { (*link).strong_count() } == 0
            || unsafe { (*pointer).refcnt } != 1
        {
            return;
        }
        let ty = unsafe { (*pointer).ty };
        if ty.is_null() {
            return;
        }
        let clear = unsafe { (*ty).clear };
        if !clear.is_null() {
            let clear: ClearProc = unsafe { std::mem::transmute(clear) };
            let _ = unsafe { clear(pointer) };
        }
    }
}

#[pyclass(flags(BASETYPE))]
impl CObject {}

impl CObject {
    pub fn pointer(&self) -> *mut Object {
        self.pointer.load(Ordering::Relaxed)
    }
}

impl Drop for CObject {
    fn drop(&mut self) {
        let pointer = self.pointer();
        let header = unsafe { heap::header(pointer) };
        header.link.set(null());
        header.kind.set(Kind::Plain);
        unsafe { decref(pointer) };
    }
}
