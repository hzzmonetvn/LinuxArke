//! Native file picker dialog on Linux via `kdialog` or `zenity`.

use std::path::PathBuf;
use std::process::Command;

use crate::error::PlatformError;
use crate::types::PickRequest;

/// Opens a file-selection dialog for `request`, returning `None` on cancel.
pub fn pick_file(request: &PickRequest) -> Result<Option<PathBuf>, PlatformError> {
    let start = request
        .folder
        .as_deref()
        .map_or_else(|| ".".to_owned(), |p| p.display().to_string());
    let kdialog_filter = if request.patterns.is_empty() {
        String::new()
    } else {
        let globs = request.patterns.replace(';', " ");
        format!("{} ({globs})", request.filter_name)
    };
    let mut kdialog = Command::new("kdialog");
    kdialog.arg("--getopenfilename").arg(&start);
    if !kdialog_filter.is_empty() {
        kdialog.arg(&kdialog_filter);
    }
    if !request.title.is_empty() {
        kdialog.args(["--title", &request.title]);
    }
    if let Ok(out) = kdialog.output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            return Ok((!s.is_empty()).then(|| PathBuf::from(s)));
        }
        if out.status.code() == Some(1) {
            return Ok(None);
        }
    }

    let mut zenity = Command::new("zenity");
    zenity
        .arg("--file-selection")
        .arg(format!("--filename={start}/"));
    if !request.title.is_empty() {
        zenity.arg(format!("--title={}", request.title));
    }
    if !request.patterns.is_empty() {
        let globs = request.patterns.replace(';', " ");
        zenity.arg(format!("--file-filter={} | {globs}", request.filter_name));
    }
    match zenity.output() {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            Ok((!s.is_empty()).then(|| PathBuf::from(s)))
        }
        Ok(_) => Ok(None),
        Err(e) => Err(PlatformError::Io(e)),
    }
}
