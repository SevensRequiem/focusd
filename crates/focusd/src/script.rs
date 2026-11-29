use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const SCRIPT: &str = include_str!("../../../kwin/focusd.js");

/// Writes the embedded `KWin` script to `<runtime_dir>/focusd/focusd.js`.
///
/// # Errors
/// Fails if the directory or file can't be created.
pub fn write_script(runtime_dir: &Path) -> io::Result<PathBuf> {
    write_atomic(runtime_dir, "focusd.js", SCRIPT.as_bytes())
}

/// Atomically replaces `<runtime_dir>/focusd/<name>` (dir 0700, file 0600).
///
/// # Errors
/// Fails if the directory or file can't be created.
pub fn write_atomic(runtime_dir: &Path, name: &str, contents: &[u8]) -> io::Result<PathBuf> {
    let dir = runtime_dir.join("focusd");
    DirBuilder::new().mode(0o700).recursive(true).create(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(contents)?;
    f.sync_all()?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

/// `$XDG_RUNTIME_DIR`, which must be absolute.
#[must_use]
pub fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_private_dir_and_replaces_file() {
        let base = std::env::temp_dir().join(format!("focusd-test-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let p = write_script(&base).unwrap();
        fs::write(base.join("focusd/focusd.js.tmp"), "stale").unwrap();
        let p2 = write_script(&base).unwrap();
        assert_eq!(p, p2);
        assert_eq!(fs::read_to_string(&p).unwrap(), SCRIPT);
        let dir_mode = fs::metadata(base.join("focusd"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let file_mode = fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
        assert!(!base.join("focusd/focusd.js.tmp").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn script_reports_current_focus() {
        assert!(SCRIPT.contains("workspace.windowActivated.connect"));
        assert!(SCRIPT.contains("workspace.activeWindow"));
    }
}
