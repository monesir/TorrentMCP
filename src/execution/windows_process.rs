//! Launch a user-requested Windows app without inheriting a hidden MCP window.
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
    time::{Duration, SystemTime},
};
use windows_sys::Win32::{
    Foundation::{FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, GetExitCodeProcess,
        GetProcessTimes, OpenProcess, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, STARTF_USESHOWWINDOW, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
    },
};

pub(super) struct InteractiveChild {
    handle: OwnedHandle,
    pub pid: u32,
}

impl InteractiveChild {
    pub(super) fn launch(program: &Path, args: &[OsString]) -> io::Result<Self> {
        let application = program
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        let command_line = std::iter::once(program.as_os_str())
            .chain(args.iter().map(OsString::as_os_str))
            .map(|arg| {
                arg.to_str().map(quote_windows).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Invalid player argument")
                })
            })
            .collect::<io::Result<Vec<_>>>()?
            .join(" ");
        let mut command_line = command_line.encode_utf16().chain([0]).collect::<Vec<_>>();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: 1, // SW_SHOWNORMAL
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // CreateProcessW may modify the command-line buffer. Both strings are
        // NUL terminated and the output owns two handles only after success.
        let started = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
                ptr::null(),
                ptr::null(),
                &startup,
                &mut process,
            )
        };
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        // A successful call transfers ownership of both Windows handles.
        let handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
        let _thread = unsafe { OwnedHandle::from_raw_handle(process.hThread) };
        Ok(Self {
            handle,
            pid: process.dwProcessId,
        })
    }

    pub(super) fn wait(&self, timeout: Duration) -> io::Result<Option<u32>> {
        wait_for_exit(&self.handle, timeout)
    }

    pub(super) fn stop(&self) -> io::Result<()> {
        if self.wait(Duration::ZERO)?.is_some() {
            return Ok(());
        }
        // Terminate only the process created by this launch, using its owned
        // handle even if another process later receives the same numeric PID.
        if unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();
            return if self.wait(Duration::ZERO)?.is_some() {
                Ok(())
            } else {
                Err(error)
            };
        }
        self.wait(Duration::from_secs(5))?
            .map(|_| ())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "Player stop was not confirmed"))
    }
}

pub(super) struct DownloadProcess(OwnedHandle);

impl DownloadProcess {
    pub(super) fn open(pid: u32) -> io::Result<Self> {
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(raw) }))
    }

    pub(super) fn creation_time(&self) -> io::Result<u64> {
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        let success = unsafe {
            GetProcessTimes(
                self.0.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    pub(super) fn matches_launch(&self, program: &Path, issued_at: SystemTime) -> Option<u64> {
        const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
        let issued = issued_at.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        let earliest =
            FILETIME_UNIX_EPOCH.checked_add(u64::try_from(issued.as_nanos() / 100).ok()?)?;
        let created = self.creation_time().ok()?;
        // The Windows process timestamp and SystemTime can differ by a clock tick.
        if created < earliest.saturating_sub(200_000) {
            return None;
        }
        let mut path = vec![0u16; 32_768];
        let mut length = path.len() as u32;
        if unsafe {
            QueryFullProcessImageNameW(self.0.as_raw_handle(), 0, path.as_mut_ptr(), &mut length)
        } == 0
        {
            return None;
        }
        let image = std::path::PathBuf::from(OsString::from_wide(&path[..length as usize]));
        (image.canonicalize().ok()? == program.canonicalize().ok()?).then_some(created)
    }

    pub(super) fn exit_code(&self) -> io::Result<Option<u32>> {
        wait_for_exit(&self.0, Duration::ZERO)
    }
}

fn wait_for_exit(handle: &OwnedHandle, timeout: Duration) -> io::Result<Option<u32>> {
    let millis = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
    // The owned process handle remains valid throughout both Win32 calls.
    let event = unsafe { WaitForSingleObject(handle.as_raw_handle(), millis) };
    match event {
        WAIT_TIMEOUT => Ok(None),
        WAIT_OBJECT_0 => {
            let mut exit_code = 0;
            if unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut exit_code) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Some(exit_code))
            }
        }
        _ => Err(io::Error::last_os_error()),
    }
}

pub(super) fn quote_windows(arg: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in arg.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }
        let escapes = if character == '"' {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        quoted.extend(std::iter::repeat_n('\\', escapes));
        quoted.push(character);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}
