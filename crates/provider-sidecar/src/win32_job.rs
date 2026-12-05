//! Sole Windows FFI module: a private RAII Job Object.
//!
//! BLUEPRINT 7A/8C: the handle is owned by [`JobObject`], which is neither
//! `Copy` nor `Clone` and closes exactly once in `Drop`. The job is created
//! with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so a crash of the Rust parent
//! kills the Go sidecar even if the pipe close watchdog misses it.

use std::io;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

/// Win32 `CREATE_NO_WINDOW`: spawn without a console window.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Owns one Job Object handle. Not `Copy`, not `Clone`: one close per handle.
#[derive(Debug)]
pub struct JobObject(HANDLE);

impl JobObject {
    #[allow(unsafe_code)]
    pub fn new() -> io::Result<Self> {
        // SAFETY: CreateJobObjectW only reads its null attributes/name arguments
        // and returns a newly owned handle (or null, checked below).
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);

        // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct; zeroed
        // is a valid starting state and we set the one flag we need.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .unwrap_or(u32::MAX);
        // SAFETY: the job handle is live, `info` points to a valid struct of the
        // declared size, and the information class matches that struct.
        let configured = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                size,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    #[allow(unsafe_code)]
    pub fn assign(&self, child: &Child) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;

        // SAFETY: both handles are live and owned by their respective RAII
        // owners for the duration of the call; AssignProcessToJobObject does not
        // take ownership of either.
        let process: HANDLE = child.as_raw_handle();
        // SAFETY: `process` is the live child handle; assigning it to this job
        // does not transfer ownership.
        let assigned = unsafe { AssignProcessToJobObject(self.0, process) };
        if assigned == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for JobObject {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `self.0` is the owned handle from CreateJobObjectW and this is
        // the only close because the type is neither Copy nor Clone.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
