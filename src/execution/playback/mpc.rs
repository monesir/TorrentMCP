//! Bounded MPC-HC subtitle selection over the launched process's Win32 API.
use crate::execution::local_job;
use std::{
    cell::RefCell,
    io,
    path::Path,
    ptr, thread,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    System::{DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW},
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
        GetClassNameW, GetWindowThreadProcessId, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
        SMTO_ABORTIFHUNG, SendMessageTimeoutW, TranslateMessage, UnregisterClassW, WM_COPYDATA,
        WNDCLASSW,
    },
};

const CONNECT: usize = 0x5000_0000;
const TRACKS: usize = 0x5000_0004;
const CURRENT: usize = 0x5000_000D;
const GET_TRACKS: usize = 0xA000_3000;
const SET_TRACK: usize = 0xA000_2005;
const OPEN_FILE: usize = 0xA000_0000;
const INSTANCE_COMMAND_LINE: usize = 0x006A_BE51;

#[derive(Default)]
struct Connection {
    process: u32,
    host: HWND,
    peer: HWND,
    connected: bool,
    names: Vec<String>,
    current: Option<i32>,
    track_response: bool,
}

thread_local! {
    static CONNECTION: RefCell<Connection> = RefCell::new(Connection::default());
}

pub(super) struct Control {
    host: HWND,
    instance: HINSTANCE,
    class_name: Vec<u16>,
}

pub(super) struct TrackState {
    pub names: Vec<String>,
    pub current: Option<i32>,
    pub connected: bool,
}

impl Control {
    pub(super) fn new() -> io::Result<Self> {
        if CONNECTION.with(|state| !state.borrow().host.is_null()) {
            return Err(io::Error::other(
                "MPC controller already active on this thread",
            ));
        }
        let class_name = wide(&format!("TorrentXSubtitle-{}", local_job::next_job_id()));
        // The class name, module instance and window procedure remain valid
        // until this thread destroys the window and unregisters the class.
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        if instance.is_null() {
            return Err(io::Error::last_os_error());
        }
        let layout = WNDCLASSW {
            lpfnWndProc: Some(receive),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        if unsafe { RegisterClassW(&layout) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let host = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            )
        };
        if host.is_null() {
            let error = io::Error::last_os_error();
            unsafe {
                UnregisterClassW(class_name.as_ptr(), instance);
            }
            return Err(error);
        }
        CONNECTION.with(|state| {
            *state.borrow_mut() = Connection {
                host,
                ..Connection::default()
            }
        });
        Ok(Self {
            host,
            instance,
            class_name,
        })
    }

    pub(super) fn arm(&self, pid: u32) {
        CONNECTION.with(|state| state.borrow_mut().process = pid);
    }

    pub(super) fn state(&self) -> TrackState {
        CONNECTION.with(|state| {
            let state = state.borrow();
            TrackState {
                names: state.names.iter().take(64).cloned().collect(),
                current: state.current,
                connected: state.connected,
            }
        })
    }

