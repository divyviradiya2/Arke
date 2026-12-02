//! Arke as the Windows Open / Save Common Item Dialog.
//!
//! This DLL is registered per user (`HKCU\Software\Classes\CLSID\...`) as the COM server of
//! Windows' `FileOpenDialog` and `FileSaveDialog` classes, so apps that ask Windows for the
//! common file dialog load it.
//!
//! Each object wraps Windows' real dialog (loaded directly from `comdlg32.dll`, bypassing the
//! registry): every call the app makes is recorded and passed on to it. `Show` asks `arke.exe`
//! (see `ipc`); if the app added its own controls (`IFileDialogCustomize`) or Arke cannot be
//! reached, the real Windows dialog is shown instead, already configured as the app asked.

#![expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "windows::core::implement macro expansion triggers these pedantic lints"
)]

pub mod proto;

#[cfg(windows)]
#[cfg_attr(
    test,
    expect(dead_code, reason = "tests use canned responses instead of IPC")
)]
mod ipc;

/// Appends one diagnostic line to `%LOCALAPPDATA%/Arke/dialog.log` (capped at 256 KB).
pub(crate) fn log(line: &str) {
    use std::io::Write;
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(base).join("Arke");
    let path = dir.join("dialog.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 << 10) {
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let app = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let _ = writeln!(
            f,
            "{secs} {app}[{}] dll {} {line}",
            std::process::id(),
            env!("CARGO_PKG_VERSION")
        );
    }
}

#[cfg(windows)]
mod com {
    use std::cell::RefCell;
    use std::ffi::c_void;

    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_POINTER,
        ERROR_CANCELLED, HWND, S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{
        BIND_OPTS, CoTaskMemAlloc, CoTaskMemFree, CreateBindCtx, IClassFactory, IClassFactory_Impl,
        STGM_CREATE,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Ole::{
        IObjectWithSite, IObjectWithSite_Impl, IOleWindow, IOleWindow_Impl,
    };
    use windows::Win32::System::SystemServices::SFGAO_FILESYSTEM;
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::Shell::Common::{COMDLG_FILTERSPEC, ITEMIDLIST};
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyDescriptionList, IPropertyStore, PSCreateMemoryPropertyStore,
    };
    use windows::Win32::UI::Shell::{
        CDCONTROLSTATEF, FDAP, FDE_OVERWRITE_RESPONSE, FDE_SHAREVIOLATION_RESPONSE,
        FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_OVERWRITEPROMPT, FOS_PICKFOLDERS,
        FileOpenDialog, FileSaveDialog, IFileDialog, IFileDialog_Impl, IFileDialog2,
        IFileDialog2_Impl, IFileDialog2_Vtbl, IFileDialogControlEvents,
        IFileDialogControlEvents_Impl, IFileDialogCustomize, IFileDialogCustomize_Impl,
        IFileDialogCustomize_Vtbl, IFileDialogEvents, IFileDialogEvents_Impl, IFileOpenDialog,
        IFileOpenDialog_Impl, IFileOpenDialog_Vtbl, IFileOperationProgressSink, IFileSaveDialog,
        IFileSaveDialog_Impl, IFileSaveDialog_Vtbl, IShellItem, IShellItemArray, IShellItemFilter,
        SHCreateItemFromIDList, SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists,
        SHSimpleIDListFromPath, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };
    use windows::core::{
        GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement, w,
    };
    use windows_core::{BOOL as WBOOL, IUnknownImpl as _};

    use crate::proto::{Filter, Mode, Request};

    /// How long to wait before offering a pick to the app again after its `OnFileOk` said `S_FALSE`
    /// (e.g. Firefox's `security.notification_enable_delay` of 500 ms).
    const SECOND_OFFER_MS: u64 = 700;

    type DllGetClassObjectFn =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

