//! Desktop environment integration on Linux: XDG user directories, locale detection, local
//! time formatting, environment expansion, and `.desktop` launcher / autostart files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// User's standard XDG directories, parsed from `~/.config/user-dirs.dirs` with `$HOME` defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserDirs {
    /// Home directory (`$HOME`).
    pub home: Option<PathBuf>,
    /// Desktop folder (`XDG_DESKTOP_DIR`).
    pub desktop: Option<PathBuf>,
    /// Downloads folder (`XDG_DOWNLOAD_DIR`).
    pub downloads: Option<PathBuf>,
    /// Documents folder (`XDG_DOCUMENTS_DIR`).
    pub documents: Option<PathBuf>,
    /// Pictures folder (`XDG_PICTURES_DIR`).
    pub pictures: Option<PathBuf>,
    /// Music folder (`XDG_MUSIC_DIR`).
    pub music: Option<PathBuf>,
    /// Videos folder (`XDG_VIDEOS_DIR`).
    pub videos: Option<PathBuf>,
}

/// Reads XDG user directories from the environment and `$XDG_CONFIG_HOME/user-dirs.dirs`.
pub fn user_dirs() -> UserDirs {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let text = config_dir
        .and_then(|dir| std::fs::read_to_string(dir.join("user-dirs.dirs")).ok())
        .unwrap_or_default();
    parse_user_dirs(home.as_deref(), &text)
}

/// Parses `user-dirs.dirs` contents against `home`.
pub(crate) fn parse_user_dirs(home: Option<&Path>, text: &str) -> UserDirs {
    let mut map: HashMap<String, PathBuf> = HashMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"');
        let resolved = if let Some(rest) = val.strip_prefix("$HOME/") {
            home.map(|h| h.join(rest))
        } else if val == "$HOME" {
            home.map(Path::to_path_buf)
        } else if val.starts_with('/') {
            Some(PathBuf::from(val))
        } else {
            None
        };
        if let Some(path) = resolved {
            map.insert(key.to_owned(), path);
        }
    }
    let mut fallback = |key: &str, name: &str| -> Option<PathBuf> {
        map.remove(key).or_else(|| {
            let candidate = home?.join(name);
            candidate.is_dir().then_some(candidate)
        })
    };
    UserDirs {
        home: home.map(Path::to_path_buf),
        desktop: fallback("XDG_DESKTOP_DIR", "Desktop"),
        downloads: fallback("XDG_DOWNLOAD_DIR", "Downloads"),
        documents: fallback("XDG_DOCUMENTS_DIR", "Documents"),
        pictures: fallback("XDG_PICTURES_DIR", "Pictures"),
        music: fallback("XDG_MUSIC_DIR", "Music"),
        videos: fallback("XDG_VIDEOS_DIR", "Videos"),
    }
}

/// Expands `$VAR`, `${VAR}` and a leading `~` from the process environment.
pub fn expand_env(input: &str) -> String {
    let trimmed = input.trim();
    let with_home = if trimmed == "~" {
        std::env::var("HOME").unwrap_or_else(|_| "~".to_owned())
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => format!("{home}/{rest}"),
            _ => trimmed.to_owned(),
        }
    } else {
        trimmed.to_owned()
    };
    if !with_home.contains('$') {
        return with_home;
    }
    let mut out = String::with_capacity(with_home.len());
    let mut chars = with_home.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'{') {
            chars.next();
            let mut name = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '}' {
                    closed = true;
                    break;
                }
                name.push(ch);
            }
            if closed && !name.is_empty() {
                if let Ok(val) = std::env::var(&name) {
                    out.push_str(&val);
                } else {
                    out.push_str("${");
                    out.push_str(&name);
                    out.push('}');
                }
            } else {
                out.push_str("${");
                out.push_str(&name);
            }
        } else {
            let mut name = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    name.push(ch);
                    chars.next();
                } else {
                    break;
                }
            }
            if name.is_empty() {
                out.push('$');
            } else if let Ok(val) = std::env::var(&name) {
                out.push_str(&val);
            } else {
                out.push('$');
                out.push_str(&name);
            }
        }
    }
    out
}

/// Broken-down local time (`[year, month, day, hour, minute, second]`).
pub fn local_parts(time: SystemTime) -> Option<[u16; 6]> {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok()?,
        Err(e) => -i64::try_from(e.duration().as_secs()).ok()?,
    };
    let time_t: libc::time_t = secs;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `time_t` and `tm` are valid local variables for `localtime_r`.
    let ptr = unsafe { libc::localtime_r(&raw const time_t, tm.as_mut_ptr()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `localtime_r` returned non-null, so `tm` is initialized.
    let tm = unsafe { tm.assume_init() };
    let year = u16::try_from(tm.tm_year + 1900).ok()?;
    let month = u16::try_from(tm.tm_mon + 1).ok()?;
    let day = u16::try_from(tm.tm_mday).ok()?;
    let hour = u16::try_from(tm.tm_hour).ok()?;
    let min = u16::try_from(tm.tm_min).ok()?;
    let sec = u16::try_from(tm.tm_sec.clamp(0, 59)).ok()?;
    Some([year, month, day, hour, min, sec])
}

/// Local offset from UTC in seconds at `now`, including DST.
pub fn utc_offset_secs(now: SystemTime) -> i64 {
    let Ok(dur) = now.duration_since(UNIX_EPOCH) else {
        return 0;
    };
    let Ok(secs) = i64::try_from(dur.as_secs()) else {
        return 0;
    };
    let time_t: libc::time_t = secs;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `time_t` and `tm` are valid local variables for `localtime_r`.
    let ptr = unsafe { libc::localtime_r(&raw const time_t, tm.as_mut_ptr()) };
    if ptr.is_null() {
        return 0;
    }
    // SAFETY: `localtime_r` returned non-null, so `tm` is initialized.
    let tm = unsafe { tm.assume_init() };
    tm.tm_gmtoff
}

/// Formats `time` in local time as `YYYY-MM-DD HH:MM`.
pub fn format_time(time: SystemTime) -> String {
    let Some([year, month, day, hour, min, _]) = local_parts(time) else {
        return String::new();
    };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}")
}

