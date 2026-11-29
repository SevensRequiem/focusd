use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use focus_core::{Config, MAX_FILE_BYTES};

/// The same checks focusd applies on `Reload()`: size cap first, then the parser.
///
/// # Errors
/// The message to show next to the editor.
pub fn validate(text: &str, ncpus: u32) -> Result<(), String> {
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("rules are larger than {MAX_FILE_BYTES} bytes"));
    }
    Config::parse(text, ncpus)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Reads at most the size cap. A missing file is an empty editor.
pub fn load(path: &Path) -> io::Result<String> {
    // O_NONBLOCK (0o4000 on Linux) keeps open() on a FIFO from hanging the task.
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(0o4000)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("rules.toml is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other(format!(
            "rules.toml is larger than {MAX_FILE_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "rules.toml is not valid UTF-8"))
}

/// Validates, then writes through a temp file in the same directory and a
/// rename, so focusd never reads half a file. The directory is created 0700
/// and the file is 0600.
pub fn save(path: &Path, text: &str, ncpus: u32) -> Result<(), String> {
    validate(text, ncpus)?;
    write_atomic(path, text).map_err(|e| format!("saving {}: {e}", path.display()))
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("rules path has no directory"))?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp = dir.join(format!(".rules.toml.{}.tmp", std::process::id()));
    let write = || -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::PathBuf;

    const GOOD: &str =
        "[focus]\nweight = 400\n[[rule]]\napp = \"org.kde.konsole\"\nnever_boost = true\n";

    // A non-recursive 0700 create fails on a directory planted by another user,
    // so the tests never write through someone else's symlinks.
    struct Scratch(PathBuf);

    impl Scratch {
        fn join(&self, p: &str) -> PathBuf {
            self.0.join(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("focus-gui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn valid_rules_pass_and_empty_is_default() {
        assert!(validate(GOOD, 8).is_ok());
        assert!(validate("", 8).is_ok());
    }

    #[test]
    fn invalid_rules_are_rejected_with_a_message() {
        for bad in [
            "[focus]\nweight = 0\n",
            "[focus]\nweight = 20000\n",
            "[focus]\nnope = 1\n",
            "[[rule]]\napp = \"\"\n",
            "[[rule]]\napp = \"x\"\nquota_percent = 900\n",
            "[[rule]]\napp = \"x\"\nallowed_cpus = \"0-3\"\n",
            "not toml [",
        ] {
            assert!(!validate(bad, 8).unwrap_err().is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn oversize_rules_are_rejected() {
        let big = "#".repeat(usize::try_from(MAX_FILE_BYTES).unwrap() + 1);
        assert!(validate(&big, 8).unwrap_err().contains("larger"));
        assert!(validate(&big[1..], 8).is_ok());
    }

    #[test]
    fn invalid_text_is_not_written() {
        let dir = scratch("invalid");
        let path = dir.join("focusd/rules.toml");
        assert!(save(&path, "[focus]\nweight = 0\n", 8).is_err());
        assert!(!dir.join("focusd").exists());
    }

    #[test]
    fn save_creates_private_dir_and_file_and_replaces() {
        let dir = scratch("save");
        let path = dir.join("focusd/rules.toml");
        save(&path, GOOD, 8).unwrap();
        assert_eq!(load(&path).unwrap(), GOOD);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        save(&path, "", 8).unwrap();
        assert_eq!(load(&path).unwrap(), "");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn fifo_is_rejected_without_blocking() {
        let dir = scratch("fifo");
        let fifo = dir.join("rules.toml");
        let status = std::process::Command::new("mkfifo")
            .arg("--")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(load(&fifo).is_err());
    }

    #[test]
    fn unreadable_content_is_an_error_not_an_empty_editor() {
        let dir = scratch("badcontent");
        let path = dir.join("rules.toml");
        let cap = usize::try_from(MAX_FILE_BYTES).unwrap();

        fs::write(&path, [b'#', 0xff, b'\n']).unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("UTF-8"));

        let mut multibyte = "#".repeat(cap - 1);
        multibyte.push('\u{e9}');
        multibyte.push('\u{e9}');
        fs::write(&path, &multibyte).unwrap();
        assert!(load(&path).unwrap_err().to_string().contains("larger than"));

        fs::write(&path, "#".repeat(cap)).unwrap();
        assert_eq!(load(&path).unwrap().len(), cap);
    }

    #[test]
    fn missing_file_loads_empty() {
        assert_eq!(load(&scratch("missing").join("rules.toml")).unwrap(), "");
    }
}
