//! HTTPS GET requests on Linux via `curl`, honoring system CA certificates and proxies.

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};

use crate::http::HttpError;

fn check_https(url: &str) -> Result<(), HttpError> {
    if !url.starts_with("https://") {
        return Err(HttpError::NotHttps {
            url: url.to_owned(),
        });
    }
    if url.len() <= "https://".len() {
        return Err(HttpError::BadUrl {
            url: url.to_owned(),
        });
    }
    Ok(())
}

/// GETs `url` and returns the body as UTF-8 text.
pub fn get_text(agent: &str, url: &str, headers: &[&str]) -> Result<String, HttpError> {
    get_text_via(agent, url, headers, None)
}

/// [`get_text`] through HTTP proxy `proxy` (`host:port`) when given.
pub fn get_text_via(
    agent: &str,
    url: &str,
    headers: &[&str],
    proxy: Option<&str>,
) -> Result<String, HttpError> {
    check_https(url)?;
    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "-L", "--fail-with-body", "-A", agent])
        .args(["-w", "\n%{http_code}"]);
    for h in headers {
        cmd.args(["-H", h]);
    }
    if let Some(proxy) = proxy.filter(|p| !p.is_empty()) {
        cmd.args(["-x", proxy]);
    }
    cmd.arg(url);
    let output = cmd.output().map_err(|e| HttpError::System(e.to_string()))?;
    let raw = String::from_utf8(output.stdout)?;
    let (body, code_str) = raw.rsplit_once('\n').unwrap_or((raw.as_str(), "0"));
    let status: u32 = code_str.trim().parse().unwrap_or(0);
    if !output.status.success() {
        if status >= 400 {
            return Err(HttpError::Status(status));
        }
        let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(HttpError::System(if err.is_empty() {
            format!("curl exited with {}", output.status)
        } else {
            err
        }));
    }
    if status != 200 && status != 0 {
        return Err(HttpError::Status(status));
    }
    Ok(body.to_owned())
}

/// GETs `url` into `file`, resuming from its current length if non-empty.
pub fn get_resumed_via(
    agent: &str,
    url: &str,
    file: &mut std::fs::File,
    progress: &mut dyn FnMut(u64, Option<u64>) -> bool,
    proxy: Option<&str>,
) -> Result<(), HttpError> {
    check_https(url)?;
    let existing = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "-A", agent]);
    if existing > 0 {
        cmd.args(["-C", &existing.to_string()]);
    }
    if let Some(proxy) = proxy.filter(|p| !p.is_empty()) {
        cmd.args(["-x", proxy]);
    }
    cmd.arg(url).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| HttpError::System(e.to_string()))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(HttpError::System("missing curl stdout".to_owned()));
    };
    let mut done = existing;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = stdout.read(&mut buf).map_err(HttpError::Write)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(HttpError::Write)?;
        done = done.saturating_add(n as u64);
        if !progress(done, None) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(HttpError::Stopped);
        }
    }
    let status = child.wait().map_err(|e| HttpError::System(e.to_string()))?;
    if !status.success() {
        return Err(HttpError::System(format!("curl exited with {status}")));
    }
    Ok(())
}
