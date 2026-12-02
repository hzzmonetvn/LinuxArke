//! FreeDesktop.org Trash 1.0 specification (`$XDG_DATA_HOME/Trash`).

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::error::PlatformError;
use crate::linux::desktop;
use crate::linux::fileops::{copy_entry_recursive, dir_size};
use crate::types::{ItemFailure, OpOutcome, OpProgress, PutBack, RecycledItem};

const PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'%')
    .add(b'#')
    .add(b'?')
    .add(b'+')
    .add(b'[').add(b']');

/// Root Trash folder (`$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`).
pub fn trash_dir() -> Option<PathBuf> {
    crate::paths::local_root().map(|root| root.join("Trash"))
}

fn ensure_dirs(trash: &Path) -> Result<(PathBuf, PathBuf), std::io::Error> {
    let files = trash.join("files");
    let info = trash.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    Ok((files, info))
}

fn format_deletion_date(now: SystemTime) -> String {
    let Some([y, m, d, h, min, s]) = desktop::local_parts(now) else {
        return "1970-01-01T00:00:00".to_owned();
    };
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}")
}

fn parse_deletion_date(text: &str) -> Option<SystemTime> {
    let (date, time) = text.trim().split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    let days = arke_core::time::days_from_civil(year, month, day);
    let secs = days.saturating_mul(86_400)
        + i64::try_from(hour * 3600 + min * 60 + sec).ok()?;
    let offset = desktop::utc_offset_secs(SystemTime::now());
    let unix = secs - offset;
    if unix >= 0 {
        Some(UNIX_EPOCH + std::time::Duration::from_secs(unix.cast_unsigned()))
    } else {
        None
    }
}

fn encode_trash_path(path: &Path) -> String {
    utf8_percent_encode(&path.to_string_lossy(), PATH_ENCODE_SET).to_string()
}

/// Moves `path` into `trash` (`files/` + `info/*.trashinfo`) and returns its `PutBack` record.
pub(crate) fn move_to_trash_in(path: &Path, trash: &Path) -> Result<PutBack, std::io::Error> {
    let (files_dir, info_dir) = ensure_dirs(trash)?;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let orig_name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name"))?;
    let parent = abs
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no parent"))?
        .to_path_buf();

    let (stem, ext) = match orig_name.rfind('.') {
        Some(dot) if dot > 0 => (&orig_name[..dot], Some(&orig_name[dot..])),
        _ => (orig_name.as_str(), None),
    };

    let mut suffix = 0u32;
    let (dest_file, info_file) = loop {
        let candidate = if suffix == 0 {
            orig_name.clone()
        } else if let Some(ext) = ext {
            format!("{stem}.{suffix}{ext}")
        } else {
            format!("{orig_name}.{suffix}")
        };
        let info_path = info_dir.join(format!("{candidate}.trashinfo"));
        let file_path = files_dir.join(&candidate);
        if file_path.symlink_metadata().is_err()
            && let Ok(mut f) = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&info_path)
        {
            let body = format!(
                "[Trash Info]\nPath={}\nDeletionDate={}\n",
                encode_trash_path(&abs),
                format_deletion_date(SystemTime::now()),
            );
            if let Err(err) = f.write_all(body.as_bytes()) {
                let _ = fs::remove_file(&info_path);
                return Err(err);
            }
            break (file_path, info_path);
        }
        suffix = suffix.saturating_add(1);
    };

    if let Err(err) = fs::rename(&abs, &dest_file) {
        if err.raw_os_error() == Some(libc::EXDEV) {
            if let Err(copy_err) = copy_entry_recursive(&abs, &dest_file, None) {
                let _ = fs::remove_dir_all(&dest_file);
                let _ = fs::remove_file(&dest_file);
                let _ = fs::remove_file(&info_file);
                return Err(copy_err);
            }
            let meta = fs::symlink_metadata(&abs)?;
            if meta.is_dir() {
                fs::remove_dir_all(&abs)?;
            } else {
                fs::remove_file(&abs)?;
            }
        } else {
            let _ = fs::remove_file(&info_file);
            return Err(err);
        }
    }

    Ok(PutBack {
        now: info_file.to_string_lossy().into_owned(),
        parent,
        name: orig_name,
    })
}

/// Moves `path` to the user's FreeDesktop Trash.
pub fn move_to_trash(path: &Path) -> Result<PutBack, std::io::Error> {
    let trash = trash_dir().ok_or_else(|| std::io::Error::other("missing XDG_DATA_HOME"))?;
    move_to_trash_in(path, &trash)
}

fn trash_item_paths(info_path: &Path) -> Option<PathBuf> {
    let trash = info_path.parent()?.parent()?;
    let file_name = info_path.file_name()?.to_string_lossy();
    let item_name = file_name.strip_suffix(".trashinfo")?;
    Some(trash.join("files").join(item_name))
}

