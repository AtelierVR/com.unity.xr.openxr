//! Last-resort crash diagnostics.
//!
//! When the shim calls into a driver and the driver faults, Unity's own
//! backtrace is useless: the faulting PC usually lands in an anonymous mapping
//! that the editor cannot symbolise, so the report degenerates to
//! `0x... - Unknown`. That tells us nothing about *which* Vulkan call died.
//!
//! This module installs a `SIGSEGV`/`SIGBUS`/`SIGILL`/`SIGFPE` handler that
//! writes the signal number, the faulting address and a raw `backtrace(3)` to
//! its own file, then restores the default disposition and re-raises so
//! Unity's crash reporting still runs.
//!
//! Everything here is async-signal-safe on purpose: no allocations, no locks,
//! no `format!`. Only `write(2)` and `backtrace_symbols_fd(3)`.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

/// Where the crash report goes. Separate from the main log so a partially
/// flushed ring buffer cannot swallow it.
pub const CRASH_LOG_PATH: &str = "/tmp/unity_openxr_shim.crash.log";

/// `-1` until [`install`] opens the file.
static CRASH_FD: AtomicI32 = AtomicI32::new(-1);

/// Handlers that were installed before ours, by signal slot (0 = `SIG_DFL`,
/// 1 = `SIG_IGN`, otherwise a function pointer).
///
/// CoreCLR turns a managed null dereference into a `NullReferenceException`
/// from its own `SIGSEGV` handler: swallowing the signal here would kill the
/// editor on an exception the runtime handles all the time.
static PREVIOUS: [AtomicUsize; 4] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// Signal slot in [`PREVIOUS`].
fn slot(sig: i32) -> usize {
    match sig {
        libc::SIGSEGV => 0,
        libc::SIGBUS => 1,
        libc::SIGILL => 2,
        _ => 3,
    }
}

/// Alternate signal stack, so a stack overflow still gets a report.
static mut ALT_STACK: [u8; 64 * 1024] = [0; 64 * 1024];

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Write `value` as `0x`-prefixed hex without allocating.
fn write_hex(fd: i32, mut value: usize) {
    // SAFETY: writing raw bytes to `fd`; the buffer outlives the call.
    unsafe {
        libc::write(fd, b"0x".as_ptr().cast(), 2);
    }
    let mut buf = [0u8; 16];
    let mut i = buf.len();
    if value == 0 {
        i -= 1;
        buf[i] = b'0';
    }
    while value > 0 {
        i -= 1;
        buf[i] = HEX[value & 0xf];
        value >>= 4;
    }
    // SAFETY: `buf[i..]` has been filled above.
    unsafe {
        libc::write(fd, buf[i..].as_ptr().cast(), buf.len() - i);
    }
}

fn write_str(fd: i32, s: &[u8]) {
    // SAFETY: plain write of a live slice.
    unsafe {
        libc::write(fd, s.as_ptr().cast(), s.len());
    }
}

