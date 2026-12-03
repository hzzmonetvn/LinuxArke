//! Launching files, terminals, programs, symlinks, `.desktop` default-app lookup, and POSIX
//! file details on Linux.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use arke_core::path::unique_name;

use crate::error::PlatformError;
use crate::types::FileDetails;

fn spawn_detached(cmd: &mut Command) -> Result<(), PlatformError> {
    cmd.env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .env_remove("ARGV0")
        .env_remove("OWD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(PlatformError::Io)
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

fn is_elf_binary(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0_u8; 4];
    file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

fn is_appimage_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("appimage"))
}

fn is_desktop_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"))
}

fn launch_desktop_file(desktop: &Path, arg: Option<&Path>) -> Result<(), PlatformError> {
    if find_in_path("gio") {
        let mut cmd = Command::new("gio");
        cmd.arg("launch").arg(desktop);
        if let Some(file) = arg {
            cmd.arg(file);
        }
        return spawn_detached(&mut cmd);
    }
    let text = std::fs::read_to_string(desktop).map_err(PlatformError::Io)?;
    let exec_line = text
        .lines()
        .find_map(|l| l.strip_prefix("Exec="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(PlatformError::Unsupported)?;
    let mut parts = exec_line
        .split_whitespace()
        .filter(|tok| !matches!(*tok, "%u" | "%U" | "%f" | "%F" | "%i" | "%c" | "%k"));
    let Some(prog) = parts.next() else {
        return Err(PlatformError::Unsupported);
    };
    let mut cmd = Command::new(prog.trim_matches('"'));
    for p in parts {
        cmd.arg(p.trim_matches('"'));
    }
    if let Some(file) = arg {
        cmd.arg(file);
    }
    spawn_detached(&mut cmd)
}

/// Opens `path` with the user's default application (`xdg-open`), or launches `.AppImage` /
/// `.desktop` / ELF executables directly.
pub fn open_path(path: &Path) -> Result<(), PlatformError> {
    if is_desktop_file(path) {
        return launch_desktop_file(path, None);
    }
    if is_executable_file(path) && (is_appimage_file(path) || is_elf_binary(path)) {
        let mut cmd = Command::new(path);
        return spawn_detached(&mut cmd);
    }
    let mut cmd = Command::new("xdg-open");
    cmd.arg(path);
    spawn_detached(&mut cmd)
}

/// Shows an "Open with" application chooser for `path` and launches `path` with the chosen app.
pub fn choose_app(path: &Path) -> Result<(), PlatformError> {
    for bin in ["kopenwithdialog", "kopenwithdialog6"] {
        if find_in_path(bin) {
            let mut cmd = Command::new(bin);
            cmd.arg(path);
            return spawn_detached(&mut cmd);
        }
    }
    let picked = if find_in_path("kdialog") {
        let start_dir = if Path::new("/usr/share/applications").is_dir() {
            "/usr/share/applications"
        } else {
            "/"
        };
        let out = Command::new("kdialog")
            .args([
                "--title",
                "Open with",
                "--getopenfilename",
                start_dir,
                "*.desktop|Applications\n*|All files",
            ])
            .output()
            .map_err(PlatformError::Io)?;
        if !out.status.success() {
            return Ok(());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    } else if find_in_path("zenity") {
        let out = Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Open with",
                "--filename=/usr/share/applications/",
            ])
            .output()
            .map_err(PlatformError::Io)?;
        if !out.status.success() {
            return Ok(());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    } else {
        return Err(PlatformError::Unsupported);
    };
    if picked.is_empty() {
        return Ok(());
    }
    let chosen = PathBuf::from(picked);
    if is_desktop_file(&chosen) {
        launch_desktop_file(&chosen, Some(path))
    } else {
        run_with_files(&chosen, &[path.to_path_buf()])
    }
}

/// Reveals `path` in the system's file manager (`dbus-send` FileManager1 or parent via `xdg-open`).
pub fn reveal_in_file_manager(path: &Path, select: bool) -> Result<(), PlatformError> {
    if select {
        let uri = format!("file://{}", path.display());
        let ok = Command::new("dbus-send")
            .args([
                "--session",
                "--dest=org.freedesktop.FileManager1",
                "--type=method_call",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{uri}"),
                "string:",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(());
        }
    }
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    open_path(dir)
}

fn find_in_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
}

/// Opens a terminal emulator in `dir`.
pub fn open_terminal(dir: &Path) -> Result<(), PlatformError> {
    let env_term = std::env::var("TERMINAL")
        .ok()
        .filter(|t| !t.trim().is_empty());
    let candidates = [
        "kitty",
        "alacritty",
        "foot",
        "wezterm",
        "ghostty",
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "xterm",
    ];
    let term = env_term
        .or_else(|| {
            candidates
                .iter()
                .find(|c| find_in_path(c))
                .map(|&s| s.to_owned())
        })
        .ok_or_else(|| {
            PlatformError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no terminal emulator found",
            ))
        })?;
    let mut cmd = Command::new(&term);
    cmd.current_dir(dir);
    spawn_detached(&mut cmd)
}

