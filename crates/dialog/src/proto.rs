//! Wire protocol between `arke_dialog.dll` and `arke.exe --pick <pipe>`:
//! a little-endian `u32` byte length, followed by that many bytes of UTF-8 JSON.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

/// What kind of Common Item Dialog the calling app asked for.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Pick one or more existing files (or folders when `folder_label` is non-empty).
    #[default]
    Open,
    /// Pick a destination path for saving a file.
    Save,
    /// Pick a folder (`FOS_PICKFOLDERS`).
    Folder,
}

/// One entry of the "file type" filter list (e.g. `"Text files"` and `"*.txt;*.md"`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    /// Human-readable filter label.
    pub name: String,
    /// Semicolon-separated glob patterns.
    pub spec: String,
}

/// Request sent from `arke_dialog.dll` (inside the calling app) to `arke.exe`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Request {
    /// Open, Save, or Folder.
    pub mode: Mode,
    /// Several files may be picked (`FOS_ALLOWMULTISELECT`, Open only).
    pub multi: bool,
    /// Dialog window title.
    pub title: String,
    /// Custom OK button label, if the app set one.
    pub ok_label: String,
    /// Folder to start in (the app's choice, else its default).
    pub folder: Option<String>,
    /// Initial file name in the name box.
    pub file_name: String,
    /// File type filters.
    pub filters: Vec<Filter>,
    /// 1-based selected filter index, matching the COM API.
    pub filter_index: u32,
    /// Without the dot (e.g. `"txt"`); appended on Save when the name has no extension.
    pub default_ext: String,
    /// Whether Save should ask before overwriting an existing file (`FOS_OVERWRITEPROMPT`).
    pub overwrite_prompt: bool,
    /// The calling app's owner `HWND` (so the picker stays above it).
    pub owner: isize,
    /// The calling app's executable name, for the window title / per-app fallback.
    pub app: String,
    /// Open only: when non-empty, the app also accepts a folder as the answer and uses this
    /// label on the OK button while a folder is selected (e.g. JetBrains `"Select Folder"`).
    #[serde(default)]
    pub folder_label: String,
}

/// Whether an app that showed an Open dialog also takes a folder from it, from what its OK
/// button says for each kind of selection.
///
/// Windows' Open dialog normally navigates into a folder on OK, but some runtimes (such as
/// JetBrains IDEs) dynamically rename the OK button to `"Select Folder"` when a folder is
/// selected.
pub fn folder_label_from(for_folder: &str, for_file: &str) -> String {
    let (folder, file) = (for_folder.trim(), for_file.trim());
    if folder.is_empty() || folder == file {
        String::new()
    } else {
        folder.to_owned()
    }
}

/// Reply sent from `arke.exe` back to `arke_dialog.dll`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Response {
    /// `true` when the user confirmed a choice; `false` on cancel.
    pub ok: bool,
    /// Chosen full paths.
    pub paths: Vec<String>,
    /// 1-based active filter index.
    pub filter_index: u32,
    /// `true` when the user chose "Use Windows' dialog for this app"; the DLL falls back to the
    /// native Windows dialog immediately.
    #[serde(default)]
    pub windows: bool,
}

/// File name storing per-app overrides (apps that should keep Windows' native dialog).
pub const WINDOWS_APPS_FILE: &str = "dialog-windows-apps.txt";

/// Path to [`WINDOWS_APPS_FILE`] under `%LOCALAPPDATA%\Arke` (or `ARKE_CONFIG_DIR` in tests).
pub fn windows_apps_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("ARKE_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir).join(WINDOWS_APPS_FILE));
    }
    std::env::var_os("LOCALAPPDATA").map(|base| {
        std::path::PathBuf::from(base)
            .join("Arke")
            .join(WINDOWS_APPS_FILE)
    })
}

/// Returns whether `text` lists `exe` (case-insensitive; blank lines and `#` comments ignored).
pub fn windows_app_listed(text: &str, exe: &str) -> bool {
    let exe = exe.trim();
    !exe.is_empty()
        && text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .any(|l| l.eq_ignore_ascii_case(exe))
}

/// Formats [`WINDOWS_APPS_FILE`] contents for `apps`.
pub fn windows_apps_text(apps: &[String]) -> String {
    let mut out =
        String::from("# Programs whose Open / Save dialogs stay Windows' own. Written by Arke.\n");
    for a in apps {
        out.push_str(a.trim());
        out.push('\n');
    }
    out
}