    pub(super) fn select(
        &self,
        playlist: &str,
        target: &str,
        subtitles: &[String],
        cancel: &CancellationToken,
        max_wait: Duration,
    ) -> bool {
        let deadline = Instant::now() + max_wait;
        let mut bound = false;
        let mut opened = false;
        let mut selected = None;
        let mut queried = Instant::now();
        while Instant::now() < deadline && !cancel.is_cancelled() {
            pump(deadline);
            if !bound {
                let pid = CONNECTION.with(|state| state.borrow().process);
                if let Some(peer) = find_player_window(pid) {
                    CONNECTION.with(|state| state.borrow_mut().peer = peer);
                    if !self.bind(peer, deadline) {
                        return false;
                    }
                    bound = true;
                }
            }
            let connected = CONNECTION.with(|state| state.borrow().connected);
            if connected && !opened {
                if !self.send(OPEN_FILE, playlist, deadline) {
                    return false;
                }
                opened = true;
                // Query immediately after sending the exact playlist.
                queried = Instant::now()
                    .checked_sub(Duration::from_millis(100))
                    .unwrap_or_else(Instant::now);
            }
            if opened && queried.elapsed() >= Duration::from_millis(100) {
                self.send(GET_TRACKS, "", deadline);
                if selected.is_none() {
                    let index = CONNECTION.with(|state| {
                        let state = state.borrow();
                        state
                            .track_response
                            .then(|| external_track(&state.names, target, subtitles))
                            .flatten()
                    });
                    if let Some(index) = index {
                        CONNECTION.with(|state| state.borrow_mut().current = None);
                        if !self.send(SET_TRACK, &index.to_string(), deadline) {
                            return false;
                        }
                        selected = Some(index);
                        self.send(GET_TRACKS, "", deadline);
                    }
                }
                queried = Instant::now();
            }
            if selected.is_some_and(|index| {
                CONNECTION.with(|state| state.borrow().current == Some(index as i32))
            }) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn bind(&self, peer: HWND, deadline: Instant) -> bool {
        // MPC-HC accepts an instance command line with a DWORD argument count
        // followed by UTF-16 strings. It parses /slave as a signed 32-bit HWND.
        let handle = (self.host as isize as i32).to_string();
        let data = ["/slave", handle.as_str()]
            .into_iter()
            .flat_map(wide)
            .flat_map(u16::to_le_bytes);
        let bytes = 2u32
            .to_le_bytes()
            .into_iter()
            .chain(data)
            .collect::<Vec<_>>();
        send_copy_data(peer, 0, INSTANCE_COMMAND_LINE, &bytes, 1_000, deadline)
            .is_some_and(|reply| reply != 0)
    }

    fn send(&self, command: usize, value: &str, deadline: Instant) -> bool {
        let (peer, pid) = CONNECTION.with(|state| {
            let state = state.borrow();
            (state.peer, state.process)
        });
        if peer.is_null() || window_process(peer) != pid {
            return false;
        }
        let bytes = wide(value)
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        send_copy_data(peer, self.host as usize, command, &bytes, 500, deadline).is_some()
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        CONNECTION.with(|state| *state.borrow_mut() = Connection::default());
        // Called on the same blocking thread that created this window.
        unsafe {
            DestroyWindow(self.host);
            UnregisterClassW(self.class_name.as_ptr(), self.instance);
        }
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn window_process(window: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, &mut pid);
    }
    pid
}

fn send_copy_data(
    peer: HWND,
    sender: usize,
    command: usize,
    bytes: &[u8],
    limit: u32,
    deadline: Instant,
) -> Option<usize> {
    let remain = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if remain == 0 {
        return None;
    }
    let payload = COPYDATASTRUCT {
        dwData: command,
        cbData: u32::try_from(bytes.len()).ok()?,
        lpData: bytes.as_ptr().cast_mut().cast(),
    };
    let mut result = 0usize;
    // WM_COPYDATA marshals the payload for this synchronous, bounded call.
    let delivered = unsafe {
        SendMessageTimeoutW(
            peer,
            WM_COPYDATA,
            sender,
            (&payload as *const COPYDATASTRUCT) as LPARAM,
            SMTO_ABORTIFHUNG,
            remain.min(limit as u128) as u32,
            &mut result,
        )
    };
    (delivered != 0).then_some(result)
}

fn pump(deadline: Instant) {
    let mut message = MSG::default();
    while Instant::now() < deadline
        && unsafe { PeekMessageW(&mut message, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0
    {
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn find_player_window(pid: u32) -> Option<HWND> {
    struct Search {
        pid: u32,
        found: HWND,
        ambiguous: bool,
    }
    unsafe extern "system" fn inspect_window(window: HWND, data: LPARAM) -> i32 {
        // EnumWindows invokes this callback synchronously. The caller's search
        // value stays alive and is used only through this one callback.
        let search = unsafe { &mut *(data as *mut Search) };
        if window_process(window) != search.pid {
            return 1;
        }
        let mut name = [0u16; 128];
        let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        if length > 0 && String::from_utf16_lossy(&name[..length as usize]) == "MediaPlayerClassicW"
        {
            if !search.found.is_null() {
                search.ambiguous = true;
                return 0;
            }
            search.found = window;
        }
        1
    }
    let mut search = Search {
        pid,
        found: ptr::null_mut(),
        ambiguous: false,
    };
    unsafe {
        EnumWindows(Some(inspect_window), (&mut search as *mut Search) as LPARAM);
    }
    (!search.ambiguous && !search.found.is_null()).then_some(search.found)
}

unsafe extern "system" fn receive(
    host: HWND,
    message: u32,
    sender: WPARAM,
    data: LPARAM,
) -> LRESULT {
    if message == WM_COPYDATA && data != 0 {
        let peer = sender as HWND;
        let consumed = CONNECTION.with(|state| {
            let Ok(mut state) = state.try_borrow_mut() else {
                return false;
            };
            if host != state.host
                || state.process == 0
                || peer.is_null()
                || window_process(peer) != state.process
            {
                return false;
            }
            // USER32 supplies this COPYDATASTRUCT and a readable payload for
            // the duration of the window procedure; never retain its pointer.
            let payload = unsafe { &*(data as *const COPYDATASTRUCT) };
            if payload.lpData.is_null()
                || payload.cbData == 0
                || payload.cbData > 131_072
                || payload.cbData % 2 != 0
            {
                return false;
            }
            let bytes = unsafe {
                std::slice::from_raw_parts(payload.lpData.cast::<u8>(), payload.cbData as usize)
            };
            let text = String::from_utf16_lossy(
                &bytes
                    .chunks_exact(2)
                    .map(|part| u16::from_le_bytes([part[0], part[1]]))
                    .collect::<Vec<_>>(),
            );
            let text = text.trim_end_matches('\0');
            match payload.dwData {
                CONNECT => {
                    state.connected = true;
                    state.peer = peer;
                }
                TRACKS => {
                    (state.names, state.current) = track_names(text);
                    state.track_response = true;
                }
                CURRENT => {
                    if let Ok(index) = text.trim().parse() {
                        state.current = Some(index);
                    }
                }
                _ => {}
            }
            true
        });
        if consumed {
            return 1;
        }
    }
    unsafe { DefWindowProcW(host, message, sender, data) }
}

fn track_names(value: &str) -> (Vec<String>, Option<i32>) {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                part.push('|');
            }
            '|' => parts.push(std::mem::take(&mut part)),
            _ => part.push(character),
        }
    }
    match part.trim().parse() {
        Ok(index) => (parts, Some(index)),
        Err(_) => (Vec::new(), Some(-2)),
    }
}

fn external_track(names: &[String], target: &str, subtitles: &[String]) -> Option<usize> {
    let start = names.len().checked_sub(subtitles.len())?;
    let external = &names[start..];
    if !external
        .iter()
        .zip(subtitles)
        .all(|(label, path)| matches_track(label, path))
    {
        return None;
    }
    let mut matches = external
        .iter()
        .enumerate()
        .filter(|(_, label)| matches_track(label, target));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(start + index)
}

fn matches_track(label: &str, path: &str) -> bool {
    let path = Path::new(path);
    let label = label.trim().to_lowercase();
    [path.file_name(), path.file_stem()]
        .into_iter()
        .flatten()
        .any(|name| {
            let key = name.to_string_lossy().to_lowercase();
            label == key
                || label.starts_with(&format!("{key} "))
                || label.ends_with(&format!(" {key}"))
                || label.contains(&format!("[{key}]"))
                || label.contains(&format!("({key})"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_embedded_tracks_and_refuses_ambiguous_labels() {
        let (labels, index) = track_names(r"English\| SDH|عربي|English|عربي|2");
        assert_eq!(labels[0], "English| SDH");
        assert_eq!(index, Some(2));
        let paths: Vec<String> = vec!["C:/Subs/English.srt".into(), "C:/Subs/عربي.srt".into()];
        assert_eq!(external_track(&labels, &paths[1], &paths), Some(3));
        let ambiguous = vec!["عربي".into(), "عربي".into()];
        let paths: Vec<String> = vec!["C:/One/عربي.srt".into(), "C:/Two/عربي.srt".into()];
        assert!(external_track(&ambiguous, &paths[1], &paths).is_none());
        assert!(
            external_track(
                &["Arabic".into()],
                "C:/Subs/ar.srt",
                &["C:/Subs/ar.srt".into()]
            )
            .is_none()
        );
    }
}