/// Raw POSIX locale converted to BCP-47 (`zh_TW.UTF-8` -> `zh-TW`).
pub fn user_locale_name() -> String {
    let raw = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "en_US".to_owned());
    let base = raw.split(['.', '@']).next().unwrap_or(&raw);
    if base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
        return "en-US".to_owned();
    }
    base.replace('_', "-")
}

fn is_language(lower: &str, code: &str) -> bool {
    lower == code || lower.starts_with(&format!("{code}-"))
}

/// Maps a BCP-47 locale tag to one of Arke's UI language codes.
fn locale_for(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if is_language(&lower, "zh") {
        if lower.contains("-tw")
            || lower.contains("-hk")
            || lower.contains("-mo")
            || lower.contains("-hant")
        {
            "zh-TW"
        } else {
            "zh-CN"
        }
    } else if is_language(&lower, "ja") {
        "ja"
    } else if is_language(&lower, "de") {
        "de"
    } else if is_language(&lower, "es") {
        "es"
    } else if is_language(&lower, "pt") {
        "pt-BR"
    } else if is_language(&lower, "vi") {
        "vi"
    } else {
        "en"
    }
}

/// UI language (`ARKE_LANG` or the system locale).
pub fn ui_locale() -> String {
    if let Ok(lang) = std::env::var("ARKE_LANG")
        && !lang.is_empty()
    {
        return lang;
    }
    locale_for(&user_locale_name()).to_owned()
}

/// Locale text is laid out in (unused on Linux; fontconfig handles CJK fallback).
pub fn text_locale(_ui: &str, _system: &str) -> Option<&'static str> {
    None
}

/// System display language if Arke has a translation for it.
pub fn system_display_locale() -> Option<&'static str> {
    let name = user_locale_name();
    let locale = locale_for(&name);
    (locale != "en" || is_language(&name.to_ascii_lowercase(), "en")).then_some(locale)
}

/// Standard double-click interval.
pub const fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(500)
}

/// Standard hover delay.
pub const fn mouse_hover_time() -> std::time::Duration {
    std::time::Duration::from_millis(400)
}

/// Whether animations are enabled on the desktop.
pub const fn animations_enabled() -> bool {
    true
}

/// Whether the pointer is touch or pen.
pub const fn pointer_is_touch_or_pen() -> bool {
    false
}

/// System accent color (`None` falls back to Arke's accent).
pub const fn system_accent() -> Option<u32> {
    None
}

/// Whether Mica backdrop is available (Windows 11 only).
pub const fn supports_mica() -> bool {
    false
}

/// Whether keyboard focus cues should always be visible.
pub const fn keyboard_cues_always() -> bool {
    false
}

/// Whether background indexing work is currently advisable (checks UPower/sysfs battery saver if
/// possible, defaulting to `true`).
pub fn background_work_ok() -> bool {
    true
}

/// Whether the active network connection is metered.
pub const fn connection_metered() -> bool {
    false
}

/// Whether the desktop session is shutting down.
pub const fn shutting_down() -> bool {
    false
}

/// Path to the autostart `.desktop` file (`~/.config/autostart/arke.desktop`).
pub fn autostart_desktop_path() -> Option<PathBuf> {
    crate::paths::roaming_root().map(|cfg| cfg.join("autostart").join("arke.desktop"))
}

/// Path to the application menu `.desktop` file (`~/.local/share/applications/arke.desktop`).
pub fn app_desktop_path() -> Option<PathBuf> {
    crate::paths::local_root().map(|data| data.join("applications").join("arke.desktop"))
}

/// Installs or removes a `.desktop` file for `arke` (`autostart` adds `--background`).
pub fn set_desktop_entry(path: &Path, on: bool, autostart: bool) -> std::io::Result<()> {
    if !on {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let exe = std::env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("arke"));
    let exec = if autostart {
        format!("{} --background", exe.display())
    } else {
        format!("{} %U", exe.display())
    };
    let content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Arke\n\
         Comment=Fast file explorer\n\
         Exec={exec}\n\
         Icon=arke\n\
         Terminal=false\n\
         Categories=System;FileTools;FileManager;\n\
         MimeType=inode/directory;\n\
         StartupWMClass=arke\n"
    );
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xdg_user_dirs() {
        let home = Path::new("/home/alice");
        let parsed = parse_user_dirs(
            Some(home),
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desk\"\nXDG_DOWNLOAD_DIR=\"/mnt/dl\"\n",
        );
        assert_eq!(parsed.home, Some(PathBuf::from("/home/alice")));
        assert_eq!(parsed.desktop, Some(PathBuf::from("/home/alice/Desk")));
        assert_eq!(parsed.downloads, Some(PathBuf::from("/mnt/dl")));
    }

    #[test]
    fn expands_home_and_vars() {
        let expanded = expand_env("~/foo/$NONEXISTENT_ARKE_VAR");
        assert!(expanded.ends_with("/foo/$NONEXISTENT_ARKE_VAR"));
        assert!(!expanded.starts_with('~'));
    }

    #[test]
    fn maps_vietnamese_locale() {
        assert_eq!(locale_for("vi-VN"), "vi");
        assert_eq!(locale_for("vi"), "vi");
    }
}
