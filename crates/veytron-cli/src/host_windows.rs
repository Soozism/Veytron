//! Windows process confinement: `AppContainer` + Job Object.
//!
//! This is the only module in the workspace allowed `unsafe` code:
//! `AppContainer` launch is raw Win32 FFI (`CreateAppContainerProfile`,
//! `SECURITY_CAPABILITIES`, proc-thread attributes, ACL editing, Job
//! Objects) and no safe wrapper exposes it. Every `unsafe` block
//! carries its safety argument, handles and SIDs are owned by RAII
//! guards from the moment the OS hands them out, and every failure
//! in the launch sequence fails closed: a third-party provider is
//! never launched unsandboxed as a fallback, whatever the degraded
//! policy says.
//!
//! Confinement model, per provider instance:
//!
//! - A dedicated `AppContainer` profile (identity derived from the
//!   provider id and its data dir) with **zero capability SIDs**:
//!   no network (including loopback), no devices, no credential or
//!   registry capability beyond what a regular `AppContainer` gets.
//!   It is a regular `AppContainer`, not LPAC: `ALL APPLICATION
//!   PACKAGES` access to system trees remains, which is what lets
//!   ordinary Win32 runtimes load; user paths carry no such grant by
//!   default and stay confined to the ACL grants below.
//! - Explicit ACL grants on exactly the approved trees: data dir
//!   read/write, package dir and entrypoint read/execute, path
//!   grants read or read/write. Grants are merged into the existing
//!   DACL (never replacing it, and a null DACL is refused rather
//!   than rewritten). They persist after the provider stops; the
//!   profile identity is stable, so a later launch of the same
//!   provider reuses them, and revoking a grant does not remove an
//!   ACE already written (recorded limitation).
//! - A Job Object with kill-on-close, active-process, memory,
//!   user-time and CPU-rate ceilings, assigned while the process is
//!   still suspended so no provider code runs outside it. Breakaway
//!   is never granted, so terminating the job terminates the whole
//!   tree, and daemon death closes the job handle and kills the
//!   tree with it.
//! - Only the three stdio pipe ends are inheritable, named in a
//!   handle-list attribute; the environment is the allowlist from
//!   `host::provider_env`, built from scratch.
//!
//! Network grants fail closed here: with no network capability the
//! provider cannot reach the daemon's egress proxy on loopback
//! either, and granting a network capability would let it bypass
//! the proxy allowlist with direct connections. Until a loopback
//! exemption or broker flow exists, a Windows provider that needs
//! egress is refused rather than silently given direct network.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, HLOCAL, LocalFree, SetHandleInformation,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSidToSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
    NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, EqualSid, FreeSid, GetAce, GetAclInformation, NO_INHERITANCE,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_TRAVERSE,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
    JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
    JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{HRESULT, PCWSTR, PWSTR};

