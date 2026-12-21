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

fn write_entry(file: &Path, exe: &Path, enabled: bool) -> Result<()> {
    match fs::read_to_string(file) {
        Ok(old) => {
            ensure!(
                old.lines().any(|s| s == MARKER),
                "มีไฟล์เริ่มต้นที่ผู้ใช้สร้างเองอยู่แล้ว"
            );
            if !enabled {
                fs::remove_file(file)?;
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if !enabled {
        return Ok(());
    }
    let path = exe.to_str().context("ชื่อไฟล์โปรแกรมไม่ใช่ UTF-8")?;
    ensure!(
        exe.is_absolute() && !path.contains(['\n', '\r']),
        "พาธโปรแกรมไม่ถูกต้อง"
    );
    // Desktop entry backslash escaping is applied before Exec argument quoting.
    let escaped = path
        .replace('\\', r"\\\\")
        .replace('"', r#"\\""#)
        .replace('$', r"\\$")
        .replace('`', r"\\`")
        .replace('%', "%%");
    let entry=format!("[Desktop Entry]\nType=Application\nName=LINE_NUX\nExec=\"{escaped}\"\nIcon=line-nux\nTerminal=false\n{MARKER}\n");
    fs::create_dir_all(file.parent().context("missing autostart directory")?)?;
    let mut output = fs::File::create_new(file)?;
    if let Err(e) = output.write_all(entry.as_bytes()) {
        let _ = fs::remove_file(file);
        return Err(e.into());
    }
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
}