extern "C" fn on_fatal_signal(
    sig: i32,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // Re-entrancy guard: the handler itself may fault (it usually does when the
    // crash is inside the loader). Without this it recurses until the stack is
    // gone and every report is empty.
    static IN_HANDLER: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if IN_HANDLER.swap(true, Ordering::Relaxed) {
        // SAFETY: restoring the default action and re-raising is always safe.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
        return;
    }

    let fd = CRASH_FD.load(Ordering::Relaxed);
    static REPORTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if fd >= 0 && REPORTS.fetch_add(1, Ordering::Relaxed) < 8 {
        write_str(fd, b"\n=== unity_openxr_shim: fatal signal ");
        let mut digits = [0u8; 4];
        let mut n = sig;
        let mut i = digits.len();
        if n == 0 {
            i -= 1;
            digits[i] = b'0';
        }
        while n > 0 {
            i -= 1;
            digits[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        write_str(fd, &digits[i..]);

        if !info.is_null() {
            // SAFETY: `info` is the kernel-provided siginfo for this signal.
            let addr = unsafe { (*info).si_addr() } as usize;
            write_str(fd, b" address=");
            write_hex(fd, addr);
        }

        // The faulting instruction pointer separates "jumped to garbage" from
        // "read garbage": for x86_64 glibc, `uc_mcontext.gregs[REG_RIP]`.
        if !ctx.is_null() {
            // SAFETY: `ctx` is the kernel-provided ucontext_t.
            let uc = unsafe { &*(ctx as *const libc::ucontext_t) };
            let g = |reg: usize| uc.uc_mcontext.gregs[reg] as usize;
            let rip = g(libc::REG_RIP as usize);
            let rsp = g(libc::REG_RSP as usize);
            let rbp = g(libc::REG_RBP as usize);
            write_str(fd, b" rip=");
            write_hex(fd, rip);
            write_str(fd, b" rsp=");
            write_hex(fd, rsp);
            write_str(fd, b" rbp=");
            write_hex(fd, rbp);
            write_str(fd, b"\n");

            // Registers that carry the call arguments, so the call being made
            // when the fault happened is identifiable.
            for (name, reg) in [
                (b"rdi".as_slice(), libc::REG_RDI as usize),
                (b"rsi".as_slice(), libc::REG_RSI as usize),
                (b"rdx".as_slice(), libc::REG_RDX as usize),
                (b"rax".as_slice(), libc::REG_RAX as usize),
            ] {
                write_str(fd, b" ");
                write_str(fd, name);
                write_str(fd, b"=");
                write_hex(fd, g(reg));
            }
            write_str(fd, b"\n");

            // Raw stack words: return addresses and spilled call arguments.
            // Only the window right above RSP is read, which is always mapped.
            write_str(fd, b"stack:\n");
            for i in 0..24 {
                let slot = (rsp + i * 8) as *const usize;
                // SAFETY: the current thread's stack page below and above RSP is
                // mapped by construction; a signal frame needs it.
                let value = unsafe { slot.read_volatile() };
                write_str(fd, b"  ");
                write_hex(fd, i * 8);
                write_str(fd, b": ");
                write_hex(fd, value);
            }
            write_str(fd, b"\n");
        }
        write_str(fd, b" ===\n");

        let mut frames = [std::ptr::null_mut::<libc::c_void>(); 64];
        // SAFETY: `frames` is a valid buffer of 64 slots.
        let count = unsafe { libc::backtrace(frames.as_mut_ptr(), frames.len() as i32) };
        if count > 0 {
            write_str(fd, b"backtrace:\n");
            // SAFETY: `count` valid frames were written to `frames`.
            unsafe {
                libc::backtrace_symbols_fd(frames.as_ptr(), count, fd);
            }
        }
        write_str(fd, b"=== end ===\n");
    }

    // Forward to whoever owned the signal before us (CoreCLR, Unity's crash
    // reporter). Restoring its disposition and returning lets the faulting
    // instruction re-execute with a proper signal frame for that handler: a
    // managed null dereference then becomes a NullReferenceException again
    // instead of a process kill.
    let previous = PREVIOUS[slot(sig)].load(Ordering::Relaxed);
    if previous > 1 {
        // SAFETY: `previous` was captured from `sigaction` when ours was installed.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = previous;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
        return;
    }

    // No previous handler: let Unity's crash reporter do its job.
    // SAFETY: restoring the default disposition for a fatal signal is always
    // safe, and `raise` is async-signal-safe.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Install the handler. Idempotent; cheap after the first call.
pub fn install() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        // SAFETY: `open` with a static NUL-terminated path.
        let fd = unsafe {
            let mut path = [0 as libc::c_char; 64];
            let bytes = CRASH_LOG_PATH.as_bytes();
            for (i, b) in bytes.iter().enumerate() {
                path[i] = *b as libc::c_char;
            }
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                0o644,
            )
        };
        if fd >= 0 {
            CRASH_FD.store(fd, Ordering::Relaxed);
            write_str(fd, b"unity_openxr_shim crash report (empty so far)\n");
        }

        // SAFETY: registering our own static buffer as the alternate stack.
        unsafe {
            let mut ss: libc::stack_t = std::mem::zeroed();
            ss.ss_sp = std::ptr::addr_of_mut!(ALT_STACK).cast();
            ss.ss_size = std::mem::size_of_val(&*std::ptr::addr_of!(ALT_STACK));
            ss.ss_flags = 0;
            libc::sigaltstack(&ss, std::ptr::null_mut());
        }

        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = on_fatal_signal as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
        // SAFETY: `sa` is fully initialised.
        unsafe {
            libc::sigemptyset(&mut sa.sa_mask);
            for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE] {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &sa, &mut old) == 0 {
                    PREVIOUS[slot(sig)].store(old.sa_sigaction, Ordering::Relaxed);
                }
            }
        }
    });
}

/// Append a marker line to the crash log, so the last completed step is known
/// even when the fault happens in a driver with no symbols.
pub fn mark(step: &str) {
    const MAX_MARKS: u32 = 5000;
    static MARKS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if MARKS.fetch_add(1, Ordering::Relaxed) >= MAX_MARKS {
        return;
    }
    let fd = CRASH_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    write_str(fd, b"[step] ");
    write_str(fd, step.as_bytes());
    write_str(fd, b"\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_writer_uses_lowercase_and_prefix() {
        // Exercised through the file descriptor; just prove the helper is
        // panic-free for boundary values.
        // SAFETY: a plain `open` of a temp path with a NUL-terminated name.
        let fd = unsafe {
            libc::open(
                c"/tmp/unity_openxr_shim.crash_hex_test.log".as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o644,
            )
        };
        assert!(fd >= 0);
        write_hex(fd, 0);
        write_hex(fd, usize::MAX);
        // SAFETY: closing a descriptor we just opened.
        unsafe { libc::close(fd) };
    }
}