use crate::host::{
    HostError, ResourceLimits, SandboxLevel, SandboxReport, SandboxSpec, SandboxedChild,
    appcontainer_profile_name, job_cpu_rate_hundredths, provider_env, windows_command_line,
};

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`: the profile already
/// exists, so derive its SID instead of creating it.
const HR_ALREADY_EXISTS: HRESULT = HRESULT(-2_147_024_713); // 0x8007_00B7

/// ACL mask for a read grant: read plus directory traversal. The
/// traversal bit is the execute bit on files inside the tree;
/// executing a file the provider may already read is not a wider
/// grant than the read itself, and Win32 runtimes need it.
const MASK_READ: u32 = FILE_GENERIC_READ.0 | FILE_TRAVERSE.0;
/// ACL mask for a write grant / the data dir.
const MASK_WRITE: u32 =
    FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0 | FILE_TRAVERSE.0 | DELETE.0 | FILE_DELETE_CHILD.0;
/// ACL mask for the package tree and entrypoint.
const MASK_EXECUTE: u32 = FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0;

/// Owned `AppContainer` SID, freed with `FreeSid` on drop.
struct OwnedSid(PSID);

impl Drop for OwnedSid {
    fn drop(&mut self) {
        // SAFETY: the SID came from CreateAppContainerProfile or
        // DeriveAppContainerSidFromAppContainerName, whose contract
        // is exactly one FreeSid by the owner, and this guard is
        // that owner.
        unsafe {
            let _ = FreeSid(self.0);
        }
    }
}

/// Owned Job Object handle. Closing it kills every process in the
/// job (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), which is the
/// daemon-death safety net.
struct JobHandle(OwnedHandle);

impl JobHandle {
    fn raw(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    fn terminate(&self) -> std::io::Result<()> {
        // SAFETY: the handle is a live Job Object owned by this
        // guard; TerminateJobObject only reads it.
        unsafe { TerminateJobObject(self.raw(), 1) }
            .map_err(|error| std::io::Error::from_raw_os_error(error.code().0))
    }
}

/// Live provider jobs by pid, so `kill_process_tree(pid)` can reach
/// the Job Object. Entries are removed when the child wrapper is
/// dropped; a pid this host did not spawn is never signalled.
fn job_registry() -> &'static Mutex<HashMap<u32, Arc<JobHandle>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u32, Arc<JobHandle>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Terminates the Job Object tree of the provider with `pid`, when
/// this host spawned it. Unknown pids are left alone.
pub(crate) fn kill_tree(pid: u32) {
    let job = job_registry()
        .lock()
        .ok()
        .and_then(|registry| registry.get(&pid).cloned());
    if let Some(job) = job {
        let _ = job.terminate();
    }
}

/// A provider process created by `CreateProcessW` under a Job
/// Object (and, for third-party providers, an `AppContainer`).
/// Tokio cannot adopt a raw process handle, so waiting is polling
/// `WaitForSingleObject` with a zero timeout, the same cadence the
/// host already uses for exit checks.
pub(crate) struct WindowsChild {
    pid: u32,
    process: OwnedHandle,
    job: Arc<JobHandle>,
    exited: Option<std::process::ExitStatus>,
}

impl WindowsChild {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        if let Some(status) = self.exited {
            return Ok(Some(status));
        }
        // SAFETY: the process handle is owned by this struct and
        // stays open for the call; a zero timeout never blocks.
        let wait = unsafe { WaitForSingleObject(HANDLE(self.process.as_raw_handle()), 0) };
        if wait == WAIT_TIMEOUT {
            return Ok(None);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut code: u32 = 0;
        // SAFETY: the process has exited (wait succeeded) and the
        // handle is still open; `code` is a valid out pointer.
        unsafe { GetExitCodeProcess(HANDLE(self.process.as_raw_handle()), &raw mut code) }
            .map_err(|error| std::io::Error::from_raw_os_error(error.code().0))?;
        let status = std::process::ExitStatus::from_raw(code);
        self.exited = Some(status);
        Ok(Some(status))
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Terminates the whole tree through the Job Object. Already
    /// exited is success, matching `Child::kill` expectations.
    pub(crate) fn kill_tree(&mut self) -> std::io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        match self.job.terminate() {
            Ok(()) => Ok(()),
            Err(job_error) => {
                // SAFETY: process handle owned by this struct.
                match unsafe { TerminateProcess(HANDLE(self.process.as_raw_handle()), 1) } {
                    Ok(()) => Ok(()),
                    Err(_) => Err(job_error),
                }
            }
        }
    }
}

impl Drop for WindowsChild {
    fn drop(&mut self) {
        if let Ok(mut registry) = job_registry().lock()
            && registry
                .get(&self.pid)
                .is_some_and(|job| Arc::ptr_eq(job, &self.job))
        {
            registry.remove(&self.pid);
        }
        // The Job Object handle closes with `self.job` once the
        // registry clone is gone; kill-on-close then terminates any
        // process still in the tree instead of orphaning it.
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Strips the `\\?\` verbatim prefix canonicalization produces, for
/// paths handed to the provider (cwd, environment, argv[0]): many
/// Win32 runtimes mishandle verbatim paths, and the plain form
/// names the same file. UNC verbatim paths become plain UNC.
fn display_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn sandbox_unavailable(step: &str, error: &windows::core::Error) -> HostError {
    HostError::SandboxUnavailable(format!(
        "Windows AppContainer launch failed at {step}: {error}; \
         refusing to launch the provider unsandboxed"
    ))
}

/// Creates the per-provider `AppContainer` profile, or derives the
/// SID of the existing one. Zero capabilities either way.
fn appcontainer_sid(profile_name: &str) -> Result<OwnedSid, HostError> {
    let name = wide(profile_name);
    let display = wide("Veytron provider");
    let description = wide("Sandboxed Veytron provider process");
    // SAFETY: all three strings are NUL-terminated UTF-16 buffers
    // that outlive the call; no capabilities are passed.
    let created = unsafe {
        CreateAppContainerProfile(
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            PCWSTR(description.as_ptr()),
            None,
        )
    };
    match created {
        Ok(sid) => Ok(OwnedSid(sid)),
        Err(error) if error.code() == HR_ALREADY_EXISTS => {
            // SAFETY: same NUL-terminated name buffer, still alive.
            let derived =
                unsafe { DeriveAppContainerSidFromAppContainerName(PCWSTR(name.as_ptr())) }
                    .map_err(|error| sandbox_unavailable("deriving AppContainer SID", &error))?;
            Ok(OwnedSid(derived))
        }
        Err(error) => Err(sandbox_unavailable("creating AppContainer profile", &error)),
    }
}

/// ACE type values from `winnt.h` (not exposed as constants by the
/// `windows` crate): allow and deny.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
/// `ALL APPLICATION PACKAGES` SID: a regular `AppContainer` already
/// holds whatever system trees grant this identity, which is how
/// entrypoints under `System32` or `Program Files` are readable
/// without us rewriting ACLs we do not own.
const ALL_APPLICATION_PACKAGES_SID: &str = "S-1-15-2-1";

/// Whether `dacl` already grants `mask` (inheriting, when asked) to
/// the provider SID or to `ALL APPLICATION PACKAGES`, with no deny
/// ACE for either identity intersecting the mask. When true the
/// grant is already effective and rewriting the ACL is skipped:
/// entrypoints in system locations are not ours to re-ACL, and
/// refusing to launch over an ACL we cannot write but do not need
/// would break every provider installed there. This is a
/// conservative check, not a full access evaluation: anything it
/// cannot prove falls through to writing the ACE, and a failed
/// write fails the launch closed.
fn acl_already_grants(dacl: *const ACL, sid: &OwnedSid, mask: u32, inherit: bool) -> bool {
    let aap_text = wide(ALL_APPLICATION_PACKAGES_SID);
    let mut aap_sid = PSID(std::ptr::null_mut());
    // SAFETY: NUL-terminated SID string; the returned SID is
    // LocalFree-owned and guarded below.
    if unsafe { ConvertStringSidToSidW(PCWSTR(aap_text.as_ptr()), &raw mut aap_sid) }.is_err() {
        return false;
    }
    let _aap_guard = LocalFreeGuard(aap_sid.0);

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` points inside the caller-owned security
    // descriptor; `size_info` is a valid out slot of the class size.
    let sized = unsafe {
        GetAclInformation(
            dacl,
            std::ptr::from_mut(&mut size_info).cast(),
            u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(u32::MAX),
            AclSizeInformation,
        )
    };
    if sized.is_err() {
        return false;
    }
    let mut granted = false;
    for index in 0..size_info.AceCount {
        let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: index is below the reported ACE count; the ACE
        // pointer borrows the caller-owned DACL.
        if unsafe { GetAce(dacl, index, &raw mut ace) }.is_err() || ace.is_null() {
            return false;
        }
        // SAFETY: every ACE begins with an ACE_HEADER; the allow
        // and deny layouts share Header + Mask + SidStart, which is
        // all that is read, and only for those two types.
        let (ace_type, ace_flags, ace_mask, ace_sid) = unsafe {
            let header = &*ace.cast::<ACE_HEADER>();
            let allowed = &*ace.cast::<ACCESS_ALLOWED_ACE>();
            (
                header.AceType,
                header.AceFlags,
                allowed.Mask,
                PSID(std::ptr::from_ref(&allowed.SidStart).cast_mut().cast()),
            )
        };
        if ace_type != ACCESS_ALLOWED_ACE_TYPE && ace_type != ACCESS_DENIED_ACE_TYPE {
            continue;
        }
        // SAFETY: both SIDs are live for the comparison.
        let is_ours = unsafe { EqualSid(ace_sid, sid.0) }.is_ok()
            || unsafe { EqualSid(ace_sid, aap_sid) }.is_ok();
        if !is_ours {
            continue;
        }
        if ace_type == ACCESS_DENIED_ACE_TYPE {
            if ace_mask & mask != 0 {
                return false;
            }
            continue;
        }
        // OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE.
        let inherit_flags: u8 = 0x01 | 0x02;
        let inherits = ace_flags & inherit_flags == inherit_flags;
        if ace_mask & mask == mask && (!inherit || inherits) {
            granted = true;
        }
    }
    granted
}

