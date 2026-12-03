//! Port of C++ `BundleLogging`.
//!
//! Provides the `_bundlelogging` Python module with a single `write` method.
//! When Python code calls `print()`, the stdout/stderr catchers (installed by
//! the `BundleInterface` constructor) call `_bundlelogging.write(is_stdout, msg)`.
//!
//! The C++ version uses a global `std::vector<std::string> lineParts`.
//! We use thread-local storage for safety.

use crate::python_interface::{
    my_py_true_struct, return_py_none, PyErr_Clear, PyMethodDef, PyModuleDef, PyModuleDef_Base,
    PyModule_Create2, PyObject, PyObject_Head, PyTuple_GetItem, PyUnicode_AsUTF8, METH_VARARGS,
    PYTHON_API_VERSION,
};
use crate::thread_bundle_map::get_current_thread_bundle;
use std::ffi::CStr;

thread_local! {
    static LINE_PARTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    static LINE_PARTS_OWNER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static LAST_MESSAGE: std::cell::RefCell<Option<(String, bool)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn get_last_log_message() -> Option<(String, bool)> {
    LAST_MESSAGE.with(|last| last.borrow().clone())
}

/// Clear the accumulated line parts and their owner for the current thread.
///
/// Called at the start of each bundle invocation so a partial line left by a
/// previous invocation of the same bundle is not merged into the next one.
pub(crate) fn clear_line_parts() {
    LINE_PARTS.with(|parts| parts.borrow_mut().clear());
    LINE_PARTS_OWNER.with(|owner| *owner.borrow_mut() = None);
}

/// The Python-callable `write(is_stdout, message)` function.
/// Mirrors C++ `writeLog` exactly.
// SAFETY: Called by Python C API with a valid `args` tuple (is_stdout, message).
// FFI calls (PyTuple_GetItem, PyUnicode_AsUTF8, Py_IncRef) operate on tuple
// items or Python singletons returned by helpers; null tuple items and null
// UTF-8 are guarded before use.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn write_log(_self: *mut PyObject, args: *mut PyObject) -> *mut PyObject {
    // Get the bundle hash for this thread
    let bundle_hash = get_current_thread_bundle().unwrap_or_else(|| "unknown".to_string());

    LINE_PARTS_OWNER.with(|owner| {
        let mut owner = owner.borrow_mut();
        if owner.as_deref() != Some(bundle_hash.as_str()) {
            LINE_PARTS.with(|parts| parts.borrow_mut().clear());
            *owner = Some(bundle_hash.clone());
        }
    });

    // Convert first argument to a bool (is_stdout)
    let arg_is_stdout_obj = PyTuple_GetItem(args, 0);
    let is_stdout = arg_is_stdout_obj == my_py_true_struct();

    // Convert the second argument to a string
    let arg_msg = PyTuple_GetItem(args, 1);
    if arg_msg.is_null() {
        // PyTuple_GetItem set an IndexError for the missing argument; clear it
        // so returning Py_None doesn't trip CPython's _Py_CheckFunctionResult
        // into a spurious "returned a result with an exception set" SystemError.
        PyErr_Clear();
        // Return Py_None with INCREF like C++
        return return_py_none();
    }
    let c_msg = PyUnicode_AsUTF8(arg_msg);

    if c_msg.is_null() {
        PyErr_Clear();
        // Return Py_None with INCREF like C++
        return return_py_none();
    }

    let msg = CStr::from_ptr(c_msg).to_string_lossy();

    // Don't write trailing newlines – accumulate line parts. Any message ending
    // in '\n' is a complete line: strip the trailing newline, append any
    // remaining content to the accumulated parts, then flush. This covers both
    // the exact "\n" case (flushes an empty line) and a single write such as
    // sys.stdout.write("...\n"), which would otherwise be silently dropped.
    if msg.ends_with('\n') {
        let mut full_message = format!("Bundle [{bundle_hash}]: ");
        LINE_PARTS.with(|parts| {
            let mut parts = parts.borrow_mut();
            let content = msg.strip_suffix('\n').unwrap_or_default();
            if !content.is_empty() {
                parts.push(content.to_string());
            }
            for part in parts.iter() {
                full_message.push_str(part);
            }
            parts.clear();
        });
        LINE_PARTS_OWNER.with(|owner| *owner.borrow_mut() = None);

        #[cfg(test)]
        LAST_MESSAGE.with(|last| {
            *last.borrow_mut() = Some((full_message.clone(), is_stdout));
        });

        if is_stdout {
            tracing::info!("{}", full_message);
        } else {
            tracing::error!("{}", full_message);
        }
    } else {
        LINE_PARTS.with(|parts| {
            parts.borrow_mut().push(msg.to_string());
        });
    }

    // Return Py_None with INCREF (matches C++ exactly)
    return_py_none()
}

static mut BUNDLE_LOGGING_METHODS: [PyMethodDef; 2] = [
    PyMethodDef {
        ml_name: c"write".as_ptr(),
        ml_meth: Some(write_log),
        ml_flags: METH_VARARGS,
        ml_doc: c"Writes the provided message to the client log file.".as_ptr(),
    },
    PyMethodDef {
        ml_name: std::ptr::null(),
        ml_meth: None,
        ml_flags: 0,
        ml_doc: std::ptr::null(),
    },
];

static mut BUNDLE_LOGGING_MODULE: PyModuleDef = PyModuleDef {
    m_base: PyModuleDef_Base {
        ob_base: PyObject_Head {
            ob_refcnt: 1,
            ob_type: std::ptr::null_mut(),
        },
        m_init: None,
        m_index: 0,
        m_copy: std::ptr::null_mut(),
    },
    m_name: c"_bundlelogging".as_ptr(),
    m_doc: std::ptr::null(),
    m_size: -1,
    m_methods: std::ptr::null_mut(),
    m_slots: std::ptr::null_mut(),
    m_traverse: std::ptr::null_mut(),
    m_clear: std::ptr::null_mut(),
    m_free: std::ptr::null_mut(),
};

// SAFETY: Called by Python interpreter during module import.
// Returns a new reference to the module on success, or null on error.
// All FFI calls (PyModule_Create2) follow Python C API ownership conventions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInit_bundlelogging() -> *mut PyObject {
    BUNDLE_LOGGING_MODULE.m_methods = (&raw mut BUNDLE_LOGGING_METHODS).cast::<PyMethodDef>();

    let module = PyModule_Create2(&raw mut BUNDLE_LOGGING_MODULE, PYTHON_API_VERSION);
    if module.is_null() {
        return std::ptr::null_mut();
    }
    module
}
