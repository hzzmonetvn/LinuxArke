//! Clipboard integration on Linux (`wl-copy` / `wl-paste` on Wayland, `xclip` fallback on
//! X11) supporting `x-special/gnome-copied-files`, `text/uri-list`, and plain text.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::error::PlatformError;
use crate::types::ClipboardFiles;

const URI_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

static SEQ: AtomicU32 = AtomicU32::new(1);
static LAST_FILES: Mutex<Option<(u32, ClipboardFiles)>> = Mutex::new(None);

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

fn path_to_file_uri(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let encoded = utf8_percent_encode(&raw, URI_ENCODE_SET);
    format!("file://{encoded}")
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    let rest = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode_str(rest).decode_utf8_lossy();
    Some(PathBuf::from(decoded.as_ref()))
}

fn run_copy(mime: &str, bytes: &[u8]) -> Result<(), PlatformError> {
    let mut cmd = if is_wayland() {
        let mut c = Command::new("wl-copy");
        c.args(["--type", mime]);
        c
    } else {
        let mut c = Command::new("xclip");
        c.args(["-selection", "clipboard", "-t", mime, "-i"]);
        c
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(PlatformError::Io)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes).map_err(PlatformError::Io)?;
    }
    if is_wayland() {
        // `wl-copy` forks to serve the Wayland clipboard until replaced; wait briefly only for
        // the foreground helper to exit.
        let _ = child.wait();
    } else {
        let _ = child.wait();
    }
    Ok(())
}

fn run_paste(mime: Option<&str>) -> Option<String> {
    let mut cmd = if is_wayland() {
        let mut c = Command::new("wl-paste");
        c.arg("--no-newline");
        if let Some(m) = mime {
            c.args(["--type", m]);
        }
        c
    } else {
        let mut c = Command::new("xclip");
        c.args(["-selection", "clipboard", "-o"]);
        if let Some(m) = mime {
            c.args(["-t", m]);
        }
        c
    };
    let out = cmd.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn list_types() -> Vec<String> {
    let out = if is_wayland() {
        Command::new("wl-paste").arg("--list-types").output().ok()
    } else {
        Command::new("xclip")
            .args(["-selection", "clipboard", "-o", "-t", "TARGETS"])
            .output()
            .ok()
    };
    let Some(out) = out.filter(|o| o.status.success()) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Puts plain text onto the clipboard.
pub fn set_clipboard_text(text: &str) -> Result<(), PlatformError> {
    *LAST_FILES.lock() = None;
    SEQ.fetch_add(1, Ordering::Relaxed);
    run_copy("text/plain;charset=utf-8", text.as_bytes())
}

/// Puts files (copy or cut) onto the clipboard in GNOME/Freedesktop `x-special/gnome-copied-files`
/// format and returns the resulting clipboard sequence number.
pub fn set_clipboard_files(files: &ClipboardFiles) -> Result<u32, PlatformError> {
    let mut body = String::from(if files.cut { "cut" } else { "copy" });
    for path in &files.paths {
        body.push('\n');
        body.push_str(&path_to_file_uri(path));
    }
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    *LAST_FILES.lock() = Some((seq, files.clone()));
    // Best effort on external clipboard tool: internal copy/paste still works even without wl-copy.
    if let Err(err) = run_copy("x-special/gnome-copied-files", body.as_bytes()) {
        log::debug!("clipboard helper failed for file list: {err}");
    }
    Ok(seq)
}

/// Reads files from the clipboard (`x-special/gnome-copied-files` or `text/uri-list`).
pub fn clipboard_files() -> Result<Option<(ClipboardFiles, u32)>, PlatformError> {
    if let Some(gnome) = run_paste(Some("x-special/gnome-copied-files")) {
        let mut lines = gnome.lines();
        if let Some(mode) = lines.next() {
            let cut = mode.trim().eq_ignore_ascii_case("cut");
            let paths: Vec<PathBuf> = lines.filter_map(file_uri_to_path).collect();
            if !paths.is_empty() {
                let seq = SEQ.load(Ordering::Relaxed);
                return Ok(Some((ClipboardFiles { paths, cut }, seq)));
            }
        }
    }
    if let Some(uris) = run_paste(Some("text/uri-list")) {
        let paths: Vec<PathBuf> = uris
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(file_uri_to_path)
            .collect();
        if !paths.is_empty() {
            let seq = SEQ.load(Ordering::Relaxed);
            return Ok(Some((ClipboardFiles { paths, cut: false }, seq)));
        }
    }
    let guard = LAST_FILES.lock();
    Ok(guard.as_ref().map(|(seq, files)| (files.clone(), *seq)))
}

/// Clears the clipboard after a cut+paste if no newer copy happened since `seq`.
pub fn clear_clipboard_if(seq: u32) {
    let mut guard = LAST_FILES.lock();
    let matches = guard.as_ref().is_some_and(|(s, _)| *s == seq);
    if matches {
        *guard = None;
        drop(guard);
        SEQ.fetch_add(1, Ordering::Relaxed);
        if is_wayland() {
            let _ = Command::new("wl-copy").arg("--clear").output();
        }
    }
}

/// Current clipboard sequence number.
pub fn clipboard_seq() -> u32 {
    SEQ.load(Ordering::Relaxed)
}

/// Whether the clipboard currently holds file URIs.
pub fn clipboard_has_files() -> bool {
    if LAST_FILES.lock().is_some() {
        return true;
    }
    list_types()
        .iter()
        .any(|t| t == "x-special/gnome-copied-files" || t == "text/uri-list")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_file_uris() {
        let p = PathBuf::from("/tmp/hello world/test#1.txt");
        let uri = path_to_file_uri(&p);
        assert_eq!(file_uri_to_path(&uri), Some(p));
    }
}
