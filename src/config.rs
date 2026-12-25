use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;

/// Resolved filesystem paths for LINE_NUX on Linux/Ubuntu.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub db_path: PathBuf,
    pub session_path: PathBuf,
    pub avatars_dir: PathBuf,
    pub images_dir: PathBuf,
    pub stickers_dir: PathBuf,
    pub files_dir: PathBuf,
}

impl AppPaths {
    /// Resolve XDG-compliant paths on Ubuntu/Linux, with `$HOME/.local/share`,
    /// `$HOME/.cache`, and `$HOME/.config` fallbacks.
    pub fn resolve_ubuntu() -> Result<Self> {
        let (data_dir, cache_dir, config_dir) =
            if let Some(proj_dirs) = ProjectDirs::from("io", "linenux", "line-nux") {
                (
                    proj_dirs.data_local_dir().to_path_buf(),
                    proj_dirs.cache_dir().to_path_buf(),
                    proj_dirs.config_dir().to_path_buf(),
                )
            } else {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .context("HOME environment variable is not set")?;
                (
                    home.join(".local/share/line-nux"),
                    home.join(".cache/line-nux"),
                    home.join(".config/line-nux"),
                )
            };

        Ok(Self::from_base_dirs(data_dir, cache_dir, config_dir))
    }

    /// Build `AppPaths` from explicit base directories (useful for testing).
    pub fn from_base_dirs(data_dir: PathBuf, cache_dir: PathBuf, config_dir: PathBuf) -> Self {
        let db_path = data_dir.join("line_nux.db");
        let session_path = data_dir.join("session.json");
        let avatars_dir = cache_dir.join("avatars");
        let images_dir = cache_dir.join("images");
        let stickers_dir = cache_dir.join("stickers");
        let files_dir = cache_dir.join("files");

        Self {
            data_dir,
            cache_dir,
            config_dir,
            db_path,
            session_path,
            avatars_dir,
            images_dir,
            stickers_dir,
            files_dir,
        }
    }

    /// Create all application data, config, and media cache directories if missing.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.data_dir,
            &self.cache_dir,
            &self.config_dir,
            &self.avatars_dir,
            &self.images_dir,
            &self.stickers_dir,
            &self.files_dir,
        ] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }
}

impl AppPaths {
    /// Session and UI preferences are device-wide. Never use a raw MID as a path component.
    pub fn for_account(&self, mid: &str) -> Self {
        use ring::digest::{digest, SHA256};
        let name: String = digest(&SHA256, mid.as_bytes())
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut scoped = Self::from_base_dirs(
            self.data_dir.join("accounts").join(&name),
            self.cache_dir.join("accounts").join(name),
            self.config_dir.clone(),
        );
        scoped.session_path = self.session_path.clone();
        scoped
    }
}

/// Restrict file permissions to owner read/write (`0o600`) on Unix systems.
pub fn set_private_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms)
            .with_context(|| format!("failed to set 0o600 permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Parse a `gsettings` output value by trimming whitespace and stripping matching
/// surrounding single or double quotes (e.g. `'GoogleDot-Blue'` -> `Some("GoogleDot-Blue")`).
pub fn parse_gsettings_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(trimmed)
        .trim();

    if unquoted.is_empty() {
        None
    } else {
        Some(unquoted.to_string())
    }
}

/// Parse `gtk-cursor-theme-name` and `gtk-cursor-theme-size` from a GTK `settings.ini` file.
pub fn parse_gtk_ini_cursor(ini_content: &str) -> (Option<String>, Option<u32>) {
    let mut theme: Option<String> = None;
    let mut size: Option<u32> = None;

    for line in ini_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            continue;
        }

        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        match key.trim() {
            "gtk-cursor-theme-name" => {
                if let Some(parsed) = parse_gsettings_string(value) {
                    theme = Some(parsed);
                }
            }
            "gtk-cursor-theme-size" => {
                if let Some(parsed) = parse_gsettings_string(value)
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&n| n > 0)
                {
                    size = Some(parsed);
                }
            }
            _ => {}
        }
    }

    (theme, size)
}

