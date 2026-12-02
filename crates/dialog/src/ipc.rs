//! Inside the calling app: hand the request to `arke.exe --pick <pipe>` and wait for the
//! answer without freezing the app (its Windows messages keep being pumped while the user picks).

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HMODULE, HWND, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostQuitMessage, QS_ALLINPUT,
    TranslateMessage, WM_QUIT,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::proto::{Request, Response};

/// How long Arke may take to connect to the pipe (cold start is well under a second).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The folder this DLL was loaded from (`arke.exe` sits next to it, or is named in
/// `arke-exe.txt`).
fn own_dir() -> Option<PathBuf> {
    let mut module = HMODULE::default();
    // SAFETY: `own_dir` is a valid code address inside this DLL, and `module` is a valid out
    // pointer; `UNCHANGED_REFCOUNT` keeps the module handle valid without incrementing refcount.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR((own_dir as *const ()).cast::<u16>()),
            &raw mut module,
        )
    };
    ok.ok()?;

    let mut buf = vec![0u16; 32768];
    // SAFETY: `module` is a valid module handle from `GetModuleHandleExW` and `buf` is writable.
    let n = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if n == 0 {
        return None;
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..n]))
        .parent()
        .map(Path::to_path_buf)
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned Win32 handle not closed elsewhere.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Waits for `event` while dispatching the thread's messages. Returns `false` on timeout or `WM_QUIT`.
fn pump_until(event: HANDLE, timeout: Option<Duration>) -> bool {
    let start = Instant::now();
    loop {
        let left = timeout.map(|t| t.saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return false;
        }
        let ms = left.map_or(u32::MAX, |l| {
            u32::try_from(l.as_millis().min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1)
        });
        let events = [event];
        // SAFETY: `event` is a valid event handle for the duration of the wait.
        let r = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&events), ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if r == WAIT_OBJECT_0 {
            return true;
        }
        if r.0 == WAIT_OBJECT_0.0 + 1 {
            let mut msg = MSG::default();
            loop {
                // SAFETY: `msg` is a valid out pointer on the current thread.
                let has_msg = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) };
                if !has_msg.as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    #[expect(
                        clippy::cast_possible_wrap,
                        reason = "Win32 PostQuitMessage takes i32 exit code from wParam"
                    )]
                    let code = msg.wParam.0 as i32;
                    // SAFETY: re-posts `WM_QUIT` with its original exit code so the app's own loop
                    // sees it after we bail out.
                    unsafe { PostQuitMessage(code) };
                    return false;
                }
                // SAFETY: `msg` was just populated by `PeekMessageW`.
                let _ = unsafe { TranslateMessage(&raw const msg) };
                // SAFETY: `msg` was just populated by `PeekMessageW`.
                let _ = unsafe { DispatchMessageW(&raw const msg) };
            }
            continue;
        }
        return false;
    }
}

/// Overlapped read/write of exactly `buf.len()` bytes, pumping messages meanwhile.
fn io(pipe: HANDLE, event: HANDLE, buf: &mut [u8], write: bool) -> bool {
    let mut done = 0usize;
    while done < buf.len() {
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut n = 0u32;
        let r = if write {
            // SAFETY: `pipe` is a valid overlapped pipe handle, `buf[done..]` is valid for read,
            // and `ov` / `n` remain valid until `GetOverlappedResult` completes.
            unsafe {
                WriteFile(
                    pipe,
                    Some(&buf[done..]),
                    Some(&raw mut n),
                    Some(&raw mut ov),
                )
            }
        } else {
            // SAFETY: `pipe` is a valid overlapped pipe handle, `buf[done..]` is writable, and
            // `ov` / `n` remain valid until `GetOverlappedResult` completes.
            unsafe {
                ReadFile(
                    pipe,
                    Some(&mut buf[done..]),
                    Some(&raw mut n),
                    Some(&raw mut ov),
                )
            }
        };
        match r {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                if !pump_until(event, None) {
                    return false;
                }
                // SAFETY: `ov.hEvent` was signaled by `pump_until`, and `ov` / `n` are valid.
                if unsafe { GetOverlappedResult(pipe, &raw const ov, &raw mut n, false) }.is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }
        if n == 0 {
            return false;
        }
        done += n as usize;
    }
    true
}

