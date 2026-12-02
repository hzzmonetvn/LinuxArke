//! Native Linux file operations (copy, move, recycle, delete, rename, create, undo) with
//! byte-level progress, cancellation, and conflict-settled placement.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use arke_core::failure::FailReason;

use crate::error::PlatformError;
use crate::linux::trash;
use crate::types::{
    FileOp, Found, ItemFailure, Landing, OpOutcome, OpProgress, Placed, PutBack, SettledOp, Undo,
};

const COPY_BUF_SIZE: usize = 512 * 1024;

/// Total byte size of `path` (recursively for directories, 0 for symlinks).
pub(crate) fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| dir_size(&entry.path()))
        .sum()
}

/// Counts total bytes for copy/move operations so the progress bar shows transfer speed.
pub fn count_bytes(op: &FileOp, progress: &OpProgress) {
    let sources = match op {
        FileOp::Copy { sources, .. } => sources,
        FileOp::Move { sources, dest } => {
            // Same-filesystem moves are instant renames; skip pre-scanning unless cross-device.
            let dest_dev = fs::symlink_metadata(dest).ok().map(dev_id);
            let same_dev = dest_dev.is_some()
                && sources
                    .iter()
                    .all(|s| fs::symlink_metadata(s).ok().map(dev_id) == dest_dev);
            if same_dev {
                return;
            }
            sources
        }
        _ => return,
    };
    let total: u64 = sources.iter().map(|p| dir_size(p)).sum();
    if total > 0 {
        progress.bytes_total.store(total, Ordering::Relaxed);
        progress.work_total.store(total, Ordering::Relaxed);
        progress.work_in_bytes.store(true, Ordering::Relaxed);
    }
}

fn dev_id(meta: fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.dev()
}

fn found_at(path: &Path) -> Option<Found> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(Found {
        is_dir: meta.is_dir(),
        size: if meta.is_dir() { 0 } else { meta.len() },
        modified: meta.modified().ok(),
    })
}

fn duplicate_target(folder: &Path, orig_name: &str, is_dir: bool) -> PathBuf {
    if is_dir {
        let base = format!("{orig_name} - Copy");
        let name = arke_core::path::unique_name(&base, |c| folder.join(c).exists());
        return folder.join(name);
    }
    match orig_name.rfind('.') {
        Some(dot) if dot > 0 => {
            let stem = format!("{} - Copy", &orig_name[..dot]);
            let ext = &orig_name[dot + 1..];
            let name = arke_core::path::unique_file_name(&stem, ext, |c| folder.join(c).exists());
            folder.join(name)
        }
        _ => {
            let base = format!("{orig_name} - Copy");
            let name = arke_core::path::unique_name(&base, |c| folder.join(c).exists());
            folder.join(name)
        }
    }
}

fn copy_file_with_progress(
    src: &Path,
    dst: &Path,
    progress: Option<&OpProgress>,
) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        if dst.symlink_metadata().is_ok() {
            let _ = fs::remove_file(dst);
        }
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    loop {
        if progress.is_some_and(|p| p.cancel.load(Ordering::Relaxed)) {
            drop(writer);
            let _ = fs::remove_file(dst);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        if let Some(p) = progress {
            let bytes = n as u64;
            p.bytes.fetch_add(bytes, Ordering::Relaxed);
            p.work_done.fetch_add(bytes, Ordering::Relaxed);
        }
    }
    let _ = fs::set_permissions(dst, meta.permissions());
    Ok(())
}

/// Recursively copies a file, symlink, or directory from `src` to `dst`.
pub(crate) fn copy_entry_recursive(
    src: &Path,
    dst: &Path,
    progress: Option<&OpProgress>,
) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        if dst.symlink_metadata().is_ok() {
            let _ = fs::remove_file(dst);
        }
        return std::os::unix::fs::symlink(target, dst);
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_entry_recursive(&child_src, &child_dst, progress)?;
        }
        let _ = fs::set_permissions(dst, meta.permissions());
        return Ok(());
    }
    copy_file_with_progress(src, dst, progress)
}

fn move_entry(src: &Path, dst: &Path, progress: Option<&OpProgress>) -> Result<(), std::io::Error> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            copy_entry_recursive(src, dst, progress)?;
            let meta = fs::symlink_metadata(src)?;
            if meta.is_dir() {
                fs::remove_dir_all(src)
            } else {
                fs::remove_file(src)
            }
        }
        Err(err) => Err(err),
    }
}

fn remove_path(path: &Path) -> Result<(), std::io::Error> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn finish_result(
    cancelled: bool,
    failed: Vec<ItemFailure>,
    undo: Option<Undo>,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let res = if cancelled {
        if failed.is_empty() {
            Ok(OpOutcome::Cancelled)
        } else {
            Err(PlatformError::Stopped {
                partial: None,
                failed,
            })
        }
    } else if failed.is_empty() {
        Ok(OpOutcome::Done)
    } else {
        Err(PlatformError::Items { failed })
    };
    (res, undo)
}