/// Restores a trashed item from its `.trashinfo` path (`PutBack.now`) to `dest`.
pub(crate) fn restore_entry(info_path: &Path, dest: &Path) -> Result<(), std::io::Error> {
    let Some(src) = trash_item_paths(info_path) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing trash item",
        ));
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(&src, dest) {
        Ok(()) => {}
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            copy_entry_recursive(&src, dest, None)?;
            let meta = fs::symlink_metadata(&src)?;
            if meta.is_dir() {
                fs::remove_dir_all(&src)?;
            } else {
                fs::remove_file(&src)?;
            }
        }
        Err(err) => return Err(err),
    }
    let _ = fs::remove_file(info_path);
    Ok(())
}

/// Lists Trash items in `trash` to `found` in batches.
pub(crate) fn list_in(
    trash: &Path,
    found: &mut dyn FnMut(Vec<RecycledItem>) -> bool,
) -> Result<(), PlatformError> {
    let info_dir = trash.join("info");
    let Ok(entries) = fs::read_dir(&info_dir) else {
        return Ok(());
    };
    let mut batch = Vec::new();
    for entry in entries.flatten() {
        let info_path = entry.path();
        if info_path.extension().and_then(|e| e.to_str()) != Some("trashinfo") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&info_path) else {
            continue;
        };
        let mut orig_raw: Option<&str> = None;
        let mut date_raw: Option<&str> = None;
        for line in text.lines() {
            if let Some(p) = line.strip_prefix("Path=") {
                orig_raw = Some(p.trim());
            } else if let Some(d) = line.strip_prefix("DeletionDate=") {
                date_raw = Some(d.trim());
            }
        }
        let Some(orig_raw) = orig_raw else {
            continue;
        };
        let decoded = percent_decode_str(orig_raw).decode_utf8_lossy();
        let orig_path = PathBuf::from(decoded.as_ref());
        let Some(name) = orig_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            continue;
        };
        let Some(from) = orig_path.parent().map(Path::to_path_buf) else {
            continue;
        };
        let Some(data_path) = trash_item_paths(&info_path) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&data_path) else {
            continue;
        };
        let is_dir = meta.is_dir();
        let size = if is_dir {
            dir_size(&data_path)
        } else {
            meta.len()
        };
        batch.push(RecycledItem {
            now: info_path.to_string_lossy().into_owned(),
            name,
            from,
            deleted: date_raw.and_then(parse_deletion_date),
            size,
            is_dir,
        });
        if batch.len() >= 64 {
            let send = std::mem::take(&mut batch);
            if !found(send) {
                return Ok(());
            }
        }
    }
    if !batch.is_empty() {
        let _ = found(batch);
    }
    Ok(())
}

/// Lists the user's FreeDesktop Trash contents.
pub fn list_each(found: &mut dyn FnMut(Vec<RecycledItem>) -> bool) -> Result<(), PlatformError> {
    let Some(trash) = trash_dir() else {
        return Ok(());
    };
    list_in(&trash, found)
}

/// Permanently deletes Trash items.
pub fn purge_items(
    items: &[RecycledItem],
    progress: &OpProgress,
) -> Result<OpOutcome, PlatformError> {
    use std::sync::atomic::Ordering;
    progress
        .work_total
        .store(items.len() as u64, Ordering::Relaxed);
    let mut failed = Vec::new();
    for item in items {
        if progress.cancel.load(Ordering::Relaxed) {
            return if failed.is_empty() {
                Ok(OpOutcome::Cancelled)
            } else {
                Err(PlatformError::Stopped {
                    partial: None,
                    failed,
                })
            };
        }
        let info_path = Path::new(&item.now);
        if let Some(data_path) = trash_item_paths(info_path)
            && let Ok(meta) = fs::symlink_metadata(&data_path)
        {
            let res = if meta.is_dir() {
                fs::remove_dir_all(&data_path)
            } else {
                fs::remove_file(&data_path)
            };
            if let Err(err) = res {
                failed.push(ItemFailure::io(item.from.join(&item.name), &err));
                progress.done.fetch_add(1, Ordering::Relaxed);
                progress.work_done.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        }
        let _ = fs::remove_file(info_path);
        progress.done.fetch_add(1, Ordering::Relaxed);
        progress.work_done.fetch_add(1, Ordering::Relaxed);
    }
    if failed.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_roundtrip_restore_and_purge() {
        let temp = tempfile::tempdir().unwrap();
        let trash = temp.path().join("Trash");
        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let file = work.join("hello world.txt");
        fs::write(&file, b"abc").unwrap();

        let put_back = move_to_trash_in(&file, &trash).unwrap();
        assert!(!file.exists());

        let mut listed = Vec::new();
        list_in(&trash, &mut |batch| {
            listed.extend(batch);
            true
        })
        .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "hello world.txt");
        assert_eq!(listed[0].from, work);
        assert_eq!(listed[0].size, 3);

        restore_entry(Path::new(&put_back.now), &put_back.parent.join(&put_back.name)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "abc");

        move_to_trash_in(&file, &trash).unwrap();
        let mut to_purge = Vec::new();
        list_in(&trash, &mut |batch| {
            to_purge.extend(batch);
            true
        })
        .unwrap();
        let progress = OpProgress::default();
        assert_eq!(purge_items(&to_purge, &progress).unwrap(), OpOutcome::Done);
        let mut after = Vec::new();
        list_in(&trash, &mut |batch| {
            after.extend(batch);
            true
        })
        .unwrap();
        assert!(after.is_empty());
    }
}