/// Writes a length-prefixed JSON message to `w`.
pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    let len = u32::try_from(body.len())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// Reads a length-prefixed JSON message from `r`.
pub fn read_msg<T: for<'a> Deserialize<'a>>(r: &mut impl Read) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 16 << 20 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Returns whether `name` matches any semicolon-separated glob pattern in `spec`.
pub fn matches(spec: &str, name: &str) -> bool {
    let name = name.to_lowercase();
    spec.split(';')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .any(|p| glob(&p, &name))
}

fn glob(p: &str, s: &str) -> bool {
    if p == "*" || p == "*.*" {
        return true;
    }
    let (p, s): (Vec<char>, Vec<char>) = (p.chars().collect(), s.chars().collect());
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Returns the first concrete extension in `spec` (e.g. `"*.txt;*.md"` -> `Some("txt")`).
pub fn first_ext(spec: &str) -> Option<String> {
    spec.split(';').map(str::trim).find_map(|p| {
        p.strip_prefix("*.")
            .filter(|e| !e.is_empty() && !e.contains(['*', '?']))
            .map(str::to_owned)
    })
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "tests unwrap protocol fixtures directly"
)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_dialog_list_names_programs_in_any_case() {
        let text = windows_apps_text(&["MyApp.exe".into(), "other.exe".into()]);
        assert!(windows_app_listed(&text, "myapp.exe"));
        assert!(windows_app_listed(&text, "OTHER.EXE"));
        assert!(!windows_app_listed(&text, "notepad.exe"));
        assert!(!windows_app_listed(&text, ""));
        assert!(!windows_app_listed("# myapp.exe\n", "myapp.exe"));
    }

    #[test]
    fn an_app_takes_folders_when_its_button_says_something_else_for_a_folder() {
        assert_eq!(folder_label_from("Select Folder", "Open"), "Select Folder");
        assert_eq!(folder_label_from("Choose", ""), "Choose");
        assert_eq!(folder_label_from("Open", "Open"), "");
        assert_eq!(folder_label_from("", ""), "");
        assert_eq!(folder_label_from("", "Open"), "");
        assert_eq!(folder_label_from("Import", " Import "), "");
    }

    #[test]
    fn a_request_from_an_older_dll_has_no_folder_label() {
        let mut v = serde_json::to_value(Request::default()).unwrap();
        v.as_object_mut().unwrap().remove("folder_label");
        let r: Request = serde_json::from_value(v).unwrap();
        assert_eq!(r.folder_label, "");
    }

    #[test]
    fn garbage_on_the_pipe_is_an_error_not_a_panic() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2000 {
            let n = (next() % 64) as usize;
            let mut bytes: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            if round % 3 == 0 && bytes.len() >= 4 {
                let len = (bytes.len() - 4) as u32;
                bytes[..4].copy_from_slice(&len.to_le_bytes());
            }
            let _ = read_msg::<Request>(&mut bytes.as_slice());
            let _ = read_msg::<Response>(&mut bytes.as_slice());
        }
        let mut wrong_shape = Vec::new();
        write_msg(
            &mut wrong_shape,
            &serde_json::json!({ "mode": 7, "paths": "x" }),
        )
        .unwrap();
        assert!(read_msg::<Response>(&mut wrong_shape.as_slice()).is_err());
        let huge = u32::MAX.to_le_bytes();
        assert!(read_msg::<Request>(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn round_trip() {
        let r = Request {
            mode: Mode::Save,
            title: "Save".into(),
            filters: vec![Filter {
                name: "Text".into(),
                spec: "*.txt".into(),
            }],
            filter_index: 1,
            ..Default::default()
        };
        let mut buf = Vec::new();
        write_msg(&mut buf, &r).unwrap();
        assert_eq!(read_msg::<Request>(&mut buf.as_slice()).unwrap(), r);
    }

    #[test]
    fn patterns() {
        assert!(matches("*.txt;*.md", "Notes.MD"));
        assert!(!matches("*.txt;*.md", "a.rs"));
        assert!(matches("*.*", "README"));
        assert!(matches("report-??.pdf", "report-01.pdf"));
        assert!(!matches("report-??.pdf", "report-1.pdf"));
        assert_eq!(first_ext("*.jpg;*.jpeg"), Some("jpg".into()));
        assert_eq!(first_ext("*.*"), None);
    }
}