/// Runs a shell command line inside `dir`.
pub fn run_in(command_line: &str, dir: &Path) -> Result<(), PlatformError> {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command_line]).current_dir(dir);
    spawn_detached(&mut cmd)
}

/// Starts `program` directly with raw argument string.
pub fn run_program(program: &Path, args: &OsStr) -> Result<(), PlatformError> {
    let text = args.to_string_lossy();
    let mut cmd = Command::new(program);
    if !text.trim().is_empty() {
        cmd.args(text.split_whitespace());
    }
    spawn_detached(&mut cmd)
}

/// Starts `program` with `files` as arguments.
pub fn run_with_files(program: &Path, files: &[PathBuf]) -> Result<(), PlatformError> {
    let mut cmd = Command::new(program);
    cmd.args(files);
    spawn_detached(&mut cmd)
}

/// Friendly name of the default `.desktop` application for `path`, if configured.
pub fn default_app(path: &Path) -> Option<String> {
    let mime_out = Command::new("xdg-mime")
        .arg("query")
        .arg("filetype")
        .arg(path)
        .output()
        .ok()?;
    if !mime_out.status.success() {
        return None;
    }
    let mime = String::from_utf8_lossy(&mime_out.stdout).trim().to_owned();
    if mime.is_empty() {
        return None;
    }
    let def_out = Command::new("xdg-mime")
        .args(["query", "default", &mime])
        .output()
        .ok()?;
    if !def_out.status.success() {
        return None;
    }
    let desktop_id = String::from_utf8_lossy(&def_out.stdout).trim().to_owned();
    if desktop_id.is_empty() {
        return None;
    }
    read_desktop_name(&desktop_id).or_else(|| {
        desktop_id
            .strip_suffix(".desktop")
            .map(str::to_owned)
    })
}

fn read_desktop_name(desktop_id: &str) -> Option<String> {
    let mut dirs = Vec::new();
    if let Some(data) = crate::paths::local_root() {
        dirs.push(data.join("applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    for dir in dirs {
        let candidate = dir.join(desktop_id);
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            for line in text.lines() {
                if let Some(name) = line.strip_prefix("Name=") {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
        }
    }
    None
}

/// Creates symlinks in `dest` for each source in `sources`.
pub fn create_shortcuts(sources: &[PathBuf], dest: &Path) -> Result<Vec<PathBuf>, PlatformError> {
    let mut created = Vec::with_capacity(sources.len());
    for source in sources {
        let base_name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "link".to_owned());
        let name = unique_name(&base_name, |c| dest.join(c).symlink_metadata().is_ok());
        let link_path = dest.join(name);
        std::os::unix::fs::symlink(source, &link_path).map_err(PlatformError::Io)?;
        created.push(link_path);
    }
    Ok(created)
}

/// Symlink target and whether it is a directory.
pub fn shortcut_target(path: &Path) -> Option<(PathBuf, bool)> {
    let target = std::fs::read_link(path).ok()?;
    let resolved = if target.is_absolute() {
        target
    } else {
        path.parent()?.join(target)
    };
    let is_dir = std::fs::metadata(&resolved).is_ok_and(|m| m.is_dir());
    Some((resolved, is_dir))
}

/// Access time and allocated disk space (blocks * 512) for `path`.
pub fn file_details(path: &Path) -> FileDetails {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return FileDetails::default();
    };
    FileDetails {
        accessed: meta.accessed().ok(),
        size_on_disk: Some(meta.blocks().saturating_mul(512)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_appimage_and_desktop_extensions() {
        assert!(is_appimage_file(Path::new("/tmp/Arke-x86_64.AppImage")));
        assert!(is_appimage_file(Path::new("/tmp/tool.appimage")));
        assert!(!is_appimage_file(Path::new("/tmp/readme.txt")));
        assert!(is_desktop_file(Path::new("/tmp/app.desktop")));
        assert!(!is_desktop_file(Path::new("/tmp/app.sh")));
    }
}