#[cfg(target_os = "linux")]
fn query_gsettings(schema: &str, key: &str) -> Option<String> {
    let output = std::process::Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    parse_gsettings_string(&stdout)
}

/// Discover the Ubuntu/GNOME OS cursor theme and size via `gsettings`, falling back to
/// `$HOME/.config/gtk-3.0/settings.ini` and `$HOME/.config/gtk-4.0/settings.ini`.
pub fn detect_ubuntu_cursor_settings() -> (Option<String>, Option<u32>) {
    #[cfg(target_os = "linux")]
    {
        let mut theme = query_gsettings("org.gnome.desktop.interface", "cursor-theme");
        let mut size = query_gsettings("org.gnome.desktop.interface", "cursor-size")
            .and_then(|raw| raw.parse::<u32>().ok())
            .filter(|&n| n > 0);

        if theme.is_none() || size.is_none() {
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                for rel in [
                    ".config/gtk-3.0/settings.ini",
                    ".config/gtk-4.0/settings.ini",
                ] {
                    if theme.is_some() && size.is_some() {
                        break;
                    }
                    if let Ok(content) = std::fs::read_to_string(home.join(rel)) {
                        let (ini_theme, ini_size) = parse_gtk_ini_cursor(&content);
                        if theme.is_none() {
                            theme = ini_theme;
                        }
                        if size.is_none() {
                            size = ini_size;
                        }
                    }
                }
            }
        }

        (theme, size)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, None)
    }
}

/// Synchronize `XCURSOR_THEME` and `XCURSOR_SIZE` with the OS cursor theme/size when unset
/// or empty, preserving explicit user overrides.
///
/// Must be called single-threaded at process startup before spawning Tokio worker threads
/// or launching `eframe::run_native`.
pub fn sync_ubuntu_cursor_env() -> (Option<String>, Option<u32>) {
    let existing_theme = std::env::var("XCURSOR_THEME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let existing_size_raw = std::env::var("XCURSOR_SIZE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let existing_size = existing_size_raw
        .as_deref()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n > 0);

    if existing_theme.is_some() && existing_size_raw.is_some() {
        return (existing_theme, existing_size);
    }

    let (detected_theme, detected_size) = detect_ubuntu_cursor_settings();

    let effective_theme = match existing_theme {
        Some(theme) => Some(theme),
        None => {
            if let Some(theme) = detected_theme {
                std::env::set_var("XCURSOR_THEME", &theme);
                Some(theme)
            } else {
                None
            }
        }
    };

    let effective_size = match existing_size_raw {
        Some(_) => existing_size,
        None => {
            if let Some(size) = detected_size {
                std::env::set_var("XCURSOR_SIZE", size.to_string());
                Some(size)
            } else {
                None
            }
        }
    };

    (effective_theme, effective_size)
}

/// Selected display backend policy for Linux desktop sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxDisplayBackend {
    Auto,
    X11,
    Wayland,
}

impl LinuxDisplayBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::X11 => "x11",
            Self::Wayland => "wayland",
        }
    }
}

fn is_gnome_like_desktop(
    xdg_current_desktop: Option<&str>,
    desktop_session: Option<&str>,
) -> bool {
    if let Some(desktops) = xdg_current_desktop {
        let matches_current = desktops.split(':').any(|token| {
            let lower = token.trim().to_ascii_lowercase();
            matches!(lower.as_str(), "gnome" | "zorin" | "pantheon") || lower.contains("gnome")
        });
        if matches_current {
            return true;
        }
    }

    if let Some(session) = desktop_session {
        let lower = session.trim().to_ascii_lowercase();
        if lower.contains("gnome") || lower.contains("zorin") || lower.contains("pantheon") {
            return true;
        }
    }

    false
}

