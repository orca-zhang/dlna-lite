use crate::{Result, config::Config, server};
use std::{
    ffi::{CStr, c_char, c_void},
    panic::{UnwindSafe, catch_unwind},
    ptr,
    sync::mpsc,
    thread::{self, JoinHandle},
};
use tokio::sync::oneshot;

struct Instance {
    stop: oneshot::Sender<()>,
    worker: JoinHandle<Result<()>>,
}

#[unsafe(no_mangle)]
pub extern "C" fn dlna_lite_abi_version() -> u32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlna_lite_start(
    path: *const c_char,
    port_out: *mut u16,
    error: *mut c_char,
    error_capacity: usize,
) -> *mut c_void {
    let outcome = invoke(|| {
        if path.is_null() {
            return Err("config path is required".into());
        }
        // The caller supplies a NUL-terminated path valid for this call.
        let path = unsafe { CStr::from_ptr(path) }.to_str()?;
        start(Config::load(path)?)
    });
    // The caller owns the optional output buffers and keeps them writable for this call.
    unsafe {
        match outcome {
            Ok((instance, port)) => {
                if !port_out.is_null() {
                    port_out.write(port);
                }
                write_error(error, error_capacity, "");
                Box::into_raw(Box::new(instance)).cast()
            }
            Err(err) => {
                write_error(error, error_capacity, &err.to_string());
                ptr::null_mut()
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlna_lite_stop(
    handle: *mut c_void,
    error: *mut c_char,
    error_capacity: usize,
) -> i32 {
    let outcome = invoke(|| {
        if handle.is_null() {
            return Err("service handle is required".into());
        }
        // The caller transfers ownership of the live handle returned by dlna_lite_start.
        let Instance { stop, worker } = *unsafe { Box::from_raw(handle.cast::<Instance>()) };
        let _ = stop.send(());
        join(worker)
    });
    let (status, message) = match outcome {
        Ok(()) => (0, String::new()),
        Err(err) => (-1, err.to_string()),
    };
    unsafe { write_error(error, error_capacity, &message) };
    status
}

fn invoke<T>(call: impl FnOnce() -> Result<T> + UnwindSafe) -> Result<T> {
    catch_unwind(call).map_err(|_| "dlna-lite panicked")?
}

fn start(config: Config) -> Result<(Instance, u16)> {
    let (stop, stopped) = oneshot::channel();
    let (ready, wait) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("dlna-lite".into())
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(server::serve_with_ready(
                    config,
                    None,
                    Vec::new(),
                    async {
                        let _ = stopped.await;
                    },
                    move |port| {
                        let _ = ready.send(port);
                    },
                ))
        })?;
    match wait.recv() {
        Ok(port) => Ok((Instance { stop, worker }, port)),
        Err(_) => {
            join(worker)?;
            Err("dlna-lite stopped during startup".into())
        }
    }
}

fn join(worker: JoinHandle<Result<()>>) -> Result<()> {
    worker.join().map_err(|_| "dlna-lite worker panicked")?
}

unsafe fn write_error(buffer: *mut c_char, capacity: usize, message: &str) {
    if buffer.is_null() || capacity == 0 {
        return;
    }
    let mut len = message.len().min(capacity - 1);
    while !message.is_char_boundary(len) {
        len -= 1;
    }
    unsafe {
        ptr::copy_nonoverlapping(message.as_ptr(), buffer.cast(), len);
        buffer.add(len).write(0);
    }
}
