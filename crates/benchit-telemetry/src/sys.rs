//! The platform-specific parts of `benchit-telemetry run`: catching the signals (Unix) or console
//! control events (Windows) that would otherwise kill `run` before it closes its mark.
use std::process::{Child, ExitStatus};
use std::sync::atomic::Ordering;

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, _ctx: *mut libc::c_void) {
    crate::GOT_SIGNAL.store(sig, Ordering::SeqCst);
    let child = crate::CHILD_PID.load(Ordering::SeqCst);
    // SAFETY: only async-signal-safe operations (atomics and kill(2)) happen here, and `info`
    // is the valid pointer the kernel passes to an SA_SIGINFO handler.
    unsafe {
        // A terminal's Ctrl-C reaches the whole foreground process group, child included, so
        // forward only signals sent to us alone by kill(2) (si_code <= 0), not tty-generated ones.
        if child > 0 && !info.is_null() && (*info).si_code <= 0 {
            libc::kill(child, sig);
        }
    }
}

/// Make SIGINT/SIGTERM/SIGHUP record themselves instead of killing `run`, so it can always close
/// its mark and remove its fast-mode lease. Child processes get default dispositions back on exec.
#[cfg(unix)]
pub fn install_signal_handlers() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction is a valid starting point; the handler is async-signal-safe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

#[cfg(unix)]
pub fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGINT => "SIGINT".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGABRT => "SIGABRT".into(),
        other => format!("signal {other}"),
    }
}

/// Deliver `sig` to a child that was started after the signal already arrived.
#[cfg(unix)]
pub fn forward_early(child: &mut Child, sig: i32) {
    // SAFETY: plain kill(2) to the child we just spawned.
    unsafe { libc::kill(child.id() as i32, sig) };
}

/// The signal that ended the process, if one did.
#[cfg(unix)]
pub fn exit_signal(st: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    st.signal()
}

/// Behave like a normal Unix filter when piped into `head` etc.
#[cfg(unix)]
pub fn restore_default_sigpipe() {
    // SAFETY: called before any other threads exist; restores the default SIGPIPE action.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

// Windows: console control events stand in for signals, numbered like the Unix ones so the exit
// code is 128 + signal as on Linux (Ctrl-C is 130).
#[cfg(windows)]
const SIGINT: i32 = 2;
#[cfg(windows)]
const SIGTERM: i32 = 15;
#[cfg(windows)]
const SIGBREAK: i32 = 21;

#[cfg(windows)]
unsafe extern "system" fn on_ctrl_event(kind: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    let sig = match kind {
        CTRL_C_EVENT => SIGINT,
        CTRL_BREAK_EVENT => SIGBREAK,
        _ => SIGTERM, // console closed, logoff or shutdown
    };
    // Ctrl-C and Ctrl-Break reach every process on the console, the child included, so nothing is
    // forwarded; returning TRUE keeps the default handler from ending `run` before it closes its mark.
    crate::GOT_SIGNAL.store(sig, Ordering::SeqCst);
    1
}

/// Make Ctrl-C, Ctrl-Break and console close record themselves instead of killing `run`, so it
/// can always close its mark and remove its fast-mode lease.
#[cfg(windows)]
pub fn install_signal_handlers() {
    // SAFETY: the handler only stores into an atomic.
    unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl_event), 1) };
}

#[cfg(windows)]
pub fn signal_name(sig: i32) -> String {
    match sig {
        SIGINT => "Ctrl-C".into(),
        SIGBREAK => "Ctrl-Break".into(),
        SIGTERM => "console close".into(),
        other => format!("signal {other}"),
    }
}

/// A child started after the event already arrived missed it, so end it.
#[cfg(windows)]
pub fn forward_early(child: &mut Child, _sig: i32) {
    let _ = child.kill();
}

/// A console program that Ctrl-C or Ctrl-Break ended exits with STATUS_CONTROL_C_EXIT; report that
/// as SIGINT so `run` exits 130 like it does on Linux.
#[cfg(windows)]
pub fn exit_signal(st: &ExitStatus) -> Option<i32> {
    const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013Au32 as i32;
    (st.code() == Some(STATUS_CONTROL_C_EXIT)).then_some(SIGINT)
}

#[cfg(windows)]
pub fn restore_default_sigpipe() {}
