//! Child process construction, spawning, and captured output handles.

use super::{
    command_output, exit_code, pith_store_process_handle, process_output_handles,
    ProcessOutputHandle, NEXT_PROCESS_OUTPUT_HANDLE,
};
use crate::collections::list::PithList;
use crate::ffi_util::{named_result, with_cstr_str, with_cstr_str_or_empty, ResultPair};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

unsafe fn pith_optional_cstring(ptr: *const i8) -> String {
    // SAFETY: Caller guarantees `ptr` is null or a valid null-terminated C string.
    unsafe { with_cstr_str_or_empty(ptr, str::to_owned) }
}

unsafe fn pith_required_cstring(ptr: *const i8) -> Option<String> {
    // SAFETY: Caller guarantees `ptr` is null or a valid null-terminated C string.
    unsafe { with_cstr_str(ptr, |text| (!text.is_empty()).then(|| text.to_owned())) }.flatten()
}

unsafe fn pith_string_list_to_vec(list: PithList) -> Vec<String> {
    let len = crate::collections::list::pith_list_len(list);
    let mut values = Vec::with_capacity(len.max(0) as usize);
    let mut i = 0;
    while i < len {
        // SAFETY: `i` is in `0..len` for `list`; caller guarantees elements are valid C strings or null.
        let ptr = unsafe { crate::collections::list::pith_list_get_value(list, i) } as *const i8;
        // SAFETY: Preconditions forwarded from caller.
        values.push(unsafe { pith_optional_cstring(ptr) });
        i += 1;
    }
    values
}

pub(super) fn pith_store_process_output(status: i64, stdout: String, stderr: String) -> i64 {
    let handle = NEXT_PROCESS_OUTPUT_HANDLE.fetch_add(1, Ordering::Relaxed);
    let entry = ProcessOutputHandle {
        status,
        stdout,
        stderr,
    };
    crate::sync::lock(process_output_handles()).insert(handle, entry);
    handle
}
fn build_command_from_parts(
    program_text: &str,
    args: Vec<String>,
    cwd_text: String,
    keys: Vec<String>,
    values: Vec<String>,
) -> Result<Command, String> {
    let mut command = Command::new(program_text);
    // before the per-command overrides below, so an override the caller named
    // wins over what the program set process-wide.
    crate::env_overlay::apply(&mut command);

    for arg in args {
        command.arg(arg);
    }

    if !cwd_text.is_empty() {
        command.current_dir(cwd_text);
    }

    for (key, value) in keys.into_iter().zip(values.into_iter()) {
        if !crate::env_overlay::is_valid_name(&key) || value.contains('\0') {
            return Err(format!("invalid environment variable {key:?}"));
        }
        command.env(key, value);
    }

    Ok(command)
}

/// build the command a caller described by its parts, hand it to `run`, and pack
/// what came of it. a failure names the program.
unsafe fn run_argv_command(
    builtin: &str,
    program: *const i8,
    argv: PithList,
    cwd: *const i8,
    env_keys: PithList,
    env_values: PithList,
    run: fn(Command) -> Result<i64, String>,
) -> ResultPair {
    // SAFETY: Caller guarantees `program`, `cwd`, and all list elements are valid C strings or null.
    let Some(program_text) = (unsafe { pith_required_cstring(program) }) else {
        return named_result(builtin, "", Err("no program named".to_string()));
    };
    // SAFETY: Preconditions forwarded from caller.
    let args = unsafe { pith_string_list_to_vec(argv) };
    // SAFETY: Preconditions forwarded from caller.
    let cwd_text = unsafe { pith_optional_cstring(cwd) };
    // SAFETY: Preconditions forwarded from caller.
    let keys = unsafe { pith_string_list_to_vec(env_keys) };
    // SAFETY: Preconditions forwarded from caller.
    let values = unsafe { pith_string_list_to_vec(env_values) };
    let outcome =
        build_command_from_parts(&program_text, args, cwd_text, keys, values).and_then(run);
    named_result(builtin, &program_text, outcome)
}

/// the shell `process_spawn` runs its command line with. a failure names it and
/// not the command line, which can hold a password.
const SHELL: &str = "/bin/sh";

fn process_spawn_shell(cmd_str: &str) -> Result<i64, String> {
    let mut command = Command::new(SHELL);
    crate::env_overlay::apply(&mut command);
    command.arg("-lc").arg(cmd_str);
    spawn_piped_command(command)
}

fn spawn_piped_command(mut command: Command) -> Result<i64, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn_attached_command(command)
}

/// start a child on this process's own input, output and error streams, except
/// those that `command` sets.
fn spawn_attached_command(mut command: Command) -> Result<i64, String> {
    command.spawn().map(pith_store_process_handle).map_err(|err| err.to_string())
}

