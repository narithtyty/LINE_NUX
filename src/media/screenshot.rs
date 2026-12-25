use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use image::ImageFormat;
use tracing::warn;

static SCREENSHOT_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;

/// Result of an interactive screen-crop capture request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotOutcome {
    Captured(PathBuf),
    Cancelled,
}

/// Parse a `file://` URI (including percent-encoded characters) into a local filesystem [`PathBuf`].
/// Returns `None` for non-`file` schemes or invalid URIs.
pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let parsed = url::Url::parse(uri).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    parsed.to_file_path().ok()
}

fn detect_image_ext(bytes: &[u8]) -> &'static str {
    match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => "png",
        Ok(ImageFormat::Jpeg) => "jpg",
        Ok(ImageFormat::WebP) => "webp",
        _ => "png",
    }
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

fn next_screenshot_stem() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SCREENSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("screenshot_{now_ms}_{seq}")
}

/// Launch an interactive region screenshot capture and persist the result inside `dest_dir`.
///
/// Uses the XDG Desktop Screenshot Portal (`ashpd`) as the primary backend (Wayland + X11),
/// and falls back to `gnome-screenshot`, `flameshot`, or `slurp`+`grim` when the portal is unavailable.
pub async fn capture_interactive_screenshot(dest_dir: &Path) -> Result<ScreenshotOutcome> {
    tokio::fs::create_dir_all(dest_dir)
        .await
        .with_context(|| format!("failed to create screenshot directory {}", dest_dir.display()))?;

    let stem = next_screenshot_stem();

    // Primary path — XDG Desktop Portal (`ashpd`, Linux only)
    #[cfg(target_os = "linux")]
    {
        match ashpd::desktop::screenshot::Screenshot::request()
            .interactive(true)
            .modal(false)
            .send()
            .await
        {
            Ok(req) => match req.response() {
                Ok(shot) => {
                    let src = parse_file_uri(shot.uri().as_str()).ok_or_else(|| {
                        anyhow!(
                            "Screenshot portal returned non-file URI: {}",
                            shot.uri()
                        )
                    })?;
                    let meta = tokio::fs::metadata(&src).await.with_context(|| {
                        format!("failed to stat portal screenshot {}", src.display())
                    })?;
                    if meta.len() > MAX_SCREENSHOT_BYTES as u64 {
                        return Err(anyhow!(
                            "screenshot file exceeds maximum allowed size ({MAX_SCREENSHOT_BYTES} bytes)"
                        ));
                    }
                    let bytes = tokio::fs::read(&src).await.with_context(|| {
                        format!("failed to read portal screenshot {}", src.display())
                    })?;
                    if bytes.is_empty() {
                        return Ok(ScreenshotOutcome::Cancelled);
                    }
                    let ext = detect_image_ext(&bytes);
                    let dest_path = dest_dir.join(format!("{stem}.{ext}"));
                    crate::media::write_atomic(&dest_path, &bytes).await?;
                    return Ok(ScreenshotOutcome::Captured(dest_path));
                }
                Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => {
                    return Ok(ScreenshotOutcome::Cancelled);
                }
                Err(err) => {
                    warn!("XDG Screenshot portal response failed: {err}; trying CLI fallback");
                }
            },
            Err(err) => {
                warn!("XDG Screenshot portal request failed: {err}; trying CLI fallback");
            }
        }
    }

    // CLI Fallbacks executed on the blocking pool to avoid blocking the async runtime.
    let dest_dir_owned = dest_dir.to_path_buf();
    let fallback_result =
        tokio::task::spawn_blocking(move || run_cli_fallbacks(&dest_dir_owned, &stem))
            .await
            .context("screenshot fallback worker panicked")??;

    match fallback_result {
        Some(CliFallbackResult::CapturedFile(path)) => Ok(ScreenshotOutcome::Captured(path)),
        Some(CliFallbackResult::CapturedBytes(bytes)) => {
            let ext = detect_image_ext(&bytes);
            let dest_path = dest_dir.join(format!("{}.{}", next_screenshot_stem(), ext));
            crate::media::write_atomic(&dest_path, &bytes).await?;
            Ok(ScreenshotOutcome::Captured(dest_path))
        }
        Some(CliFallbackResult::Cancelled) => Ok(ScreenshotOutcome::Cancelled),
        None => Err(anyhow!(
            "ไม่พบเครื่องมือแคปหน้าจอบนระบบ (XDG Screenshot Portal / gnome-screenshot / flameshot / screencapture)"
        )),
    }
}

enum CliFallbackResult {
    CapturedFile(PathBuf),
    CapturedBytes(Vec<u8>),
    Cancelled,
}