/// Merges one allow ACE for `sid` into the DACL of `path`. The
/// existing DACL is preserved; a null DACL (unrestricted access) is
/// refused instead of being replaced by a restrictive one that
/// would lock the user out of their own files.
fn grant_acl(sid: &OwnedSid, path: &Path, mask: u32, inherit: bool) -> Result<(), HostError> {
    let fail = |step: &str, code: u32| {
        HostError::SandboxUnavailable(format!(
            "Windows AppContainer launch failed at {step} for {}: \
             Win32 error {code}; refusing to launch the provider unsandboxed",
            path.display()
        ))
    };
    let name = wide_path(path);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
    // SAFETY: `name` is a live NUL-terminated path; out pointers
    // are valid stack slots. The returned descriptor is freed with
    // LocalFree below on every path past this call.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&raw mut dacl),
            None,
            &raw mut descriptor,
        )
    };
    if status.0 != 0 {
        return Err(fail("reading existing ACL", status.0));
    }
    // Owns the descriptor from here on.
    let descriptor_guard = LocalFreeGuard(descriptor.0);
    if dacl.is_null() {
        return Err(HostError::SandboxUnavailable(format!(
            "refusing to rewrite the null DACL of {}; grant the path \
             an explicit ACL first",
            path.display()
        )));
    }
    if acl_already_grants(dacl.cast_const(), sid, mask, inherit) {
        return Ok(());
    }
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: if inherit {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            // With TRUSTEE_IS_SID, ptstrName carries the SID pointer.
            ptstrName: PWSTR(sid.0.0.cast::<u16>()),
        },
    };
    let mut new_dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `entry` and the SID it names outlive the call; `dacl`
    // points inside the still-owned descriptor.
    let status = unsafe {
        SetEntriesInAclW(
            Some(std::slice::from_ref(&entry)),
            Some(dacl.cast_const()),
            &raw mut new_dacl,
        )
    };
    if status.0 != 0 {
        return Err(fail("building granted ACL", status.0));
    }
    let new_dacl_guard = LocalFreeGuard(new_dacl.cast());
    // SAFETY: `name` and `new_dacl` are live; only the DACL is set,
    // owner/group/SACL are left untouched by passing None.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(new_dacl.cast_const()),
            None,
        )
    };
    drop(new_dacl_guard);
    drop(descriptor_guard);
    if status.0 != 0 {
        return Err(fail("applying granted ACL", status.0));
    }
    Ok(())
}