/// 128 bits no other program can guess, for the pipe's name.
fn unguessable() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u128(Instant::now().elapsed().as_nanos());
        h.finish()
    };
    format!("{:016x}{:016x}", half(1), half(2))
}

/// The image path of the process connected at the other end of `pipe`.
fn client_image(pipe: HANDLE) -> Option<PathBuf> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is a connected named pipe handle and `pid` is a valid out pointer.
    unsafe { GetNamedPipeClientProcessId(pipe, &raw mut pid) }.ok()?;
    // SAFETY: opening the peer process with query-limited access only.
    let h = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buf = vec![0u16; 1024];
    let mut len = u32::try_from(buf.len()).unwrap_or(1024);
    // SAFETY: `h.0` is a valid process handle and `buf` has `len` writable UTF-16 code units.
    unsafe {
        QueryFullProcessImageNameW(
            h.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .eq_ignore_ascii_case(b.to_string_lossy().trim_start_matches(r"\\?\"))
}

/// Asks Arke to show the picker. `None` when Arke couldn't be reached or broke off (the caller
/// falls back to Windows' own dialog).
pub(crate) fn pick(req: &Request, owner: HWND) -> Option<Response> {
    static N: AtomicU32 = AtomicU32::new(0);
    // SAFETY: `GetCurrentProcessId` has no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    let name = format!(
        r"\\.\pipe\arke-pick-{pid}-{}-{}",
        N.fetch_add(1, Ordering::Relaxed),
        unguessable()
    );
    let dir = own_dir()?;
    let exe = Some(dir.join("arke.exe"))
        .filter(|p| p.exists())
        .or_else(|| {
            std::fs::read_to_string(dir.join("arke-exe.txt"))
                .ok()
                .map(|s| PathBuf::from(s.trim()))
                .filter(|p| p.exists())
        });
    let Some(exe) = exe else {
        crate::log(&format!("pick: no arke.exe found from {}", dir.display()));
        return None;
    };

    let pipe_name = HSTRING::from(name.as_str());
    // SAFETY: `pipe_name` is a valid NUL-terminated UTF-16 string; `PIPE_REJECT_REMOTE_CLIENTS`
    // and `FILE_FLAG_FIRST_PIPE_INSTANCE` restrict it to one local instance.
    let pipe = Handle(unsafe {
        CreateNamedPipeW(
            &pipe_name,
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64 << 10,
            64 << 10,
            0,
            None,
        )
    });
    if pipe.0.is_invalid() {
        return None;
    }
    // SAFETY: creating a manual-reset, initially unsignaled unnamed event.
    let event = Handle(unsafe { CreateEventW(None, true, false, None) }.ok()?);
    // SAFETY: allows the spawned Arke picker window to come to the foreground over this app.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    if let Err(err) = std::process::Command::new(&exe)
        .args(["--pick", &name])
        .spawn()
    {
        crate::log(&format!("pick: can't start {}: {err}", exe.display()));
        return None;
    }

    let mut ov = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // SAFETY: `pipe.0` is an overlapped named pipe and `ov` remains valid until completion.
    let connect = unsafe { ConnectNamedPipe(pipe.0, Some(&raw mut ov)) };
    match connect {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
            if !pump_until(event.0, Some(CONNECT_TIMEOUT)) {
                crate::log("pick: arke didn't connect");
                return None;
            }
        }
        Err(_) => return None,
    }
    let _ = owner;
    match client_image(pipe.0) {
        Some(img) if same_file(&img, &exe) => {}
        other => {
            crate::log(&format!(
                "pick: the pipe's other end is not arke ({other:?}); Windows' dialog instead"
            ));
            return None;
        }
    }

    let mut out = Vec::new();
    crate::proto::write_msg(&mut out, req).ok()?;
    if !io(pipe.0, event.0, &mut out, true) {
        return None;
    }
    let mut len = [0u8; 4];
    if !io(pipe.0, event.0, &mut len, false) {
        crate::log("pick: the answer didn't arrive (pipe closed)");
        return None;
    }
    let body_len = u32::from_le_bytes(len).min(16 << 20) as usize;
    let mut body = vec![0u8; body_len];
    crate::log(&format!("pick: answer of {} bytes", body.len()));
    if !io(pipe.0, event.0, &mut body, false) {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

// Keep `c_void` imported for `own_dir` cast.
const _: fn(*const c_void) = |_| {};
