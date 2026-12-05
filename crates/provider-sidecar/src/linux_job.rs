//! Linux process-lifecycle hook: PR_SET_PDEATHSIG plus its own process group.
//!
//! BLUEPRINT 8C: if the Rust parent dies, the kernel sends SIGKILL to the
//! sidecar. The process group keeps any helper the sidecar forks in the same
//! kill unit. The Go stdin-EOF watchdog remains the cross-OS safety net.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Puts the child in a fresh process group and arms PR_SET_PDEATHSIG.
pub fn configure(command: &mut Command) {
    command.process_group(0);
}

/// The closure passed to `pre_exec` runs after fork and before exec, so it may
/// only call async-signal-safe functions. `prctl` is one.
#[allow(unsafe_code)]
pub fn install_pdeathsig(command: &mut Command) {
    // SAFETY: the closure is async-signal-safe (one prctl call), does not touch
    // the allocator, and sets the parent-death signal for this child only.
    unsafe {
        command.pre_exec(|| {
            nix::sys::prctl::set_pdeathsig(Some(nix::sys::signal::Signal::SIGKILL))
                .map_err(io::Error::other)
        });
    }
}
