//! Sole Windows FFI module: a private RAII Job Object plus suspended launch.
//!
//! BLUEPRINT 7A/8C: the handle is owned by [`JobObject`], which is neither
//! `Copy` nor `Clone` and closes exactly once in `Drop`. The child is created
//! with `CREATE_SUSPENDED`, assigned to a job created with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, and only then resumed. A failure on
//! either step drops [`SuspendedChild`], which kills and reaps the child, so no
//! orphan can escape.

use std::io;
use std::process::{Child, Command};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

/// Win32 `CREATE_NO_WINDOW`: spawn without a console window.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Win32 `CREATE_SUSPENDED`: create the primary thread suspended.
pub const CREATE_SUSPENDED: u32 = 0x0000_0004;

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

        let process: HANDLE = child.as_raw_handle();
        // SAFETY: both handles are live and owned by their respective RAII
        // owners for the duration of the call; AssignProcessToJobObject does not
        // take ownership of either.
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

/// A child created with `CREATE_SUSPENDED`. Dropping it before `resume` kills
/// and reaps the child, which is the no-orphan path when job setup fails.
#[derive(Debug)]
pub struct SuspendedChild {
    child: Option<Child>,
    thread: Option<HANDLE>,
}

impl SuspendedChild {
    pub fn assign(&self, job: &JobObject) -> io::Result<()> {
        match self.child.as_ref() {
            Some(child) => job.assign(child),
            None => Err(io::Error::other("suspended child is missing")),
        }
    }

    #[allow(unsafe_code)]
    pub fn resume(mut self) -> io::Result<Child> {
        if let Some(thread) = self.thread.take() {
            // SAFETY: the handle was opened with THREAD_SUSPEND_RESUME for this
            // child's primary thread and is closed exactly once below.
            let resumed = unsafe { ResumeThread(thread) };
            // SAFETY: `thread` is owned here and closed once.
            unsafe {
                let _ = CloseHandle(thread);
            }
            if resumed == u32::MAX {
                return Err(io::Error::last_os_error());
            }
        }
        self.child
            .take()
            .ok_or_else(|| io::Error::other("suspended child is missing"))
    }
}

impl Drop for SuspendedChild {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            // SAFETY: `thread` is owned here and closed once.
            unsafe {
                let _ = CloseHandle(thread);
            }
        }
    }
}

/// Spawns `command` with `CREATE_NO_WINDOW | CREATE_SUSPENDED`.
pub fn spawn_suspended(command: &mut Command) -> io::Result<SuspendedChild> {
    use std::os::windows::process::CommandExt;

    command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let child = command.spawn()?;
    match find_primary_thread(child.id()) {
        Ok(thread) => Ok(SuspendedChild {
            child: Some(child),
            thread: Some(thread),
        }),
        Err(error) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

#[allow(unsafe_code)]
fn find_primary_thread(pid: u32) -> io::Result<HANDLE> {
    // SAFETY: CreateToolhelp32Snapshot has no pointer arguments and returns an
    // owned snapshot handle (or INVALID_HANDLE_VALUE, checked below).
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: THREADENTRY32 is a plain C struct; zeroed is valid and dwSize is
    // set before the first call, as the API requires.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap_or(u32::MAX);

    // SAFETY: `snapshot` is live and `entry` is a valid mutable pointer of the
    // declared size.
    let mut has_entry = unsafe { Thread32First(snapshot, &mut entry) };
    let mut found: HANDLE = std::ptr::null_mut();

    while has_entry != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: matching owner pid; OpenThread returns an owned handle
            // (or null, checked below) with suspend/resume rights.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: `snapshot` is owned here and closed once.
                unsafe {
                    let _ = CloseHandle(snapshot);
                }
                return Err(error);
            }
            found = thread;
            break;
        }
        // SAFETY: same live snapshot and valid entry buffer as the first call.
        has_entry = unsafe { Thread32Next(snapshot, &mut entry) };
    }

    // SAFETY: `snapshot` is owned here and closed exactly once.
    unsafe {
        let _ = CloseHandle(snapshot);
    }

    if found.is_null() {
        Err(io::Error::other("no primary thread for the spawned child"))
    } else {
        Ok(found)
    }
}