fn resolve_placed_target(placed: &Placed) -> Option<PathBuf> {
    let orig = placed.source.file_name()?.to_string_lossy();
    let is_dir = fs::symlink_metadata(&placed.source).is_ok_and(|m| m.is_dir());
    Some(match &placed.landing {
        Landing::Free | Landing::Replaces => placed.folder.join(&*orig),
        Landing::Renamed(name) => placed.folder.join(name),
        Landing::Duplicate => duplicate_target(&placed.folder, &orig, is_dir),
    })
}

/// Runs a `SettledOp` with progress and cancellation, returning its outcome and undo record.
pub fn perform_settled(
    settled: &SettledOp,
    progress: &OpProgress,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    match &settled.op {
        FileOp::Copy { .. } | FileOp::Move { .. } => {
            perform_transfer(settled, progress)
        }
        FileOp::Delete { paths, recycle } => perform_delete(paths, *recycle, progress),
        FileOp::Rename { path, new_name } => {
            let items = [(path.clone(), new_name.clone())];
            perform_rename_many(&items, progress)
        }
        FileOp::RenameMany { items } => perform_rename_many(items, progress),
        FileOp::NewFolder { parent, name } => perform_create(parent, name, true),
        FileOp::NewFile { parent, name } => perform_create(parent, name, false),
    }
}