/// Frees a `LocalAlloc`'d block (security descriptor / ACL) on drop.
struct LocalFreeGuard(*mut std::ffi::c_void);

impl Drop for LocalFreeGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from GetNamedSecurityInfoW or
            // SetEntriesInAclW, both documented LocalFree-owned, and
            // this guard frees it exactly once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

/// Creates the Job Object carrying the resource ceilings. Any
/// failure is a launch failure: running without the ceilings or
/// tree kill is not an option.
fn create_job(limits: &ResourceLimits) -> Result<Arc<JobHandle>, HostError> {
    // SAFETY: no security attributes, no name: an anonymous job
    // private to this process.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|error| sandbox_unavailable("creating Job Object", &error))?;
    // SAFETY: CreateJobObjectW returned a fresh owned handle.
    let job = JobHandle(unsafe { OwnedHandle::from_raw_handle(job.0) });

    let user_time_100ns =
        i64::try_from(limits.cpu_seconds.saturating_mul(10_000_000)).unwrap_or(i64::MAX);
    let mut extended = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    extended.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        | JOB_OBJECT_LIMIT_PROCESS_TIME
        | JOB_OBJECT_LIMIT_JOB_TIME;
    extended.BasicLimitInformation.ActiveProcessLimit = limits.max_processes;
    extended.BasicLimitInformation.PerProcessUserTimeLimit = user_time_100ns;
    extended.BasicLimitInformation.PerJobUserTimeLimit = user_time_100ns;
    extended.ProcessMemoryLimit = usize::try_from(limits.address_space_bytes).unwrap_or(usize::MAX);
    extended.JobMemoryLimit = extended.ProcessMemoryLimit;
    // SAFETY: `extended` is a fully initialized struct of the class
    // being set, passed with its exact size.
    unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&extended).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                .unwrap_or(u32::MAX),
        )
    }
    .map_err(|error| sandbox_unavailable("setting Job Object limits", &error))?;

    let mut system_info = SYSTEM_INFO::default();
    // SAFETY: out pointer to a valid SYSTEM_INFO slot.
    unsafe { GetSystemInfo(&raw mut system_info) };
    let mut cpu_rate = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
        ..Default::default()
    };
    // SAFETY: CpuRate is the active union field for a hard cap.
    cpu_rate.Anonymous.CpuRate = job_cpu_rate_hundredths(
        limits.cpu_rate_percent_of_core,
        system_info.dwNumberOfProcessors,
    );
    // SAFETY: same contract as the extended limits call above.
    unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectCpuRateControlInformation,
            std::ptr::from_ref(&cpu_rate).cast(),
            u32::try_from(std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>())
                .unwrap_or(u32::MAX),
        )
    }
    .map_err(|error| sandbox_unavailable("setting Job Object CPU rate", &error))?;

    Ok(Arc::new(job))
}