    /// `comdlg32.dll`'s own `DllGetClassObject` (our HKCU registration would otherwise point
    /// `CoCreateInstance` back at us).
    fn comdlg32_class_object() -> Result<DllGetClassObjectFn> {
        // SAFETY: loading system DLL `comdlg32.dll`.
        let lib = unsafe { LoadLibraryW(w!("comdlg32.dll")) }?;
        // SAFETY: `lib` is a valid module handle for `comdlg32.dll`.
        let f = unsafe { GetProcAddress(lib, windows::core::s!("DllGetClassObject")) }
            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        // SAFETY: `DllGetClassObject` has the standard COM `DllGetClassObjectFn` signature.
        Ok(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, DllGetClassObjectFn>(f)
        })
    }

    /// Windows' own dialog class, loaded directly from `comdlg32.dll`.
    fn real_dialog(clsid: &GUID) -> Result<IFileDialog> {
        let f = comdlg32_class_object()?;
        let mut factory: *mut c_void = std::ptr::null_mut();
        // SAFETY: `f` is `comdlg32!DllGetClassObject` and `factory` is a valid out pointer.
        unsafe { f(clsid, &IClassFactory::IID, &raw mut factory) }.ok()?;
        // SAFETY: `DllGetClassObject` returned `S_OK` with a valid `IClassFactory` pointer.
        let factory = unsafe { IClassFactory::from_raw(factory) };
        // SAFETY: creating an unaggregated `IFileDialog` instance from the real factory.
        unsafe { factory.CreateInstance::<Option<&IUnknown>, IFileDialog>(None) }
    }

    fn wstr(p: &PCWSTR) -> String {
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: caller passed a valid NUL-terminated UTF-16 `PCWSTR`.
            unsafe { p.to_string() }.unwrap_or_default()
        }
    }

    fn co_string(s: &str) -> Result<PWSTR> {
        let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: allocating `w.len() * 2` bytes with the COM task allocator.
        let p = unsafe { CoTaskMemAlloc(w.len() * 2) }.cast::<u16>();
        if p.is_null() {
            return Err(E_FAIL.into());
        }
        // SAFETY: `p` has `w.len()` writable `u16` elements and does not overlap `w`.
        unsafe { std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len()) };
        Ok(PWSTR(p))
    }

    fn item_path(item: &IShellItem) -> Option<String> {
        // SAFETY: `item` is a valid `IShellItem`.
        let p = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
        // SAFETY: `p` is a NUL-terminated COM-allocated UTF-16 string.
        let s = unsafe { p.to_string() }.ok();
        // SAFETY: `p` was allocated by `GetDisplayName` with the COM task allocator.
        unsafe { CoTaskMemFree(Some(p.0.cast::<c_void>())) };
        s
    }

    /// A shell item for a path; a file being saved may not exist yet, so we try a create-mode
    /// bind context (producing a real `SFGAO_FILESYSTEM` item that print drivers expect) before
    /// falling back to `SHSimpleIDListFromPath`.
    fn item_for(path: &str) -> Result<IShellItem> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let direct =
            unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None) };
        if let Ok(i) = direct {
            return Ok(i);
        }
        // SAFETY: creating a bind context on the current COM thread.
        if let Ok(bc) = unsafe { CreateBindCtx(0) } {
            let opts = BIND_OPTS {
                cbStruct: std::mem::size_of::<BIND_OPTS>() as u32,
                grfFlags: 0,
                grfMode: STGM_CREATE.0,
                dwTickCountDeadline: 0,
            };
            // SAFETY: `opts` is a valid `BIND_OPTS` struct.
            if unsafe { bc.SetBindOptions(&raw const opts) }.is_ok() {
                // SAFETY: `wide` is NUL-terminated UTF-16 and `bc` is a valid `IBindCtx`.
                if let Ok(i) = unsafe {
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), &bc)
                } {
                    return Ok(i);
                }
            }
        }
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let pidl = unsafe { SHSimpleIDListFromPath(PCWSTR(wide.as_ptr())) };
        if pidl.is_null() {
            return Err(E_FAIL.into());
        }
        // SAFETY: `pidl` is non-null and valid.
        let r = unsafe { SHCreateItemFromIDList::<IShellItem>(pidl) };
        // SAFETY: `pidl` was allocated by `SHSimpleIDListFromPath`.
        unsafe { CoTaskMemFree(Some(pidl.cast::<c_void>())) };
        r
    }

    fn items_for(paths: &[String]) -> Result<IShellItemArray> {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
        for p in paths {
            let wide: Vec<u16> = p.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is NUL-terminated UTF-16.
            let pidl = unsafe { SHSimpleIDListFromPath(PCWSTR(wide.as_ptr())) };
            if !pidl.is_null() {
                pidls.push(pidl);
            }
        }
        let consts: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| (*p).cast_const()).collect();
        // SAFETY: every pointer in `consts` is a valid `ITEMIDLIST`.
        let r = unsafe { SHCreateShellItemArrayFromIDLists(&consts) };
        for p in pidls {
            // SAFETY: each `p` was allocated by `SHSimpleIDListFromPath`.
            unsafe { CoTaskMemFree(Some(p.cast::<c_void>())) };
        }
        r
    }

    fn trace(call: &str) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ON.get_or_init(|| std::env::var_os("ARKE_DIALOG_TRACE").is_some()) {
            crate::log(&format!("call {call}"));
        }
    }

    fn exe_name() -> String {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }

    #[derive(Default)]
    struct State {
        options: FILEOPENDIALOGOPTIONS,
        title: String,
        ok_label: String,
        filters: Vec<Filter>,
        type_index: u32,
        default_ext: String,
        folder: Option<String>,
        default_folder: Option<String>,
        file_name: String,
        customized: bool,
        sinks: Vec<(u32, IFileDialogEvents)>,
        properties: Option<IPropertyStore>,
        result: Option<Vec<String>>,
        probe: Option<String>,
        showing_owner: Option<isize>,
    }

    // `Agile = false`: Windows' dialog answers no to `IAgileObject` and `IMarshal`, so apps in
    // another apartment get COM's proxy as they expect.
    #[implement(
        IFileOpenDialog,
        IFileSaveDialog,
        IFileDialog2,
        IFileDialogCustomize,
        IOleWindow,
        IObjectWithSite,
        Agile = false
    )]
    struct Dialog {
        save: bool,
        real: IFileDialog,
        st: RefCell<State>,
    }

    const TABLES: [(GUID, usize); 7] = [
        (
            IUnknown::IID,
            size_of::<windows_core::IInspectable_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileOpenDialog::IID,
            size_of::<IFileOpenDialog_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileSaveDialog::IID,
            size_of::<IFileSaveDialog_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileDialog2::IID,
            size_of::<IFileDialog2_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileDialogCustomize::IID,
            size_of::<IFileDialogCustomize_Vtbl>() / size_of::<usize>(),
        ),
        (
            IOleWindow::IID,
            size_of::<windows::Win32::System::Ole::IOleWindow_Vtbl>() / size_of::<usize>(),
        ),
        (
            IObjectWithSite::IID,
            size_of::<windows::Win32::System::Ole::IObjectWithSite_Vtbl>() / size_of::<usize>(),
        ),
    ];

    static COPIES: parking_lot::Mutex<Vec<(usize, usize)>> = parking_lot::Mutex::new(Vec::new());

    unsafe extern "system" fn query_without_inspectable(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if !iid.is_null() {
            // SAFETY: `iid` was checked non-null.
            let wanted = unsafe { *iid };
            if wanted == windows::core::IInspectable::IID {
                if !out.is_null() {
                    // SAFETY: `out` is a valid non-null out pointer.
                    unsafe { *out = std::ptr::null_mut() };
                }
                return E_NOINTERFACE;
            }
        }
        // SAFETY: `this` points to a COM interface whose first slot is our copied vtable pointer.
        let table = unsafe { *(this.cast::<*const usize>()) };
        // SAFETY: `table.sub(1)` points to the slot storing the original vtable pointer.
        let prev = unsafe { table.sub(1) };
        // SAFETY: `prev` is a valid aligned pointer to the original vtable pointer.
        let original = unsafe { *prev } as *const usize;
        // SAFETY: `original` points to the original vtable whose first entry is `QueryInterface`.
        let first_slot = unsafe { *original };
        // SAFETY: `first_slot` is the original `QueryInterface` function pointer.
        let query: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT = unsafe { std::mem::transmute(first_slot) };
        // SAFETY: forwarding to the original `QueryInterface` with the caller's arguments.
        unsafe { query(this, iid, out) }
    }

    /// Creates a new dialog as COM sees it, patching vtables to reject `IInspectable` so .NET
    /// WinRT (`CsWinRT`) does not misclassify it as a WinRT object.
    fn make(save: bool) -> Result<IUnknown> {
        let unk: IUnknown = Dialog::new(save)?.into();
        let mut copies = COPIES.lock();
        for (iid, len) in TABLES {
            let mut slot = std::ptr::null_mut();
            // SAFETY: querying our own `unk` for `iid`.
            if unsafe { unk.query(&raw const iid, &raw mut slot) }.is_err() || slot.is_null() {
                continue;
            }
            // SAFETY: `slot` was just returned by `unk.query`; `from_raw` releases the extra ref.
            let tmp = unsafe { IUnknown::from_raw(slot) };
            let field = tmp.as_raw().cast::<usize>();
            drop(tmp);
            // SAFETY: `field` points to the vtable slot of this interface.
            let table = unsafe { *field };
            if copies.iter().any(|&(_, copy)| copy == table) {
                continue;
            }
            let copy = if let Some(&(_, copy)) = copies.iter().find(|&&(orig, _)| orig == table) {
                copy
            } else {
                let mut t = Vec::with_capacity(len + 1);
                t.push(table);
                t.push(query_without_inspectable as *const () as usize);
                for i in 1..len {
                    // SAFETY: `table` has `len` function pointers for this interface vtable.
                    let slot_ptr = unsafe { (table as *const usize).add(i) };
                    // SAFETY: `slot_ptr` is within the `len`-entry vtable.
                    t.push(unsafe { *slot_ptr });
                }
                let ptr = Box::leak(t.into_boxed_slice()).as_ptr();
                // SAFETY: `ptr` has `len + 1` elements; advancing by 1 skips the original table slot.
                let copy = unsafe { ptr.add(1) } as usize;
                copies.push((table, copy));
                copy
            };
            // SAFETY: replacing the vtable pointer in `unk`'s interface slot with our copy.
            unsafe { *field = copy };
        }
        drop(copies);
        Ok(unk)
    }

    impl Dialog {
        fn new(save: bool) -> Result<Self> {
            let real = real_dialog(if save {
                &FileSaveDialog
            } else {
                &FileOpenDialog
            })?;
            // SAFETY: `real` is a valid `IFileDialog`.
            let options = unsafe { real.GetOptions() }.unwrap_or_default();
            Ok(Self {
                save,
                real,
                st: RefCell::new(State {
                    type_index: 1,
                    options,
                    ..Default::default()
                }),
            })
        }

        fn request(&self, owner: HWND) -> Request {
            let st = self.st.borrow();
            let mode = if st.options.0 & FOS_PICKFOLDERS.0 != 0 {
                Mode::Folder
            } else if self.save {
                Mode::Save
            } else {
                Mode::Open
            };
            let (file_dir, clean_file_name) = {
                let p = std::path::Path::new(&st.file_name);
                if p.is_absolute() {
                    (
                        p.parent().map(|d| d.to_string_lossy().into_owned()),
                        p.file_name().map_or_else(
                            || st.file_name.clone(),
                            |n| n.to_string_lossy().into_owned(),
                        ),
                    )
                } else {
                    (None, st.file_name.clone())
                }
            };
            let folder = st
                .folder
                .clone()
                .or_else(|| st.default_folder.clone())
                .or(file_dir)
                .or_else(|| {
                    // SAFETY: `self.real` is a valid `IFileDialog`.
                    unsafe { self.real.GetFolder() }
                        .ok()
                        .and_then(|item| item_path(&item))
                });
            Request {
                mode,
                multi: st.options.0 & FOS_ALLOWMULTISELECT.0 != 0,
                title: st.title.clone(),
                ok_label: st.ok_label.clone(),
                folder,
                file_name: clean_file_name,
                filters: st.filters.clone(),
                filter_index: st.type_index.max(1),
                default_ext: st.default_ext.trim_start_matches('.').to_owned(),
                overwrite_prompt: self.save && st.options.0 & FOS_OVERWRITEPROMPT.0 != 0,
                owner: owner.0 as isize,
                app: exe_name(),
                folder_label: String::new(),
            }
        }
    }

    fn probe_paths() -> Option<(String, String)> {
        let dir = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir"))?,
        );
        let file = ["win.ini", "notepad.exe", "explorer.exe"]
            .iter()
            .map(|n| dir.join(n))
            .find(|p| p.is_file())?;
        dir.is_dir().then(|| {
            (
                dir.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            )
        })
    }

    impl Dialog_Impl {
        fn folder_label(&self) -> String {
            let (sinks, before, plain_open) = {
                let st = self.st.borrow();
                (
                    st.sinks
                        .iter()
                        .map(|(_, s)| s.clone())
                        .collect::<Vec<IFileDialogEvents>>(),
                    st.ok_label.clone(),
                    !self.save && st.options.0 & FOS_PICKFOLDERS.0 == 0,
                )
            };
            if !plain_open || sinks.is_empty() {
                return String::new();
            }
            let Some((folder, file)) = probe_paths() else {
                return String::new();
            };
            let Ok(me) = self.to_interface::<IFileOpenDialog>().cast::<IFileDialog>() else {
                return String::new();
            };
            let ask = |path: &str| -> String {
                {
                    let mut st = self.st.borrow_mut();
                    st.probe = Some(path.to_owned());
                    st.ok_label = String::new();
                }
                for s in &sinks {
                    // SAFETY: `s` is a valid `IFileDialogEvents` and `me` is our `IFileDialog`.
                    let _ = unsafe {
                        (Interface::vtable(s).OnSelectionChange)(
                            Interface::as_raw(s),
                            Interface::as_raw(&me),
                        )
                    };
                }
                self.st.borrow().ok_label.clone()
            };
            let for_folder = ask(&folder);
            let for_file = ask(&file);
            {
                let mut st = self.st.borrow_mut();
                st.probe = None;
                st.ok_label = if for_file.trim().is_empty() {
                    before
                } else {
                    for_file.clone()
                };
            }
            crate::proto::folder_label_from(&for_folder, &for_file)
        }
    }

    struct Shown<'a>(&'a RefCell<State>);
    impl Drop for Shown<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().showing_owner = None;
        }
    }

    impl windows::Win32::UI::Shell::IModalWindow_Impl for Dialog_Impl {
        #[expect(
            clippy::too_many_lines,
            reason = "modal dialog lifecycle and event sink handling in one flow"
        )]
        fn Show(&self, owner: HWND) -> Result<()> {
            trace("Show");
            let _shown = Shown(&self.st);
            let off = std::env::var_os("ARKE_DIALOG_OFF").is_some();
            if off || self.st.borrow().customized {
                crate::log(&format!(
                    "show: Windows' dialog (customized={})",
                    self.st.borrow().customized
                ));
                // SAFETY: `self.real` is a valid `IFileDialog` and `owner` is the caller's HWND.
                return unsafe { self.real.Show(Some(owner)) };
            }
            let folder_label = self.folder_label();
            let mut req = self.request(owner);
            req.folder_label = folder_label;
            let has_owner = !owner.is_invalid();
            {
                let mut pid = 0u32;
                // SAFETY: `owner` is an HWND (possibly null) and `pid` is a valid out pointer.
                unsafe { GetWindowThreadProcessId(owner, Some(&raw mut pid)) };
                // SAFETY: `GetForegroundWindow` has no preconditions.
                let front = unsafe { GetForegroundWindow() } == owner;
                crate::log(&format!(
                    "show: {:?}, owner {:?} of process {pid}, owner in front: {front}",
                    req.mode, owner.0
                ));
            }
            if has_owner {
                // SAFETY: disabling the owner window for modal dialog behavior.
                let _ = unsafe { EnableWindow(owner, false) };
            }
            {
                let sinks: Vec<IFileDialogEvents> = self
                    .st
                    .borrow()
                    .sinks
                    .iter()
                    .map(|(_, s)| s.clone())
                    .collect();
                if !sinks.is_empty()
                    && let Ok(me) = self.to_interface::<IFileOpenDialog>().cast::<IFileDialog>()
                {
                    for s in &sinks {
                        // SAFETY: `s` is a valid `IFileDialogEvents` and `me` is our `IFileDialog`.
                        let _ = unsafe {
                            (Interface::vtable(s).OnFolderChange)(
                                Interface::as_raw(s),
                                Interface::as_raw(&me),
                            )
                        };
                    }
                }
            }
            self.st.borrow_mut().showing_owner = Some(owner.0 as isize);
            #[cfg(test)]
            let answer = tests::CANNED.with(|c| c.borrow_mut().take());
            #[cfg(not(test))]
            let answer = crate::ipc::pick(&req, owner);
            if has_owner {
                // SAFETY: re-enabling the owner window after our modal dialog closes.
                let _ = unsafe { EnableWindow(owner, true) };
                // SAFETY: restoring foreground focus to the owner window.
                let _ = unsafe { SetForegroundWindow(owner) };
            }
            let Some(resp) = answer else {
                crate::log(&format!(
                    "show: no answer from arke ({:?}), Windows' dialog",
                    req.mode
                ));
                // SAFETY: `self.real` is a valid `IFileDialog`.
                return unsafe { self.real.Show(Some(owner)) };
            };
            if resp.windows {
                crate::log("show: user chose Windows' dialog for this app");
                // SAFETY: `self.real` is a valid `IFileDialog`.
                return unsafe { self.real.Show(Some(owner)) };
            }
            if !resp.ok || resp.paths.is_empty() {
                crate::log("show: cancelled");
                return Err(ERROR_CANCELLED.to_hresult().into());
            }
            crate::log(&format!(
                "show: {:?} picked {} item(s), {} event sink(s)",
                req.mode,
                resp.paths.len(),
                self.st.borrow().sinks.len()
            ));
            {
                let mut st = self.st.borrow_mut();
                st.type_index = resp.filter_index.max(1);
                st.file_name = std::path::Path::new(&resp.paths[0])
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
                st.result = Some(resp.paths);
            }
            let me: IFileDialog = self.to_interface::<IFileOpenDialog>().cast()?;
            let sinks: Vec<IFileDialogEvents> = self
                .st
                .borrow()
                .sinks
                .iter()
                .map(|(_, s)| s.clone())
                .collect();
            for s in sinks {
                // SAFETY: `s` is a valid `IFileDialogEvents` and `me` is our `IFileDialog`.
                let mut hr = unsafe {
                    (Interface::vtable(&s).OnFileOk)(Interface::as_raw(&s), Interface::as_raw(&me))
                };
                if hr == S_FALSE {
                    std::thread::sleep(std::time::Duration::from_millis(SECOND_OFFER_MS));
                    // SAFETY: retrying `OnFileOk` after input-protection delay.
                    hr = unsafe {
                        (Interface::vtable(&s).OnFileOk)(
                            Interface::as_raw(&s),
                            Interface::as_raw(&me),
                        )
                    };
                }
                if hr == S_FALSE {
                    crate::log("show: app refused choice in OnFileOk (S_FALSE)");
                    self.st.borrow_mut().result = None;
                    return Err(ERROR_CANCELLED.to_hresult().into());
                }
            }
            Ok(())
        }
    }

    impl IOleWindow_Impl for Dialog_Impl {
        fn GetWindow(&self) -> Result<HWND> {
            trace("GetWindow");
            if let Some(h) = self.st.borrow().showing_owner {
                return Ok(HWND(h as *mut c_void));
            }
            let ole = self.real.cast::<IOleWindow>()?;
            // SAFETY: `ole` is a valid `IOleWindow` on `self.real`.
            unsafe { ole.GetWindow() }
        }

        fn ContextSensitiveHelp(&self, enter: WBOOL) -> Result<()> {
            trace("ContextSensitiveHelp");
            let ole = self.real.cast::<IOleWindow>()?;
            // SAFETY: `ole` is a valid `IOleWindow` on `self.real`.
            unsafe { ole.ContextSensitiveHelp(enter.as_bool()) }
        }
    }

    impl IFileDialog2_Impl for Dialog_Impl {
        fn SetCancelButtonLabel(&self, label: &PCWSTR) -> Result<()> {
            trace("SetCancelButtonLabel");
            let d2 = self.real.cast::<IFileDialog2>()?;
            // SAFETY: `d2` is a valid `IFileDialog2` and `label` is a `PCWSTR` from the caller.
            unsafe { d2.SetCancelButtonLabel(*label) }
        }

        fn SetNavigationRoot(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetNavigationRoot");
            let d2 = self.real.cast::<IFileDialog2>()?;
            let item = psi.ok()?;
            // SAFETY: `d2` and `item` are valid COM interfaces.
            unsafe { d2.SetNavigationRoot(item) }
        }
    }

    impl IObjectWithSite_Impl for Dialog_Impl {
        fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
            trace("SetSite");
            let ows = self.real.cast::<IObjectWithSite>()?;
            // SAFETY: `ows` is a valid `IObjectWithSite`.
            unsafe { ows.SetSite(site.as_ref()) }
        }

        fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
            trace("GetSite");
            let ows = self.real.cast::<IObjectWithSite>()?;
            // SAFETY: forwarding `GetSite` to `self.real`'s `IObjectWithSite` vtable.
            unsafe { (Interface::vtable(&ows).GetSite)(Interface::as_raw(&ows), iid, out) }.ok()
        }
    }

    impl IFileDialog_Impl for Dialog_Impl {
        fn SetFileTypes(&self, n: u32, specs: *const COMDLG_FILTERSPEC) -> Result<()> {
            trace("SetFileTypes");
            if specs.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: caller passed `n` `COMDLG_FILTERSPEC` entries at non-null `specs`.
            let specs = unsafe { std::slice::from_raw_parts(specs, n as usize) };
            self.st.borrow_mut().filters = specs
                .iter()
                .map(|s| Filter {
                    name: wstr(&s.pszName),
                    spec: wstr(&s.pszSpec),
                })
                .collect();
            // SAFETY: `self.real` is a valid `IFileDialog` and `specs` is valid for the call.
            unsafe { self.real.SetFileTypes(specs) }
        }

        fn SetFileTypeIndex(&self, i: u32) -> Result<()> {
            trace("SetFileTypeIndex");
            self.st.borrow_mut().type_index = i;
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetFileTypeIndex(i) }
        }

        fn GetFileTypeIndex(&self) -> Result<u32> {
            trace("GetFileTypeIndex");
            if self.st.borrow().result.is_some() {
                return Ok(self.st.borrow().type_index);
            }
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetFileTypeIndex() }
        }

        fn Advise(&self, sink: Ref<IFileDialogEvents>) -> Result<u32> {
            trace("Advise");
            let s = sink.ok()?;
            let me = self
                .to_interface::<IFileOpenDialog>()
                .cast::<IFileDialog>()?;
            let me_custom = self.to_interface::<IFileDialogCustomize>();
            let relay: IFileDialogEvents = Relay {
                app: s.clone(),
                me: me.as_raw(),
                me_custom: me_custom.as_raw(),
            }
            .into();
            // SAFETY: `self.real` is a valid `IFileDialog` and `relay` is a valid sink.
            let cookie = unsafe { self.real.Advise(&relay) }?;
            self.st.borrow_mut().sinks.push((cookie, s.clone()));
            Ok(cookie)
        }

        fn Unadvise(&self, cookie: u32) -> Result<()> {
            trace("Unadvise");
            self.st.borrow_mut().sinks.retain(|(c, _)| *c != cookie);
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.Unadvise(cookie) }
        }

        fn SetOptions(&self, fos: FILEOPENDIALOGOPTIONS) -> Result<()> {
            trace("SetOptions");
            self.st.borrow_mut().options = fos;
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetOptions(fos) }
        }

        fn GetOptions(&self) -> Result<FILEOPENDIALOGOPTIONS> {
            trace("GetOptions");
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetOptions() }
        }

        fn SetDefaultFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetDefaultFolder");
            let i = psi.ok()?;
            self.st.borrow_mut().default_folder = item_path(i);
            // SAFETY: `self.real` and `i` are valid COM interfaces.
            unsafe { self.real.SetDefaultFolder(i) }
        }

        fn SetFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetFolder");
            let i = psi.ok()?;
            self.st.borrow_mut().folder = item_path(i);
            // SAFETY: `self.real` and `i` are valid COM interfaces.
            unsafe { self.real.SetFolder(i) }
        }

        fn GetFolder(&self) -> Result<IShellItem> {
            trace("GetFolder");
            if let Some(first) = self
                .st
                .borrow()
                .result
                .as_ref()
                .and_then(|r| r.first().cloned())
                && let Some(dir) = std::path::Path::new(&first).parent()
            {
                return item_for(&dir.to_string_lossy());
            }
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetFolder() }
        }

        fn GetCurrentSelection(&self) -> Result<IShellItem> {
            trace("GetCurrentSelection");
            if let Some(p) = self.st.borrow().probe.clone() {
                return item_for(&p);
            }
            if let Some(first) = self
                .st
                .borrow()
                .result
                .as_ref()
                .and_then(|r| r.first().cloned())
            {
                return item_for(&first);
            }
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetCurrentSelection() }
        }

        fn SetFileName(&self, name: &PCWSTR) -> Result<()> {
            trace("SetFileName");
            self.st.borrow_mut().file_name = wstr(name);
            // SAFETY: `self.real` is a valid `IFileDialog` and `name` is caller's `PCWSTR`.
            unsafe { self.real.SetFileName(*name) }
        }

        fn GetFileName(&self) -> Result<PWSTR> {
            trace("GetFileName");
            if self.st.borrow().probe.is_some() || self.st.borrow().result.is_some() {
                return co_string(&self.st.borrow().file_name);
            }
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetFileName() }
        }

        fn SetTitle(&self, title: &PCWSTR) -> Result<()> {
            trace("SetTitle");
            self.st.borrow_mut().title = wstr(title);
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetTitle(*title) }
        }

        fn SetOkButtonLabel(&self, text: &PCWSTR) -> Result<()> {
            trace("SetOkButtonLabel");
            self.st.borrow_mut().ok_label = wstr(text);
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetOkButtonLabel(*text) }
        }

        fn SetFileNameLabel(&self, label: &PCWSTR) -> Result<()> {
            trace("SetFileNameLabel");
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetFileNameLabel(*label) }
        }

        fn GetResult(&self) -> Result<IShellItem> {
            trace("GetResult");
            if let Some(first) = self
                .st
                .borrow()
                .result
                .as_ref()
                .and_then(|r| r.first().cloned())
            {
                let r = item_for(&first);
                let fs = r
                    .as_ref()
                    .ok()
                    // SAFETY: querying `SFGAO_FILESYSTEM` on a valid `IShellItem`.
                    .and_then(|i| unsafe { i.GetAttributes(SFGAO_FILESYSTEM) }.ok())
                    .is_some_and(|a| a.0 & SFGAO_FILESYSTEM.0 != 0);
                crate::log(&format!(
                    "GetResult -> {}, file system item: {fs}",
                    if r.is_ok() { "ok" } else { "FAILED" }
                ));
                return r;
            }
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.GetResult() }
        }

        fn AddPlace(&self, psi: Ref<IShellItem>, fdap: FDAP) -> Result<()> {
            trace("AddPlace");
            let item = psi.ok()?;
            // SAFETY: `self.real` and `item` are valid COM interfaces.
            unsafe { self.real.AddPlace(item, fdap) }
        }

        fn SetDefaultExtension(&self, ext: &PCWSTR) -> Result<()> {
            trace("SetDefaultExtension");
            self.st.borrow_mut().default_ext = wstr(ext);
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetDefaultExtension(*ext) }
        }

        fn Close(&self, hr: HRESULT) -> Result<()> {
            trace("Close");
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.Close(hr) }
        }

        fn SetClientGuid(&self, guid: *const GUID) -> Result<()> {
            trace("SetClientGuid");
            if guid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: `guid` was checked non-null and points to a `GUID`.
            let guid = unsafe { &*guid };
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.SetClientGuid(guid) }
        }

        fn ClearClientData(&self) -> Result<()> {
            trace("ClearClientData");
            // SAFETY: `self.real` is a valid `IFileDialog`.
            unsafe { self.real.ClearClientData() }
        }

        fn SetFilter(&self, filter: Ref<IShellItemFilter>) -> Result<()> {
            trace("SetFilter");
            let f = filter.ok()?;
            // SAFETY: `self.real` and `f` are valid COM interfaces.
            unsafe { self.real.SetFilter(f) }
        }
    }

    impl IFileOpenDialog_Impl for Dialog_Impl {
        fn GetResults(&self) -> Result<IShellItemArray> {
            trace("GetResults");
            if let Some(r) = self.st.borrow().result.as_ref() {
                return items_for(r);
            }
            let open = self.real.cast::<IFileOpenDialog>()?;
            // SAFETY: `open` is a valid `IFileOpenDialog`.
            unsafe { open.GetResults() }
        }

        fn GetSelectedItems(&self) -> Result<IShellItemArray> {
            trace("GetSelectedItems");
            if let Some(r) = self.st.borrow().result.as_ref() {
                return items_for(r);
            }
            let open = self.real.cast::<IFileOpenDialog>()?;
            // SAFETY: `open` is a valid `IFileOpenDialog`.
            unsafe { open.GetSelectedItems() }
        }
    }

    impl IFileSaveDialog_Impl for Dialog_Impl {
        fn SetSaveAsItem(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetSaveAsItem");
            let i = psi.ok()?;
            if let Some(p) = item_path(i) {
                let path = std::path::Path::new(&p);
                let mut st = self.st.borrow_mut();
                st.folder = path.parent().map(|d| d.to_string_lossy().into_owned());
                st.file_name = path
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
            }
            let save = self.real.cast::<IFileSaveDialog>()?;
            // SAFETY: `save` and `i` are valid COM interfaces.
            unsafe { save.SetSaveAsItem(i) }
        }

        fn SetProperties(&self, store: Ref<IPropertyStore>) -> Result<()> {
            trace("SetProperties");
            let s = store.ok()?;
            self.st.borrow_mut().properties = Some(s.clone());
            let save = self.real.cast::<IFileSaveDialog>()?;
            // SAFETY: `save` and `s` are valid COM interfaces.
            unsafe { save.SetProperties(s) }
        }

        fn SetCollectedProperties(
            &self,
            list: Ref<IPropertyDescriptionList>,
            append_default: WBOOL,
        ) -> Result<()> {
            trace("SetCollectedProperties");
            let save = self.real.cast::<IFileSaveDialog>()?;
            let list = list.ok()?;
            // SAFETY: `save` and `list` are valid COM interfaces.
            unsafe { save.SetCollectedProperties(list, append_default.as_bool()) }
        }

        fn GetProperties(&self) -> Result<IPropertyStore> {
            trace("GetProperties");
            if self.st.borrow().result.is_some() {
                if let Some(s) = self.st.borrow().properties.clone() {
                    return Ok(s);
                }
                let mut p: *mut c_void = std::ptr::null_mut();
                // SAFETY: `PSCreateMemoryPropertyStore` initializes `p` on `S_OK`.
                unsafe { PSCreateMemoryPropertyStore(&IPropertyStore::IID, &raw mut p) }?;
                // SAFETY: `p` is a valid `IPropertyStore` COM pointer.
                return Ok(unsafe { IPropertyStore::from_raw(p) });
            }
            let save = self.real.cast::<IFileSaveDialog>()?;
            // SAFETY: `save` is a valid `IFileSaveDialog`.
            unsafe { save.GetProperties() }
        }

        fn ApplyProperties(
            &self,
            psi: Ref<IShellItem>,
            store: Ref<IPropertyStore>,
            hwnd: HWND,
            sink: Ref<IFileOperationProgressSink>,
        ) -> Result<()> {
            trace("ApplyProperties");
            let save = self.real.cast::<IFileSaveDialog>()?;
            let item = psi.ok()?;
            let store = store.ok()?;
            // SAFETY: `save`, `item`, `store`, and optional `sink` are valid COM interfaces.
            unsafe { save.ApplyProperties(item, store, hwnd, sink.as_ref()) }
        }
    }

    #[implement(IFileDialogEvents, IFileDialogControlEvents)]
    struct Relay {
        app: IFileDialogEvents,
        me: *mut c_void,
        me_custom: *mut c_void,
    }

    fn pass(hr: HRESULT) -> Result<()> {
        if hr == S_OK {
            Ok(())
        } else {
            Err(windows::core::Error::from_hresult(hr))
        }
    }

    impl IFileDialogEvents_Impl for Relay_Impl {
        fn OnFileOk(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: forwarding to `self.app`'s `OnFileOk` with our outer `me` pointer.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFileOk)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnFolderChanging(&self, _: Ref<IFileDialog>, folder: Ref<IShellItem>) -> Result<()> {
            let f = folder
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            // SAFETY: forwarding to `self.app`'s `OnFolderChanging`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFolderChanging)(
                    Interface::as_raw(&self.app),
                    self.me,
                    f,
                )
            })
        }

        fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: forwarding to `self.app`'s `OnFolderChange`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFolderChange)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: forwarding to `self.app`'s `OnSelectionChange`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnSelectionChange)(
                    Interface::as_raw(&self.app),
                    self.me,
                )
            })
        }

        fn OnShareViolation(
            &self,
            _: Ref<IFileDialog>,
            item: Ref<IShellItem>,
        ) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
            let i = item
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            let mut r = FDE_SHAREVIOLATION_RESPONSE::default();
            // SAFETY: forwarding to `self.app`'s `OnShareViolation`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnShareViolation)(
                    Interface::as_raw(&self.app),
                    self.me,
                    i,
                    &raw mut r,
                )
            })
            .map(|()| r)
        }

        fn OnTypeChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: forwarding to `self.app`'s `OnTypeChange`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnTypeChange)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnOverwrite(
            &self,
            _: Ref<IFileDialog>,
            item: Ref<IShellItem>,
        ) -> Result<FDE_OVERWRITE_RESPONSE> {
            let i = item
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            let mut r = FDE_OVERWRITE_RESPONSE::default();
            // SAFETY: forwarding to `self.app`'s `OnOverwrite`.
            pass(unsafe {
                (Interface::vtable(&self.app).OnOverwrite)(
                    Interface::as_raw(&self.app),
                    self.me,
                    i,
                    &raw mut r,
                )
            })
            .map(|()| r)
        }
    }

    impl IFileDialogControlEvents_Impl for Relay_Impl {
        fn OnItemSelected(&self, _: Ref<IFileDialogCustomize>, id: u32, item: u32) -> Result<()> {
            let c: IFileDialogControlEvents = self.app.cast().map_err(|_err| {
                windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL)
            })?;
            // SAFETY: forwarding to `c`'s `OnItemSelected`.
            pass(unsafe {
                (Interface::vtable(&c).OnItemSelected)(
                    Interface::as_raw(&c),
                    self.me_custom,
                    id,
                    item,
                )
            })
        }

        fn OnButtonClicked(&self, _: Ref<IFileDialogCustomize>, id: u32) -> Result<()> {
            let c: IFileDialogControlEvents = self.app.cast().map_err(|_err| {
                windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL)
            })?;
            // SAFETY: forwarding to `c`'s `OnButtonClicked`.
            pass(unsafe {
                (Interface::vtable(&c).OnButtonClicked)(Interface::as_raw(&c), self.me_custom, id)
            })
        }

        fn OnCheckButtonToggled(
            &self,
            _: Ref<IFileDialogCustomize>,
            id: u32,
            checked: WBOOL,
        ) -> Result<()> {
            let c: IFileDialogControlEvents = self.app.cast().map_err(|_err| {
                windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL)
            })?;
            // SAFETY: forwarding to `c`'s `OnCheckButtonToggled`.
            pass(unsafe {
                (Interface::vtable(&c).OnCheckButtonToggled)(
                    Interface::as_raw(&c),
                    self.me_custom,
                    id,
                    checked,
                )
            })
        }

        fn OnControlActivating(&self, _: Ref<IFileDialogCustomize>, id: u32) -> Result<()> {
            let c: IFileDialogControlEvents = self.app.cast().map_err(|_err| {
                windows::core::Error::from(windows::Win32::Foundation::E_NOTIMPL)
            })?;
            // SAFETY: forwarding to `c`'s `OnControlActivating`.
            pass(unsafe {
                (Interface::vtable(&c).OnControlActivating)(
                    Interface::as_raw(&c),
                    self.me_custom,
                    id,
                )
            })
        }
    }

    macro_rules! custom {
        ($self:ident, $mark:expr, $call:expr) => {{
            if $mark {
                $self.st.borrow_mut().customized = true;
            }
            let c: IFileDialogCustomize = $self.real.cast()?;
            // SAFETY: `c` is `self.real`'s `IFileDialogCustomize` interface and caller's args are valid.
            unsafe { $call(c) }
        }};
    }

    impl IFileDialogCustomize_Impl for Dialog_Impl {
        fn EnableOpenDropDown(&self, id: u32) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c
                .EnableOpenDropDown(id))
        }
        fn AddMenu(&self, id: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c.AddMenu(id, *label))
        }
        fn AddPushButton(&self, id: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c
                .AddPushButton(id, *label))
        }
        fn AddComboBox(&self, id: u32) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c.AddComboBox(id))
        }
        fn AddRadioButtonList(&self, id: u32) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c
                .AddRadioButtonList(id))
        }
        fn AddCheckButton(&self, id: u32, label: &PCWSTR, checked: WBOOL) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c.AddCheckButton(
                id,
                *label,
                checked.as_bool()
            ))
        }
        fn AddEditBox(&self, id: u32, text: &PCWSTR) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c
                .AddEditBox(id, *text))
        }
        fn AddSeparator(&self, id: u32) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c.AddSeparator(id))
        }
        fn AddText(&self, id: u32, text: &PCWSTR) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c.AddText(id, *text))
        }
        fn SetControlLabel(&self, id: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetControlLabel(id, *label))
        }
        fn GetControlState(&self, id: u32) -> Result<CDCONTROLSTATEF> {
            custom!(self, false, |c: IFileDialogCustomize| c.GetControlState(id))
        }
        fn SetControlState(&self, id: u32, state: CDCONTROLSTATEF) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetControlState(id, state))
        }
        fn GetEditBoxText(&self, id: u32) -> Result<*mut u16> {
            custom!(self, false, |c: IFileDialogCustomize| c.GetEditBoxText(id))
        }
        fn SetEditBoxText(&self, id: u32, text: &PCWSTR) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetEditBoxText(id, *text))
        }
        fn GetCheckButtonState(&self, id: u32) -> Result<WBOOL> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .GetCheckButtonState(id))
        }
        fn SetCheckButtonState(&self, id: u32, checked: WBOOL) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetCheckButtonState(id, checked.as_bool()))
        }
        fn AddControlItem(&self, id: u32, item: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .AddControlItem(id, item, *label))
        }
        fn RemoveControlItem(&self, id: u32, item: u32) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .RemoveControlItem(id, item))
        }
        fn RemoveAllControlItems(&self, id: u32) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .RemoveAllControlItems(id))
        }
        fn GetControlItemState(&self, id: u32, item: u32) -> Result<CDCONTROLSTATEF> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .GetControlItemState(id, item))
        }
        fn SetControlItemState(&self, id: u32, item: u32, state: CDCONTROLSTATEF) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetControlItemState(id, item, state))
        }
        fn GetSelectedControlItem(&self, id: u32) -> Result<u32> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .GetSelectedControlItem(id))
        }
        fn SetSelectedControlItem(&self, id: u32, item: u32) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetSelectedControlItem(id, item))
        }
        fn StartVisualGroup(&self, id: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, true, |c: IFileDialogCustomize| c
                .StartVisualGroup(id, *label))
        }
        fn EndVisualGroup(&self) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c.EndVisualGroup())
        }
        fn MakeProminent(&self, id: u32) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c.MakeProminent(id))
        }
        fn SetControlItemText(&self, id: u32, item: u32, label: &PCWSTR) -> Result<()> {
            custom!(self, false, |c: IFileDialogCustomize| c
                .SetControlItemText(id, item, *label))
        }
    }

    const UNTOUCHED: [&str; 2] = ["PickerHost.exe", "SLDWORKS.exe"];
    const HOOKED_BY: [PCWSTR; 2] = [w!("SecurityEv_x64.dll"), w!("SecurityEv.dll")];

    fn hooked_by() -> Option<String> {
        HOOKED_BY
            .iter()
            // SAFETY: querying whether a known hook DLL is already loaded in this process.
            .find(|m| unsafe { GetModuleHandleW(**m) }.is_ok())
            .map(wstr)
    }

    #[implement(IClassFactory)]
    struct Factory {
        save: bool,
    }

    impl IClassFactory_Impl for Factory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            object: *mut *mut c_void,
        ) -> Result<()> {
            if object.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: `object` was checked non-null.
            unsafe { *object = std::ptr::null_mut() };
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let exe = exe_name();
            let listed = || {
                crate::proto::windows_apps_path()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|t| crate::proto::windows_app_listed(&t, &exe))
            };
            if let Some(app) = UNTOUCHED
                .iter()
                .copied()
                .find(|a| exe.eq_ignore_ascii_case(a))
                .or_else(|| listed().then_some("listed by the user"))
            {
                crate::log(&format!("create: {app}, Windows' dialog"));
                let real = real_dialog(if self.save {
                    &FileSaveDialog
                } else {
                    &FileOpenDialog
                })?;
                // SAFETY: querying `real` for `iid` into `object`.
                return unsafe { real.query(iid, object) }.ok();
            }
            let unk = make(self.save)?;
            // SAFETY: querying `unk` for `iid` into `object`.
            unsafe { unk.query(iid, object) }.ok()
        }

        fn LockServer(&self, _lock: WBOOL) -> Result<()> {
            Ok(())
        }
    }

    /// COM entry point for `FileOpenDialog` and `FileSaveDialog`.
    ///
    /// # Safety
    /// Called by COM with valid pointers `clsid`, `iid`, and `out`.
    #[unsafe(no_mangle)]
    unsafe extern "system" fn DllGetClassObject(
        clsid: *const GUID,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if clsid.is_null() || iid.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `out` was checked non-null.
        unsafe { *out = std::ptr::null_mut() };
        // SAFETY: `clsid` was checked non-null.
        let save = match unsafe { *clsid } {
            c if c == FileOpenDialog => false,
            c if c == FileSaveDialog => true,
            _ => return CLASS_E_CLASSNOTAVAILABLE,
        };
        if let Some(m) = hooked_by() {
            crate::log(&format!("create: {m} is loaded, Windows' dialog class"));
            return match comdlg32_class_object() {
                // SAFETY: forwarding `DllGetClassObject` to `comdlg32.dll`.
                Ok(f) => unsafe { f(clsid, iid, out) },
                Err(e) => e.code(),
            };
        }
        let f: IClassFactory = Factory { save }.into();
        // SAFETY: querying `f` for `iid` into `out`.
        unsafe { f.query(iid, out) }
    }

    /// Reports that the DLL stays loaded while COM objects may still be live.
    #[unsafe(no_mangle)]
    extern "system" fn DllCanUnloadNow() -> HRESULT {
        S_FALSE
    }

    #[cfg(test)]
    #[expect(
        clippy::unwrap_used,
        reason = "COM unit tests assert dialog invariants directly"
    )]
    pub(super) mod tests {
        use super::*;
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        use windows::Win32::UI::Shell::FOS_NOCHANGEDIR;

        std::thread_local! {
            pub(super) static CANNED: RefCell<Option<crate::proto::Response>> = const { RefCell::new(None) };
        }

        #[test]
        fn a_dialog_is_no_winrt_or_agile_object_as_windows_own_is_not() {
            const NO: [GUID; 3] = [
                windows::core::IInspectable::IID,
                GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90),
                GUID::from_u128(0x00000003_0000_0000_c000_000000000046),
            ];
            // SAFETY: initializing COM on the test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            for save in [false, true] {
                let unk = make(save).unwrap();
                let froms: [IUnknown; 4] = [
                    unk.clone(),
                    unk.cast::<IFileDialog>().unwrap().cast().unwrap(),
                    unk.cast::<IFileDialogCustomize>().unwrap().into(),
                    unk.cast::<IOleWindow>().unwrap().into(),
                ];
                for from in &froms {
                    for iid in NO {
                        let mut p = std::ptr::null_mut();
                        // SAFETY: querying `from` for unsupported `iid`.
                        let hr = unsafe { from.query(&raw const iid, &raw mut p) };
                        assert_eq!(hr, E_NOINTERFACE);
                        assert!(p.is_null());
                    }
                }
                let custom: IFileDialogCustomize = unk.cast().unwrap();
                assert_eq!(custom.cast::<IUnknown>().unwrap(), unk);
                let dialog: IFileDialog = custom.cast().unwrap();
                // SAFETY: calling `SetTitle` on our `IFileDialog`.
                unsafe { dialog.SetTitle(w!("arke-dialog test")) }.unwrap();
                // SAFETY: calling `SetOptions` on our `IFileDialog`.
                unsafe { dialog.SetOptions(FOS_NOCHANGEDIR) }.unwrap();
                // SAFETY: calling `GetOptions` on our `IFileDialog`.
                let opts = unsafe { dialog.GetOptions() }.unwrap();
                assert!(opts.contains(FOS_NOCHANGEDIR));
                assert!(dialog.cast::<IFileSaveDialog>().is_ok());
            }
        }

        #[test]
        fn request_extracts_folder_from_absolute_file_name() {
            // SAFETY: initializing COM on the test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let d = Dialog::new(true).unwrap();
            let full_file = std::path::PathBuf::from(r"C:\Projects\AE\project.aep");
            d.st.borrow_mut().file_name = full_file.to_string_lossy().into_owned();
            let req = d.request(HWND::default());
            assert_eq!(req.folder, Some(r"C:\Projects\AE".to_owned()));
            assert_eq!(req.file_name, "project.aep");
        }
    }
}