fn perform_transfer(
    settled: &SettledOp,
    progress: &OpProgress,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let is_move = settled.is_move();
    if !progress.work_in_bytes.load(Ordering::Relaxed) {
        progress
            .work_total
            .store(settled.items.len() as u64, Ordering::Relaxed);
    }
    let mut failed = Vec::new();
    let mut created = Vec::new();
    let mut put_back = Vec::new();
    let mut cancelled = false;

    for placed in &settled.items {
        if progress.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let Some(target) = resolve_placed_target(placed) else {
            continue;
        };
        let found = found_at(&target);
        if !SettledOp::may_write(&settled.replaced, Some(&placed.source), &target, found.as_ref()) {
            failed.push(ItemFailure::new(
                placed.source.clone(),
                FailReason::NameTaken,
                String::new(),
            ));
            progress.done.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(parent) = target.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            failed.push(ItemFailure::io(placed.source.clone(), &err));
            progress.done.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if matches!(placed.landing, Landing::Replaces)
            && found.is_some()
            && let Err(err) = remove_path(&target)
        {
            failed.push(ItemFailure::io(target.clone(), &err));
            progress.done.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let res = if is_move {
            move_entry(&placed.source, &target, Some(progress))
        } else {
            copy_entry_recursive(&placed.source, &target, Some(progress))
        };
        match res {
            Ok(()) => {
                if is_move {
                    if let (Some(parent), Some(name)) = (
                        placed.source.parent(),
                        placed.source.file_name().and_then(|n| n.to_str()),
                    ) {
                        put_back.push(PutBack {
                            now: target.to_string_lossy().into_owned(),
                            parent: parent.to_path_buf(),
                            name: name.to_owned(),
                        });
                    }
                } else {
                    created.push(target);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                cancelled = true;
                break;
            }
            Err(err) => failed.push(ItemFailure::io(placed.source.clone(), &err)),
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        if !progress.work_in_bytes.load(Ordering::Relaxed) {
            progress.work_done.fetch_add(1, Ordering::Relaxed);
        }
    }

    if is_move && !cancelled {
        for dir in &settled.emptied {
            let _ = fs::remove_dir(dir);
        }
    }

    let undo = if is_move {
        (!put_back.is_empty()).then_some(Undo::PutBack(put_back))
    } else {
        (!created.is_empty()).then_some(Undo::Remove(created))
    };
    finish_result(cancelled, failed, undo)
}

fn perform_delete(
    paths: &[PathBuf],
    recycle: bool,
    progress: &OpProgress,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    progress
        .work_total
        .store(paths.len() as u64, Ordering::Relaxed);
    let mut failed = Vec::new();
    let mut put_back = Vec::new();
    let mut cancelled = false;

    for path in paths {
        if progress.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if recycle {
            match trash::move_to_trash(path) {
                Ok(pb) => put_back.push(pb),
                Err(err) => failed.push(ItemFailure::io(path.clone(), &err)),
            }
        } else if let Err(err) = remove_path(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(ItemFailure::io(path.clone(), &err));
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        progress.work_done.fetch_add(1, Ordering::Relaxed);
    }

    let undo = (!put_back.is_empty()).then_some(Undo::PutBack(put_back));
    finish_result(cancelled, failed, undo)
}

fn perform_rename_many(
    items: &[(PathBuf, String)],
    progress: &OpProgress,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    progress
        .work_total
        .store(items.len() as u64, Ordering::Relaxed);
    let mut failed = Vec::new();
    let mut put_back = Vec::new();

    for (path, new_name) in items {
        let Some(parent) = path.parent() else {
            failed.push(ItemFailure::new(
                path.clone(),
                FailReason::Other,
                "no parent folder".to_owned(),
            ));
            continue;
        };
        let target = parent.join(new_name);
        if target != *path && target.symlink_metadata().is_ok() {
            failed.push(ItemFailure::new(
                path.clone(),
                FailReason::NameTaken,
                String::new(),
            ));
            continue;
        }
        match fs::rename(path, &target) {
            Ok(()) => {
                if let Some(old_name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    put_back.push(PutBack {
                        now: target.to_string_lossy().into_owned(),
                        parent: parent.to_path_buf(),
                        name: old_name,
                    });
                }
            }
            Err(err) => failed.push(ItemFailure::io(path.clone(), &err)),
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
        progress.work_done.fetch_add(1, Ordering::Relaxed);
    }

    let undo = (!put_back.is_empty()).then_some(Undo::PutBack(put_back));
    finish_result(false, failed, undo)
}

fn perform_create(
    parent: &Path,
    name: &str,
    is_dir: bool,
) -> (Result<OpOutcome, PlatformError>, Option<Undo>) {
    let target = parent.join(name);
    if target.symlink_metadata().is_ok() {
        return (
            Err(PlatformError::Items {
                failed: vec![ItemFailure::new(
                    target,
                    FailReason::NameTaken,
                    String::new(),
                )],
            }),
            None,
        );
    }
    let res = if is_dir {
        fs::create_dir(&target)
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(|_| ())
    };
    match res {
        Ok(()) => (Ok(OpOutcome::Done), Some(Undo::Remove(vec![target]))),
        Err(err) => (
            Err(PlatformError::Items {
                failed: vec![ItemFailure::io(target, &err)],
            }),
            None,
        ),
    }
}

/// Executes an `Undo` record with progress.
pub fn undo_tracked(undo: &Undo, progress: &OpProgress) -> Result<OpOutcome, PlatformError> {
    match undo {
        Undo::PutBack(items) => {
            progress
                .work_total
                .store(items.len() as u64, Ordering::Relaxed);
            let mut failed = Vec::new();
            let mut cancelled = false;
            for item in items {
                if progress.cancel.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let dest = item.parent.join(&item.name);
                if dest.symlink_metadata().is_ok() {
                    failed.push(ItemFailure::new(
                        dest,
                        FailReason::NameTaken,
                        String::new(),
                    ));
                    progress.done.fetch_add(1, Ordering::Relaxed);
                    progress.work_done.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let now_path = Path::new(&item.now);
                let res = if item.now.ends_with(".trashinfo") {
                    trash::restore_entry(now_path, &dest)
                } else {
                    if let Some(p) = dest.parent() {
                        let _ = fs::create_dir_all(p);
                    }
                    move_entry(now_path, &dest, Some(progress))
                };
                if let Err(err) = res {
                    failed.push(ItemFailure::io(dest, &err));
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
                progress.work_done.fetch_add(1, Ordering::Relaxed);
            }
            finish_result(cancelled, failed, None).0
        }
        Undo::Remove(paths) => perform_delete(paths, true, progress).0,
    }
}

/// POSIX allows deleting or renaming files that another process has open.
pub const fn file_in_use(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_move_rename_and_undo_work() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let f = src_dir.join("a.txt");
        fs::write(&f, b"hello").unwrap();

        let copy_op = SettledOp::unchecked(FileOp::Copy {
            sources: vec![f.clone()],
            dest: dst_dir.clone(),
        });
        let progress = OpProgress::default();
        let (res, _undo) = perform_settled(&copy_op, &progress);
        assert_eq!(res.unwrap(), OpOutcome::Done);
        assert_eq!(fs::read_to_string(dst_dir.join("a.txt")).unwrap(), "hello");

        let ren_op = SettledOp::plain(FileOp::Rename {
            path: dst_dir.join("a.txt"),
            new_name: "b.txt".to_owned(),
        });
        let (res, undo) = perform_settled(&ren_op, &OpProgress::default());
        assert_eq!(res.unwrap(), OpOutcome::Done);
        assert!(dst_dir.join("b.txt").exists());
        assert_eq!(
            undo_tracked(&undo.unwrap(), &OpProgress::default()).unwrap(),
            OpOutcome::Done
        );
        assert!(dst_dir.join("a.txt").exists());
    }
}