/// One stdio pipe: the parent end stays here, the child end is the
/// only inheritable handle of the pair.
struct Pipe {
    parent: OwnedHandle,
    child: OwnedHandle,
}

fn create_pipe(child_is_read_end: bool) -> Result<Pipe, HostError> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(u32::MAX),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    // SAFETY: out pointers are valid; attributes request inheritable
    // handles, narrowed to the child end immediately below.
    unsafe {
        CreatePipe(
            &raw mut read,
            &raw mut write,
            Some(&raw const attributes),
            0,
        )
    }
    .map_err(|error| sandbox_unavailable("creating stdio pipe", &error))?;
    // SAFETY: CreatePipe returned two fresh owned handles.
    let (read, write) = unsafe {
        (
            OwnedHandle::from_raw_handle(read.0),
            OwnedHandle::from_raw_handle(write.0),
        )
    };
    let (parent, child) = if child_is_read_end {
        (write, read)
    } else {
        (read, write)
    };
    // SAFETY: parent end is owned here; clearing its inherit flag
    // keeps it out of the provider (and every later child).
    unsafe {
        SetHandleInformation(
            HANDLE(parent.as_raw_handle()),
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAGS(0),
        )
    }
    .map_err(|error| sandbox_unavailable("securing stdio pipe", &error))?;
    Ok(Pipe { parent, child })
}

/// Proc-thread attribute list with RAII teardown. The buffer is
/// `usize`-backed for the alignment the API expects.
struct AttributeList {
    buffer: Vec<usize>,
}