#[cfg(target_os = "macos")]
fn run_cli_fallbacks(dest_dir: &Path, stem: &str) -> Result<Option<CliFallbackResult>> {
    let png_path = dest_dir.join(format!("{stem}.png"));
    match Command::new("screencapture")
        .args(["-i", "-x"])
        .arg(&png_path)
        .status()
    {
        Ok(status) => {
            if status.success() && is_non_empty_file(&png_path) {
                Ok(Some(CliFallbackResult::CapturedFile(png_path)))
            } else {
                let _ = std::fs::remove_file(&png_path);
                Ok(Some(CliFallbackResult::Cancelled))
            }
        }
        Err(err) => Err(err).context("failed to launch screencapture"),
    }
}

#[cfg(not(target_os = "macos"))]
fn run_cli_fallbacks(dest_dir: &Path, stem: &str) -> Result<Option<CliFallbackResult>> {
    let png_path = dest_dir.join(format!("{stem}.png"));

    // 1. gnome-screenshot -a -f <dest_path>
    match Command::new("gnome-screenshot")
        .arg("-a")
        .arg("-f")
        .arg(&png_path)
        .status()
    {
        Ok(status) => {
            if status.success() {
                if is_non_empty_file(&png_path) {
                    let len = std::fs::metadata(&png_path).map(|m| m.len()).unwrap_or(0);
                    if len > MAX_SCREENSHOT_BYTES as u64 {
                        let _ = std::fs::remove_file(&png_path);
                        return Err(anyhow!(
                            "screenshot file exceeds maximum allowed size ({MAX_SCREENSHOT_BYTES} bytes)"
                        ));
                    }
                    return Ok(Some(CliFallbackResult::CapturedFile(png_path)));
                }
                let _ = std::fs::remove_file(&png_path);
                return Ok(Some(CliFallbackResult::Cancelled));
            }
            let _ = std::fs::remove_file(&png_path);
            warn!("gnome-screenshot exited with status {status}; trying next fallback");
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            warn!("failed to launch gnome-screenshot: {err}; trying next fallback");
        }
    }

    // 2. flameshot gui --raw
    match Command::new("flameshot").args(["gui", "--raw"]).output() {
        Ok(output) => {
            if output.status.success() && !output.stdout.is_empty() {
                if output.stdout.len() > MAX_SCREENSHOT_BYTES {
                    return Err(anyhow!(
                        "screenshot output exceeds maximum allowed size ({MAX_SCREENSHOT_BYTES} bytes)"
                    ));
                }
                return Ok(Some(CliFallbackResult::CapturedBytes(output.stdout)));
            }
            if output.status.success() || (output.stdout.is_empty() && output.stderr.is_empty()) {
                return Ok(Some(CliFallbackResult::Cancelled));
            }
            warn!(
                "flameshot exited with status {} ({}); trying next fallback",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            warn!("failed to launch flameshot: {err}; trying next fallback");
        }
    }

    // 3. slurp -> grim -g <geom> <dest_path>
    match Command::new("slurp").output() {
        Ok(slurp_out) => {
            if !slurp_out.status.success() {
                return Ok(Some(CliFallbackResult::Cancelled));
            }
            let geom = String::from_utf8_lossy(&slurp_out.stdout)
                .trim()
                .to_string();
            if geom.is_empty() {
                return Ok(Some(CliFallbackResult::Cancelled));
            }
            match Command::new("grim")
                .arg("-g")
                .arg(&geom)
                .arg(&png_path)
                .status()
            {
                Ok(grim_status) => {
                    if grim_status.success() && is_non_empty_file(&png_path) {
                        let len = std::fs::metadata(&png_path).map(|m| m.len()).unwrap_or(0);
                        if len > MAX_SCREENSHOT_BYTES as u64 {
                            let _ = std::fs::remove_file(&png_path);
                            return Err(anyhow!(
                                "screenshot file exceeds maximum allowed size ({MAX_SCREENSHOT_BYTES} bytes)"
                            ));
                        }
                        return Ok(Some(CliFallbackResult::CapturedFile(png_path)));
                    }
                    let _ = std::fs::remove_file(&png_path);
                    return Err(anyhow!("grim failed with status {grim_status}"));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).context("failed to launch grim");
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            warn!("failed to launch slurp: {err}");
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_file_uri_handles_standard_encoded_and_non_file_uris() {
        assert_eq!(
            parse_file_uri("file:///tmp/screenshot.png"),
            Some(PathBuf::from("/tmp/screenshot.png"))
        );
        assert_eq!(
            parse_file_uri("file:///home/user/My%20Pictures/shot.png"),
            Some(PathBuf::from("/home/user/My Pictures/shot.png"))
        );
        assert_eq!(parse_file_uri("https://example.com/shot.png"), None);
        assert_eq!(parse_file_uri("not a url"), None);
    }
}
