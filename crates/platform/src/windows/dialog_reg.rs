//! Per-user (`HKCU\Software\Classes`, no admin) COM registration for `arke_dialog.dll`,
//! replacing Windows' `FileOpenDialog` and `FileSaveDialog` classes for standard 64-bit apps.
//!
//! Elevated apps ignore `HKCU` COM overrides, and 32-bit apps use `WOW6432Node`, so both keep
//! Windows' native dialog.

use std::path::{Path, PathBuf};

use arke_core::folder_handler::{CLASSES, Error, REG_SZ, RegValue, Registry};
use arke_core::wide;

use super::registry::UserRegistry;

/// File name of the Common Item Dialog COM server DLL, expected next to `arke.exe`.
pub const DLL_NAME: &str = "arke_dialog.dll";

/// CLSIDs for `FileOpenDialog` and `FileSaveDialog`.
const CLSIDS: [&str; 2] = [
    "{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}",
    "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
];

fn reg_sz(s: &str) -> RegValue {
    let mut data = Vec::with_capacity((s.len() + 1) * 2);
    for unit in wide(s) {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    RegValue { kind: REG_SZ, data }
}

fn read_sz(val: Option<RegValue>) -> Option<String> {
    let val = val?;
    if val.kind != REG_SZ || val.data.len() < 2 {
        return None;
    }
    let units: Vec<u16> = val
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16(&units[..end]).ok()
}

fn clsid_key(classes_root: &str, clsid: &str) -> String {
    format!(r"{classes_root}\CLSID\{clsid}")
}

fn server_key(classes_root: &str, clsid: &str) -> String {
    format!(r"{classes_root}\CLSID\{clsid}\InprocServer32")
}

fn registered(reg: &dyn Registry, classes_root: &str, clsid: &str) -> Option<String> {
    read_sz(
        reg.read(&server_key(classes_root, clsid), "")
            .ok()
            .flatten(),
    )
}

fn ours(path: &str) -> bool {
    path.to_lowercase().ends_with(DLL_NAME)
}

/// Returns `arke_dialog.dll` beside the current `arke.exe`, if it exists.
pub fn dll_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dll = exe.parent()?.join(DLL_NAME);
    dll.is_file().then_some(dll)
}

/// Registers `dll` as the per-user COM server for `FileOpenDialog` and `FileSaveDialog`.
pub fn enable_with(reg: &dyn Registry, dll: &str, classes_root: &str) -> Result<(), Error> {
    if !Path::new(dll).exists() {
        return Err(Error::Registry(format!("{dll} not found")));
    }
    for c in CLSIDS {
        let key = server_key(classes_root, c);
        reg.write(&key, "", &reg_sz(dll))?;
        reg.write(&key, "ThreadingModel", &reg_sz("Apartment"))?;
    }
    Ok(())
}

/// Unregisters Arke's COM server (restoring Windows' native dialog); leaves third-party
/// registrations untouched.
pub fn disable_with(reg: &dyn Registry, classes_root: &str) -> Result<(), Error> {
    for c in CLSIDS {
        if registered(reg, classes_root, c).is_some_and(|p| ours(&p)) {
            let server = server_key(classes_root, c);
            let _ = reg.delete_value(&server, "ThreadingModel");
            let _ = reg.delete_value(&server, "");
            let _ = reg.delete_key_if_empty(&server);
            let _ = reg.delete_key_if_empty(&clsid_key(classes_root, c));
        }
    }
    Ok(())
}

/// Returns `true` when both `FileOpenDialog` and `FileSaveDialog` point to `arke_dialog.dll`.
pub fn is_enabled_with(reg: &dyn Registry, classes_root: &str) -> bool {
    CLSIDS
        .iter()
        .all(|c| registered(reg, classes_root, c).is_some_and(|p| ours(&p)))
}

/// Returns `true` when either class points to `arke_dialog.dll`.
pub fn any_ours_with(reg: &dyn Registry, classes_root: &str) -> bool {
    CLSIDS
        .iter()
        .any(|c| registered(reg, classes_root, c).is_some_and(|p| ours(&p)))
}

/// Removes Arke's registration if the registered DLL no longer exists on disk.
pub fn drop_dangling_with(reg: &dyn Registry, classes_root: &str) -> bool {
    let dangling = CLSIDS.iter().any(|c| {
        registered(reg, classes_root, c).is_some_and(|p| ours(&p) && !Path::new(&p).exists())
    });
    dangling && disable_with(reg, classes_root).is_ok()
}

/// If currently enabled, updates stale/moved DLL paths to `dll`.
pub fn heal_with(reg: &dyn Registry, dll: &str, classes_root: &str) -> bool {
    let stale = CLSIDS.iter().any(|c| {
        registered(reg, classes_root, c)
            .is_some_and(|p| ours(&p) && !p.eq_ignore_ascii_case(dll) && !Path::new(&p).exists())
    });
    stale && Path::new(dll).exists() && enable_with(reg, dll, classes_root).is_ok()
}

/// Enables Arke's dialog COM server in `HKCU\Software\Classes`.
pub fn enable(dll: &str) -> Result<(), Error> {
    enable_with(&UserRegistry, dll, CLASSES)
}

/// Disables Arke's dialog COM server in `HKCU\Software\Classes`.
pub fn disable() -> Result<(), Error> {
    disable_with(&UserRegistry, CLASSES)
}

/// Whether Arke's dialog COM server is enabled in `HKCU\Software\Classes`.
pub fn is_enabled() -> bool {
    is_enabled_with(&UserRegistry, CLASSES)
}

/// Removes a dangling registration from `HKCU\Software\Classes`.
pub fn drop_dangling() -> bool {
    drop_dangling_with(&UserRegistry, CLASSES)
}

/// Repairs a stale registration in `HKCU\Software\Classes` to point at `dll`.
pub fn heal(dll: &str) -> bool {
    heal_with(&UserRegistry, dll, CLASSES)
}