fn run_output_command(command: Command) -> Result<i64, String> {
    // the child runs to completion on a pool thread (or inline, off green); the
    // pith-visible handle is built here either way.
    let output = command_output(command)?;
    let status = exit_code(output.status);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    Ok(pith_store_process_output(status, stdout, stderr))
}

/// Spawn a child process and return a process handle
///
/// # Safety
/// cmd must be a valid null-terminated C string
#[no_mangle]
pub unsafe extern "C" fn pith_process_spawn(cmd: *const i8) -> ResultPair {
    // SAFETY: Caller guarantees `cmd` is null or a valid null-terminated C string.
    let spawned = unsafe { with_cstr_str(cmd, process_spawn_shell) }
        .unwrap_or_else(|| Err(INVALID_COMMAND.to_string()));
    named_result("process_spawn", SHELL, spawned)
}

#[no_mangle]
pub unsafe extern "C" fn pith_process_spawn_argv(
    program: *const i8,
    argv: PithList,
    cwd: *const i8,
    env_keys: PithList,
    env_values: PithList,
    attached: i64,
) -> ResultPair {
    let spawn = if attached == 0 { spawn_piped_command } else { spawn_attached_command };
    // SAFETY: Caller guarantees `program`, `cwd`, and all list elements are valid C strings or null.
    unsafe { run_argv_command("process_spawn_argv", program, argv, cwd, env_keys, env_values, spawn) }
}

#[no_mangle]
pub unsafe extern "C" fn pith_process_output_argv(
    program: *const i8,
    argv: PithList,
    cwd: *const i8,
    env_keys: PithList,
    env_values: PithList,
) -> ResultPair {
    // SAFETY: Caller guarantees `program`, `cwd`, and all list elements are valid C strings or null.
    unsafe {
        run_argv_command("process_output_argv", program, argv, cwd, env_keys, env_values, run_output_command)
    }
}

#[no_mangle]
pub extern "C" fn pith_process_output_status(handle: i64) -> i64 {
    if handle <= 0 {
        return -1;
    }
    let outputs = crate::sync::lock(process_output_handles());
    let Some(entry) = outputs.get(&handle) else {
        return -1;
    };
    entry.status
}

#[no_mangle]
pub extern "C" fn pith_process_output_close(handle: i64) {
    crate::sync::lock(process_output_handles()).remove(&handle);
}

#[no_mangle]
pub extern "C" fn pith_process_output_stdout(handle: i64) -> *mut i8 {
    if handle <= 0 {
        return std::ptr::null_mut();
    }
    let outputs = crate::sync::lock(process_output_handles());
    let Some(entry) = outputs.get(&handle) else {
        return std::ptr::null_mut();
    };
    crate::pith_strdup_string(&entry.stdout)
}

#[no_mangle]
pub extern "C" fn pith_process_output_stderr(handle: i64) -> *mut i8 {
    if handle <= 0 {
        return std::ptr::null_mut();
    }
    let outputs = crate::sync::lock(process_output_handles());
    let Some(entry) = outputs.get(&handle) else {
        return std::ptr::null_mut();
    };
    crate::pith_strdup_string(&entry.stderr)
}

/// the reason a command line gives when it is null or not utf-8.
const INVALID_COMMAND: &str = "the command is not valid UTF-8";

fn exec_output_impl(cmd_str: &str) -> ResultPair {
    let mut parts = cmd_str.split_whitespace();
    let Some(program) = parts.next() else {
        return named_result("exec_output", "", Err("no program named".to_string()));
    };
    let mut command = Command::new(program);
    crate::env_overlay::apply(&mut command);
    command.args(parts);
    // only stdout comes back, so there is no status to carry a signal death
    // in. a child that a signal ended fails the call rather than handing back
    // whatever it wrote before it died as if it had finished. an ordinary
    // nonzero exit still returns its stdout, as it always has.
    let stdout = command_output(command).and_then(|output| match output.status.code() {
        Some(_) => Ok(crate::pith_copy_bytes_to_cstring(&output.stdout) as i64),
        None => Err(output.status.to_string()),
    });
    named_result("exec_output", program, stdout)
}

/// Run a command, split on whitespace with no shell, and return its stdout as a
/// C string. A failure names the program and not its arguments, which can hold
/// a password.
///
/// the child runs to completion via the process pool (see `process`), so a
/// green worker is not held for however long the command takes.
#[no_mangle]
pub unsafe extern "C" fn pith_exec_output(cmd: *const i8) -> ResultPair {
    // SAFETY: `cmd` is null or a valid null-terminated C string.
    unsafe { with_cstr_str(cmd, exec_output_impl) }.unwrap_or_else(|| {
        named_result("exec_output", "", Err(INVALID_COMMAND.to_string()))
    })
}