impl AttributeList {
    fn new(count: u32) -> Result<Self, HostError> {
        let mut size: usize = 0;
        // SAFETY: a null list with a size out pointer is the
        // documented size query; it is expected to fail with
        // ERROR_INSUFFICIENT_BUFFER and report the byte count.
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &raw mut size) };
        if size == 0 {
            return Err(HostError::SandboxUnavailable(
                "Windows AppContainer launch failed at sizing the proc-thread \
                 attribute list; refusing to launch the provider unsandboxed"
                    .to_owned(),
            ));
        }
        let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        // SAFETY: buffer holds at least `size` bytes and `size`
        // still carries that byte count for the call.
        unsafe {
            InitializeProcThreadAttributeList(
                Some(LPPROC_THREAD_ATTRIBUTE_LIST(buffer.as_mut_ptr().cast())),
                count,
                None,
                &raw mut size,
            )
        }
        .map_err(|error| sandbox_unavailable("initializing proc-thread attributes", &error))?;
        Ok(Self { buffer })
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buffer.as_mut_ptr().cast())
    }

    fn update<T>(&mut self, attribute: u32, value: &T) -> Result<(), HostError> {
        // SAFETY: `value` outlives the attribute list's use in
        // CreateProcessW (callers keep it alive), and the size is
        // the value's exact size. Attribute keys are usize-wide in
        // the API; the constants are u32.
        unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                attribute as usize,
                Some(std::ptr::from_ref(value).cast()),
                std::mem::size_of::<T>(),
                None,
                None,
            )
        }
        .map_err(|error| sandbox_unavailable("setting proc-thread attribute", &error))
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new` and is deleted
        // exactly once, after CreateProcessW has consumed it.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

/// Resolves `argv[0]` to an executable file. Absolute paths are
/// taken as given; a relative path with separators resolves inside
/// the data dir; a bare name searches the package dir, the data
/// dir, then the provider `PATH` system directories. Batch and
/// script entrypoints are refused: `CreateProcessW` cannot run
/// them without a shell, and there is no shell.
fn resolve_executable(spec: &SandboxSpec, argv0: &str) -> Result<PathBuf, HostError> {
    let program = Path::new(argv0);
    let extension = program
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase());
    if let Some(ext) = &extension
        && !matches!(ext.as_str(), "exe" | "com")
    {
        return Err(HostError::InvalidSpec(format!(
            "Windows provider entrypoint must be a .exe or .com binary, \
             got {argv0:?}; batch and script shims need a shell and are refused"
        )));
    }
    let with_extensions = |base: PathBuf| -> Option<PathBuf> {
        if extension.is_some() {
            base.is_file().then_some(base)
        } else {
            ["exe", "com"]
                .into_iter()
                .map(|ext| base.with_extension(ext))
                .find(|candidate| candidate.is_file())
        }
    };
    if program.is_absolute() {
        return with_extensions(program.to_path_buf()).ok_or_else(|| {
            HostError::ProviderUnavailable(format!("provider executable not found: {argv0}"))
        });
    }
    if argv0.contains(['\\', '/']) {
        return with_extensions(spec.data_dir.join(program)).ok_or_else(|| {
            HostError::ProviderUnavailable(format!(
                "provider executable not found under the data dir: {argv0}"
            ))
        });
    }
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(package_dir) = &spec.package_dir {
        search_dirs.push(package_dir.clone());
    }
    search_dirs.push(spec.data_dir.clone());
    for (key, value) in provider_env(&spec.grants, None, &spec.data_dir)
        .into_iter()
        .chain(spec.env.iter().cloned())
    {
        if key == "PATH" {
            search_dirs.extend(
                value
                    .split(';')
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from),
            );
        }
    }
    for dir in search_dirs {
        if let Some(found) = with_extensions(dir.join(program)) {
            return Ok(found);
        }
    }
    Err(HostError::ProviderUnavailable(format!(
        "provider executable {argv0:?} not found in the package dir, \
         data dir, or provider PATH"
    )))
}

fn canonical(path: &Path, what: &str) -> Result<PathBuf, HostError> {
    path.canonicalize().map_err(|error| {
        HostError::SandboxUnavailable(format!(
            "Windows AppContainer launch failed at resolving {what} {}: {error}; \
             refusing to launch the provider unsandboxed",
            path.display()
        ))
    })
}

/// Applies every ACL grant for one launch. All-or-nothing from the
/// caller's view: the first failure aborts the launch (ACE writes
/// already made stay, scoped to this provider's SID only).
fn apply_acl_grants(
    spec: &SandboxSpec,
    sid: &OwnedSid,
    executable: &Path,
) -> Result<(), HostError> {
    let data_dir = canonical(&spec.data_dir, "data dir")?;
    grant_acl(sid, &data_dir, MASK_WRITE, true)?;
    if let Some(package_dir) = &spec.package_dir {
        let package_dir = canonical(package_dir, "package dir")?;
        grant_acl(sid, &package_dir, MASK_EXECUTE, true)?;
    }
    let entrypoint = match &spec.entrypoint {
        Some(entrypoint) => canonical(entrypoint, "entrypoint")?,
        None => canonical(executable, "entrypoint")?,
    };
    grant_acl(sid, &entrypoint, MASK_EXECUTE, false)?;
    for grant in &spec.grants.paths {
        let path = canonical(&grant.path, "granted path")?;
        let mask = if grant.write { MASK_WRITE } else { MASK_READ };
        grant_acl(sid, &path, mask, path.is_dir())?;
    }
    Ok(())
}

fn windows_report(spec: &SandboxSpec) -> SandboxReport {
    if spec.third_party {
        SandboxReport {
            level: SandboxLevel::Enforced,
            primitives: vec![
                "appcontainer-profile".to_owned(),
                "appcontainer-no-capabilities".to_owned(),
                "acl-path-grants".to_owned(),
                "job-object".to_owned(),
                "job-memory-limit".to_owned(),
                "job-cpu-rate-limit".to_owned(),
                "job-active-process-limit".to_owned(),
                "job-kill-on-close".to_owned(),
            ],
            degraded: vec![
                "no per-process open-file limit on Windows: Job Object has no \
                 descriptor cap, so the open_files ceiling is unenforced"
                    .to_owned(),
                "regular AppContainer retains ALL APPLICATION PACKAGES access \
                 to system trees; user paths are confined to the ACL grants"
                    .to_owned(),
            ],
        }
    } else {
        SandboxReport {
            level: SandboxLevel::Unavailable,
            primitives: vec!["job-object".to_owned(), "job-kill-on-close".to_owned()],
            degraded: vec![
                "first-party provider launched without AppContainer confinement; \
                 Job Object ceilings and tree kill still apply"
                    .to_owned(),
            ],
        }
    }
}

/// Doctor probe: creates the doctor profile and a Job Object with
/// the default ceilings, proving both primitives are available to
/// this user. It launches nothing; per-provider reports measure the
/// actual launch.
pub(crate) fn probe_report(data_dir: &Path) -> SandboxReport {
    let profile_name = appcontainer_profile_name("veytron-doctor", data_dir);
    match appcontainer_sid(&profile_name).and_then(|_sid| create_job(&ResourceLimits::default())) {
        Ok(_job) => SandboxReport {
            level: SandboxLevel::Enforced,
            primitives: vec![
                "appcontainer-profile".to_owned(),
                "appcontainer-no-capabilities".to_owned(),
                "job-object".to_owned(),
            ],
            degraded: vec![
                "probe creates the AppContainer profile and Job Object only; \
                 launch confinement is measured per provider spawn"
                    .to_owned(),
                "network grants fail closed on Windows until an egress path \
                 out of the AppContainer exists"
                    .to_owned(),
            ],
        },
        Err(error) => SandboxReport {
            level: SandboxLevel::Unavailable,
            primitives: Vec::new(),
            degraded: vec![format!(
                "AppContainer probe failed: {error}; third-party providers \
                 are refused rather than run unsandboxed"
            )],
        },
    }
}

/// Spawns one provider on Windows. Third-party providers get the
/// full `AppContainer` + ACL + Job Object sequence and fail closed
/// at any step; first-party providers skip the container and ACLs
/// (labeled in the report) but keep the Job Object ceilings and
/// tree kill.
pub(crate) fn spawn(
    spec: &SandboxSpec,
    argv: &[String],
    proxy_url: Option<&str>,
) -> Result<SandboxedChild, HostError> {
    if spec.third_party && !spec.grants.network.is_empty() {
        return Err(HostError::SandboxUnavailable(
            "network grants cannot be honored inside a Windows AppContainer: \
             with no network capability the provider cannot reach the egress \
             proxy on loopback, and a network capability would bypass the \
             proxy allowlist; refusing to launch"
                .to_owned(),
        ));
    }
    let executable = resolve_executable(spec, &argv[0])?;
    let data_dir = canonical(&spec.data_dir, "data dir")?;
    std::fs::create_dir_all(data_dir.join("tmp"))?;

    // Confinement identity and grants, before any process exists.
    let sid = if spec.third_party {
        let profile_name = appcontainer_profile_name(&spec.provider_id, &data_dir);
        let sid = appcontainer_sid(&profile_name)?;
        apply_acl_grants(spec, &sid, &executable)?;
        Some(sid)
    } else {
        None
    };
    let job = create_job(&spec.limits)?;

    let (mut child, parents) = create_confined_process(
        spec,
        argv,
        proxy_url,
        &executable,
        &data_dir,
        sid.as_ref(),
        &job,
    )?;
    drop(sid);

    // Parent pipe ends become the async protocol channels. A
    // conversion failure kills the tree rather than stranding a
    // provider nobody can talk to.
    let (stdin_parent, stdout_parent, stderr_parent) = parents;
    let pipes = (|| -> std::io::Result<(
        tokio::process::ChildStdin,
        tokio::process::ChildStdout,
        tokio::process::ChildStderr,
    )> {
        // Each parent end is a fresh owned pipe handle handed to
        // exactly one std stdio wrapper, then to Tokio's blocking
        // adapter (anonymous pipes have no IOCP registration).
        let stdin = std::process::ChildStdin::from(stdin_parent);
        let stdout = std::process::ChildStdout::from(stdout_parent);
        let stderr = std::process::ChildStderr::from(stderr_parent);
        Ok((
            tokio::process::ChildStdin::from_std(stdin)?,
            tokio::process::ChildStdout::from_std(stdout)?,
            tokio::process::ChildStderr::from_std(stderr)?,
        ))
    })();
    let (stdin, stdout, stderr) = match pipes {
        Ok(pipes) => pipes,
        Err(error) => {
            let _ = child.kill_tree();
            return Err(HostError::Io(error));
        }
    };

    let pid = child.pid();
    if let Ok(mut registry) = job_registry().lock() {
        registry.insert(pid, job);
    }
    Ok(SandboxedChild::from_windows(
        child,
        stdin,
        stdout,
        stderr,
        windows_report(spec),
    ))
}

/// Creates the provider process suspended, assigns it to the job,
/// and resumes it, returning the child and the parent pipe ends.
/// No provider instruction runs before the job assignment, and the
/// `AppContainer` attribute (when `sid` is given) is part of
/// creation itself, so there is no unconfined window at all.
fn create_confined_process(
    spec: &SandboxSpec,
    argv: &[String],
    proxy_url: Option<&str>,
    executable: &Path,
    data_dir: &Path,
    sid: Option<&OwnedSid>,
    job: &Arc<JobHandle>,
) -> Result<(WindowsChild, (OwnedHandle, OwnedHandle, OwnedHandle)), HostError> {
    let stdin_pipe = create_pipe(true)?;
    let stdout_pipe = create_pipe(false)?;
    let stderr_pipe = create_pipe(false)?;
    let child_handles = [
        HANDLE(stdin_pipe.child.as_raw_handle()),
        HANDLE(stdout_pipe.child.as_raw_handle()),
        HANDLE(stderr_pipe.child.as_raw_handle()),
    ];

    let mut attributes = AttributeList::new(if sid.is_some() { 2 } else { 1 })?;
    attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &child_handles)?;
    let security_capabilities = sid.map(|sid| SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: std::ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    });
    if let Some(capabilities) = &security_capabilities {
        attributes.update(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, capabilities)?;
    }

    // Environment block: allowlist only, sorted by name as the
    // CreateProcessW contract expects, double-NUL terminated.
    let display_data_dir = display_path(data_dir);
    let mut env_pairs = provider_env(&spec.grants, proxy_url, &display_data_dir);
    env_pairs.extend(spec.env.iter().cloned());
    env_pairs.sort_by_key(|pair| pair.0.to_lowercase());
    let mut environment: Vec<u16> = Vec::new();
    for (key, value) in env_pairs {
        environment.extend(wide(&format!("{key}={value}")));
    }
    environment.push(0);

    let display_executable = display_path(executable);
    let mut command_argv: Vec<String> = Vec::with_capacity(argv.len());
    command_argv.push(display_executable.to_string_lossy().into_owned());
    command_argv.extend(argv[1..].iter().cloned());
    let mut command_line = wide(&windows_command_line(&command_argv));
    let application_name = wide_path(&display_executable);
    let current_dir = wide_path(&display_data_dir);

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb =
        u32::try_from(std::mem::size_of::<STARTUPINFOEXW>()).unwrap_or(u32::MAX);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = child_handles[0];
    startup.StartupInfo.hStdOutput = child_handles[1];
    startup.StartupInfo.hStdError = child_handles[2];
    startup.lpAttributeList = attributes.raw();

    let mut process_info = PROCESS_INFORMATION::default();
    // SAFETY: every pointer names a live buffer (application name,
    // mutable command line, environment block, current dir, startup
    // info with its attribute list, process info out slot) and all
    // of them outlive the call. The child inherits exactly the
    // three pipe ends in the handle list. The process is created
    // suspended so the Job Object assignment below happens before
    // any provider code runs.
    let created = unsafe {
        CreateProcessW(
            PCWSTR(application_name.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_NEW_PROCESS_GROUP,
            Some(environment.as_ptr().cast()),
            PCWSTR(current_dir.as_ptr()),
            &raw const startup.StartupInfo,
            &raw mut process_info,
        )
    };
    if let Err(error) = created {
        return Err(if spec.third_party {
            sandbox_unavailable("CreateProcessW in AppContainer", &error)
        } else {
            HostError::ProviderUnavailable(format!("CreateProcessW failed: {error}"))
        });
    }
    // SAFETY: CreateProcessW returned fresh owned process and
    // thread handles.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(process_info.hProcess.0),
            OwnedHandle::from_raw_handle(process_info.hThread.0),
        )
    };
    let pid = process_info.dwProcessId;
    // The provider holds its own copies now; closing the child ends
    // here is what lets the parent pipes see EOF on provider exit.
    drop(stdin_pipe.child);
    drop(stdout_pipe.child);
    drop(stderr_pipe.child);
    drop(attributes);

    // Assign to the job before resuming: no provider instruction
    // runs outside the ceilings, and every descendant is born into
    // the job (breakaway is not granted).
    // SAFETY: both handles are live and owned here.
    let assigned = unsafe { AssignProcessToJobObject(job.raw(), HANDLE(process.as_raw_handle())) };
    if let Err(error) = assigned {
        // SAFETY: process handle owned here; the suspended process
        // must not be left behind unconfined.
        unsafe {
            let _ = TerminateProcess(HANDLE(process.as_raw_handle()), 1);
        }
        return Err(sandbox_unavailable(
            "assigning provider to Job Object",
            &error,
        ));
    }
    // SAFETY: thread handle owned here, created suspended above.
    let previous_suspend_count = unsafe { ResumeThread(HANDLE(thread.as_raw_handle())) };
    drop(thread);
    if previous_suspend_count == u32::MAX {
        let _ = job.terminate();
        return Err(HostError::SandboxUnavailable(
            "Windows AppContainer launch failed at resuming the provider \
             thread; the job tree was terminated instead of left suspended"
                .to_owned(),
        ));
    }

    let child = WindowsChild {
        pid,
        process,
        job: Arc::clone(job),
        exited: None,
    };
    Ok((
        child,
        (stdin_pipe.parent, stdout_pipe.parent, stderr_pipe.parent),
    ))
}
