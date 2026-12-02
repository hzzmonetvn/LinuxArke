//! Media previews and metadata on Linux via `pdftoppm`, `pdfinfo`, `ffmpegthumbnailer`, and
//! `ffprobe`.

use std::path::Path;
use std::process::Command;

use arke_core::media_info::MediaDetails;
use arke_core::thumbs::Thumbnail;

use crate::error::PlatformError;
use crate::types::PdfRender;

fn decode_png_rgba(bytes: &[u8]) -> Result<Thumbnail, PlatformError> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map_err(|e| PlatformError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(Thumbnail {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

fn pdf_page_count(path: &Path) -> Option<u32> {
    let out = Command::new("pdfinfo").arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

/// Renders 0-based `page` of a PDF to fit within `max` pixels using `pdftoppm`.
pub fn render_pdf(path: &Path, page: u32, max: (u32, u32)) -> Result<PdfRender, PlatformError> {
    let one_based = page.saturating_add(1).to_string();
    let scale_to = max.0.max(max.1).max(64).to_string();
    let out = Command::new("pdftoppm")
        .args(["-png", "-f", &one_based, "-l", &one_based, "-singlefile"])
        .args(["-scale-to", &scale_to])
        .arg(path)
        .output()
        .map_err(PlatformError::Io)?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err(PlatformError::Io(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        )));
    }
    let image = decode_png_rgba(&out.stdout)?;
    let pages = pdf_page_count(path).unwrap_or(1).max(page + 1);
    Ok(PdfRender { pages, image })
}

/// Extracts a video frame thumbnail fitted within `max_side` using `ffmpegthumbnailer`.
pub fn video_thumbnail(path: &Path, max_side: u32) -> Result<Option<Thumbnail>, PlatformError> {
    let size = max_side.max(32).to_string();
    let out = match Command::new("ffmpegthumbnailer")
        .arg("-i")
        .arg(path)
        .args(["-o", "-", "-c", "png", "-s", &size])
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PlatformError::Io(e)),
    };
    if !out.status.success() || out.stdout.is_empty() {
        return Ok(None);
    }
    decode_png_rgba(&out.stdout).map(Some)
}

/// Reads video/audio resolution, duration and bitrate via `ffprobe`.
pub fn media_details(path: &Path) -> Result<Option<MediaDetails>, PlatformError> {
    let out = match Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PlatformError::Io(e)),
    };
    if !out.status.success() || out.stdout.is_empty() {
        return Ok(None);
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Ok(None);
    };
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut stream_bitrate: Option<u32> = None;
    if let Some(streams) = val.get("streams").and_then(|s| s.as_array()) {
        for stream in streams {
            let codec_type = stream.get("codec_type").and_then(|v| v.as_str());
            if codec_type == Some("video") && width.is_none() {
                let w = stream
                    .get("width")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                let h = stream
                    .get("height")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                if let (Some(w), Some(h)) = (w, h) {
                    width = Some(w);
                    height = Some(h);
                }
            }
            if stream_bitrate.is_none() {
                stream_bitrate = stream
                    .get("bit_rate")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&v| v > 0);
            }
        }
    }
    let format = val.get("format");
    let duration_ms = format
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&d| d > 0.0)
        .map(|d| (d * 1000.0) as u64);
    let format_bitrate = format
        .and_then(|f| f.get("bit_rate"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&v| v > 0);
    let details = MediaDetails {
        width,
        height,
        duration_ms,
        bitrate: format_bitrate.or(stream_bitrate),
    };
    Ok((!details.is_empty()).then_some(details))
}
