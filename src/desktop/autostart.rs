use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const MARKER: &str = "X-LINE-NUX-Managed=true";

fn path() -> Result<PathBuf> {
    let dirs = directories::BaseDirs::new().context("ไม่พบโฟลเดอร์ตั้งค่า XDG")?;
    Ok(dirs.config_dir().join("autostart/line-nux.desktop"))
}

pub(super) fn enabled() -> bool {
    path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .is_some_and(|s| s.lines().any(|l| l == MARKER))
}

pub(super) fn set(enabled: bool) -> Result<()> {
    write_entry(&path()?, &std::env::current_exe()?, enabled)
}

fn format_entry(exe: &Path) -> Result<(String, String)> {
    let path = exe.to_str().context("ชื่อไฟล์โปรแกรมไม่ใช่ UTF-8")?;
    ensure!(
        exe.is_absolute() && !path.contains(['\n', '\r', '\t']),
        "พาธโปรแกรมไม่ถูกต้อง"
    );
    // Desktop entry backslash escaping is applied before Exec argument quoting.
    let escaped = path
        .replace('\\', r"\\\\")
        .replace('"', r#"\\""#)
        .replace('$', r"\\$")
        .replace('`', r"\\`")
        .replace('%', "%%");
    let exec_line = format!("Exec=\"{escaped}\"");
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=LINE_NUX\n{exec_line}\nIcon=line-nux\nTerminal=false\n{MARKER}\n"
    );
    Ok((exec_line, entry))
}

fn write_entry(file: &Path, exe: &Path, enabled: bool) -> Result<()> {
    let existing = match fs::read_to_string(file) {
        Ok(old) => {
            ensure!(
                old.lines().any(|s| s == MARKER),
                "มีไฟล์เริ่มต้นที่ผู้ใช้สร้างเองอยู่แล้ว"
            );
            if !enabled {
                fs::remove_file(file)?;
                return Ok(());
            }
            Some(old)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if !enabled {
        return Ok(());
    }
    let (exec_line, entry) = format_entry(exe)?;
    if let Some(old) = existing {
        if old.lines().any(|line| line == exec_line) {
            return Ok(());
        }
    }
    let dir = file.parent().context("missing autostart directory")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(entry.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(file).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn autostart_only_manages_its_own_entry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("autostart/line-nux.desktop");
        let exe = Path::new("/tmp/LINE app/100%/line-nux");
        write_entry(&file, exe, true)?;
        assert!(fs::read_to_string(&file)?.contains("Exec=\"/tmp/LINE app/100%%/line-nux\""));
        write_entry(&file, exe, false)?;
        assert!(!file.exists());
        fs::write(&file, "custom")?;
        for enable in [true, false] {
            assert!(write_entry(&file, exe, enable).is_err());
        }
        assert_eq!(fs::read_to_string(file)?, "custom");
        Ok(())
    }

    #[test]
    fn autostart_rejects_tab_and_updates_moved_binary() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("autostart/line-nux.desktop");
        assert!(write_entry(&file, Path::new("/tmp/bad\tpath/line-nux"), true).is_err());
        assert!(!file.exists());

        let old_exe = Path::new("/opt/old/line-nux");
        let new_exe = Path::new("/opt/new/line-nux");
        write_entry(&file, old_exe, true)?;
        assert!(fs::read_to_string(&file)?.contains("Exec=\"/opt/old/line-nux\""));

        write_entry(&file, new_exe, true)?;
        let updated = fs::read_to_string(&file)?;
        assert!(updated.contains("Exec=\"/opt/new/line-nux\""));
        assert!(!updated.contains("/opt/old/line-nux"));
        Ok(())
    }
}