/// Pure resolver for the Linux display backend based on override and desktop session env vars.
pub fn resolve_linux_display_backend(
    override_env: Option<&str>,
    xdg_session_type: Option<&str>,
    xdg_current_desktop: Option<&str>,
    desktop_session: Option<&str>,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
) -> LinuxDisplayBackend {
    let has_wayland = wayland_display.is_some_and(|v| !v.trim().is_empty());
    let has_x11 = x11_display.is_some_and(|v| !v.trim().is_empty());

    match override_env
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("x11") => {
            return if has_x11 {
                LinuxDisplayBackend::X11
            } else {
                LinuxDisplayBackend::Auto
            };
        }
        Some("wayland") => {
            return if has_wayland {
                LinuxDisplayBackend::Wayland
            } else {
                LinuxDisplayBackend::Auto
            };
        }
        _ => {}
    }

    let is_wayland_session =
        has_wayland || xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"));

    if is_wayland_session
        && has_x11
        && is_gnome_like_desktop(xdg_current_desktop, desktop_session)
    {
        LinuxDisplayBackend::X11
    } else {
        LinuxDisplayBackend::Auto
    }
}

/// Detect the preferred Linux display backend from process environment variables.
pub fn detect_linux_display_backend() -> LinuxDisplayBackend {
    let env_non_empty = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());

    let override_env = env_non_empty("LINE_NUX_DISPLAY_BACKEND");
    let xdg_session_type = env_non_empty("XDG_SESSION_TYPE");
    let xdg_current_desktop = env_non_empty("XDG_CURRENT_DESKTOP");
    let desktop_session = env_non_empty("DESKTOP_SESSION");
    let wayland_display =
        env_non_empty("WAYLAND_DISPLAY").or_else(|| env_non_empty("WAYLAND_SOCKET"));
    let x11_display = env_non_empty("DISPLAY");

    resolve_linux_display_backend(
        override_env.as_deref(),
        xdg_session_type.as_deref(),
        xdg_current_desktop.as_deref(),
        desktop_session.as_deref(),
        wayland_display.as_deref(),
        x11_display.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_dirs_and_private_permissions_work() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = AppPaths::from_base_dirs(
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("config"),
        );
        paths.ensure_dirs()?;

        assert!(paths.data_dir.is_dir());
        assert!(paths.cache_dir.is_dir());
        assert!(paths.config_dir.is_dir());
        assert!(paths.avatars_dir.is_dir());
        assert!(paths.images_dir.is_dir());
        assert!(paths.stickers_dir.is_dir());
        assert!(paths.files_dir.is_dir());
        assert_eq!(paths.session_path, paths.data_dir.join("session.json"));

        std::fs::write(&paths.session_path, "{}")?;
        set_private_permissions(&paths.session_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&paths.session_path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        Ok(())
    }

    #[test]
    fn parse_gsettings_string_handles_quotes_and_empty() {
        assert_eq!(
            parse_gsettings_string("'GoogleDot-Blue'\n"),
            Some("GoogleDot-Blue".to_string())
        );
        assert_eq!(
            parse_gsettings_string("  \"Yaru\"  "),
            Some("Yaru".to_string())
        );
        assert_eq!(
            parse_gsettings_string("Adwaita\n"),
            Some("Adwaita".to_string())
        );
        assert_eq!(parse_gsettings_string("''"), None);
        assert_eq!(parse_gsettings_string("\"   \""), None);
        assert_eq!(parse_gsettings_string("   \n"), None);
    }

    #[test]
    fn parse_gtk_ini_cursor_extracts_theme_and_size() {
        let ini = r#"
# GTK settings
[Settings]
gtk-theme-name=Yaru-dark
gtk-cursor-theme-name = 'GoogleDot-Blue'
gtk-cursor-theme-size = 32
"#;
        let (theme, size) = parse_gtk_ini_cursor(ini);
        assert_eq!(theme.as_deref(), Some("GoogleDot-Blue"));
        assert_eq!(size, Some(32));

        let partial = r#"
[Settings]
; commented out
; gtk-cursor-theme-name=Ignored
gtk-cursor-theme-name=Bibata-Modern-Classic
gtk-cursor-theme-size=invalid
"#;
        let (theme, size) = parse_gtk_ini_cursor(partial);
        assert_eq!(theme.as_deref(), Some("Bibata-Modern-Classic"));
        assert_eq!(size, None);

        let zero_size = "gtk-cursor-theme-size=0\n";
        let (theme, size) = parse_gtk_ini_cursor(zero_size);
        assert_eq!(theme, None);
        assert_eq!(size, None);
    }

    #[test]
    fn resolve_linux_display_backend_auto_detection_and_overrides() {
        assert_eq!(LinuxDisplayBackend::Auto.as_str(), "auto");
        assert_eq!(LinuxDisplayBackend::X11.as_str(), "x11");
        assert_eq!(LinuxDisplayBackend::Wayland.as_str(), "wayland");

        // Zorin GNOME Wayland + XWayland -> X11
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("zorin:GNOME"),
                Some("zorin"),
                Some("wayland-0"),
                Some(":1"),
            ),
            LinuxDisplayBackend::X11
        );

        // Ubuntu GNOME Wayland + XWayland -> X11
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("ubuntu:GNOME"),
                Some("ubuntu"),
                Some("wayland-0"),
                Some(":0"),
            ),
            LinuxDisplayBackend::X11
        );

        // GNOME Pure Wayland without DISPLAY -> Auto
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("GNOME"),
                Some("gnome"),
                Some("wayland-0"),
                None,
            ),
            LinuxDisplayBackend::Auto
        );

        // KDE Plasma Wayland + XWayland -> Auto
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("KDE"),
                Some("plasma"),
                Some("wayland-0"),
                Some(":1"),
            ),
            LinuxDisplayBackend::Auto
        );

        // Hyprland / sway / XFCE Wayland + XWayland -> Auto
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("Hyprland"),
                Some("hyprland"),
                Some("wayland-1"),
                Some(":0"),
            ),
            LinuxDisplayBackend::Auto
        );
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("sway"),
                Some("sway"),
                Some("wayland-1"),
                Some(":0"),
            ),
            LinuxDisplayBackend::Auto
        );
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("wayland"),
                Some("XFCE"),
                Some("xfce"),
                Some("wayland-0"),
                Some(":0"),
            ),
            LinuxDisplayBackend::Auto
        );

        // Native X11 session -> Auto
        assert_eq!(
            resolve_linux_display_backend(
                None,
                Some("x11"),
                Some("ubuntu:GNOME"),
                Some("ubuntu"),
                None,
                Some(":0"),
            ),
            LinuxDisplayBackend::Auto
        );

        // Explicit override wayland on zorin:GNOME -> Wayland
        assert_eq!(
            resolve_linux_display_backend(
                Some("wayland"),
                Some("wayland"),
                Some("zorin:GNOME"),
                Some("zorin"),
                Some("wayland-0"),
                Some(":1"),
            ),
            LinuxDisplayBackend::Wayland
        );

        // Explicit override x11 on KDE -> X11
        assert_eq!(
            resolve_linux_display_backend(
                Some("x11"),
                Some("wayland"),
                Some("KDE"),
                Some("plasma"),
                Some("wayland-0"),
                Some(":1"),
            ),
            LinuxDisplayBackend::X11
        );

        // Explicit override x11 when DISPLAY is missing -> Auto
        assert_eq!(
            resolve_linux_display_backend(
                Some("x11"),
                Some("wayland"),
                Some("KDE"),
                Some("plasma"),
                Some("wayland-0"),
                None,
            ),
            LinuxDisplayBackend::Auto
        );

        // Explicit override auto on zorin:GNOME Wayland + XWayland -> X11
        assert_eq!(
            resolve_linux_display_backend(
                Some("auto"),
                Some("wayland"),
                Some("zorin:GNOME"),
                Some("zorin"),
                Some("wayland-0"),
                Some(":1"),
            ),
            LinuxDisplayBackend::X11
        );
    }
}
