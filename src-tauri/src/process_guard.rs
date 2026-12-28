//! Ties sidecar processes to the app's lifetime.
//!
//! On Windows a child process outlives its parent by default, so a crash (or any exit path that
//! skips our cleanup) would leave UxPlay advertising and holding its AirPlay ports. Every sidecar
//! is placed in one Job Object created with KILL_ON_JOB_CLOSE: when the app process ends for any
//! reason, Windows closes the job handle and terminates the sidecars.

use std::process::Child;

#[cfg(windows)]
fn app_job() -> std::io::Result<&'static std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB: OnceLock<OwnedHandle> = OnceLock::new();
    if let Some(job) = JOB.get() {
        return Ok(job);
    }
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // A concurrent initializer may win. Dropping our unused handle closes it.
        Ok(JOB.get_or_init(|| job))
    }
}

#[cfg(windows)]
pub fn tie_to_app(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

    match app_job() {
        Err(e) => eprintln!("open-airplay: could not create the sidecar job: {e}"),
        Ok(job) => {
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
                eprintln!("open-airplay: could not add the sidecar to the job: {}", std::io::Error::last_os_error());
            }
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn the_child_joins_a_kill_on_close_job() {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::System::JobObjects::*;

    let job = app_job().unwrap().as_raw_handle();
    let mut child = Command::new("python").args(["-c", "import sys; sys.stdin.read()"]).stdin(Stdio::piped()).spawn().unwrap();
    tie_to_app(&child);
    let mut member = 0;
    let checked = unsafe { IsProcessInJob(child.as_raw_handle(), job, &mut member) };
    child.wait().unwrap();
    assert_ne!(checked, 0);
    assert_ne!(member, 0);
    unsafe {
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        assert_ne!(QueryInformationJobObject(job, JobObjectExtendedLimitInformation, &mut info as *mut _ as _,
            std::mem::size_of_val(&info) as u32, std::ptr::null_mut()), 0);
        assert_ne!(info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
    }
}

#[cfg(not(windows))]
pub fn tie_to_app(_child: &Child) {}
