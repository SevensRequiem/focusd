use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub const DEFAULT_WEIGHT: u32 = 100;
const MAX_WEIGHT: u32 = 10_000;
pub const MAX_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading rules: {0}")]
    Io(#[from] io::Error),
    #[error("rules file is larger than {MAX_FILE_BYTES} bytes")]
    TooLarge,
    #[error("rules path is not a regular file")]
    NotRegular,
    #[error("parsing rules: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("{what}: {field} = {value} is outside {min}..={max}")]
    Range {
        what: String,
        field: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
    #[error(
        "rule for {0:?}: allowed_cpus is not supported yet (cpuset is not delegated to the user manager)"
    )]
    AllowedCpus(String),
    #[error("rule {0}: app must not be empty")]
    EmptyApp(usize),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Focus {
    #[serde(default = "default_focus_weight")]
    weight: u32,
}

fn default_focus_weight() -> u32 {
    400
}

impl Default for Focus {
    fn default() -> Self {
        Self {
            weight: default_focus_weight(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Matches an app id exactly or as a prefix.
    pub app: String,
    /// Weight while focused.
    pub weight: Option<u32>,
    pub background_weight: Option<u32>,
    pub always_weight: Option<u32>,
    pub quota_percent: Option<u32>,
    #[serde(default)]
    pub never_boost: bool,
    allowed_cpus: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    focus: Focus,
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
}

fn check(what: &str, field: &'static str, value: u32, max: u32) -> Result<(), ConfigError> {
    if (1..=max).contains(&value) {
        return Ok(());
    }
    Err(ConfigError::Range {
        what: what.to_owned(),
        field,
        value,
        min: 1,
        max,
    })
}

impl Config {
    /// Parses and validates a rules file. `ncpus` bounds `quota_percent`.
    ///
    /// # Errors
    /// Any syntax, unknown key, range or unsupported-field problem.
    pub fn parse(text: &str, ncpus: u32) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(text)?;
        check("[focus]", "weight", cfg.focus.weight, MAX_WEIGHT)?;
        let max_quota = ncpus.saturating_mul(100);
        for (i, r) in cfg.rules.iter().enumerate() {
            if r.app.is_empty() {
                return Err(ConfigError::EmptyApp(i));
            }
            if r.allowed_cpus.is_some() {
                return Err(ConfigError::AllowedCpus(r.app.clone()));
            }
            let what = format!("rule {:?}", r.app);
            for (field, v) in [
                ("weight", r.weight),
                ("background_weight", r.background_weight),
                ("always_weight", r.always_weight),
            ] {
                if let Some(v) = v {
                    check(&what, field, v, MAX_WEIGHT)?;
                }
            }
            if let Some(q) = r.quota_percent {
                check(&what, "quota_percent", q, max_quota)?;
            }
        }
        Ok(cfg)
    }

    /// First rule whose `app` equals or prefixes `app_id`.
    #[must_use]
    pub fn rule_for(&self, app_id: &str) -> Option<&Rule> {
        self.rules.iter().find(|r| app_id.starts_with(&r.app))
    }

    /// The `CPUWeight` an app should have, given whether it has focus.
    #[must_use]
    pub fn weight_for(&self, app_id: &str, focused: bool) -> u32 {
        let Some(r) = self.rule_for(app_id) else {
            return if focused {
                self.focus.weight
            } else {
                DEFAULT_WEIGHT
            };
        };
        let background = r.background_weight.unwrap_or(DEFAULT_WEIGHT);
        if let Some(w) = r.always_weight {
            w
        } else if !focused || r.never_boost {
            background
        } else {
            r.weight.unwrap_or(self.focus.weight)
        }
    }
}

/// Reads at most 64 KiB from `path`. A missing file gives the default config.
///
/// # Errors
/// I/O errors other than not-found, an oversized file, or invalid contents.
pub fn load_config(path: &Path, ncpus: u32) -> Result<Config, ConfigError> {
    // O_NONBLOCK keeps open() on a FIFO from blocking forever and does nothing
    // for regular files. 0o4000 is its Linux value; libc isn't a dependency.
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(0o4000)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(ConfigError::NotRegular);
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(ConfigError::TooLarge);
    }
    Config::parse(&text, ncpus)
}

/// `$XDG_CONFIG_HOME/focusd/rules.toml`, falling back to `~/.config`.
/// Relative or empty values are ignored, as the XDG spec says.
#[must_use]
pub fn config_path() -> Option<PathBuf> {
    config_path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn config_path_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let abs = |v: OsString| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
    let base = xdg
        .and_then(abs)
        .or_else(|| home.and_then(abs).map(|h| h.join(".config")))?;
    Some(base.join("focusd/rules.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("focus-core-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SAMPLE: &str = r#"
[focus]
weight = 400

[[rule]]
app = "org.mozilla.firefox"
background_weight = 50

[[rule]]
app = "org.kde.konsole"
never_boost = true

[[rule]]
app = "com.valvesoftware.Steam"
always_weight = 1000

[[rule]]
app = "org.kde"
weight = 600
quota_percent = 200
"#;

    #[test]
    fn weights() {
        let c = Config::parse(SAMPLE, 24).unwrap();
        let cases = [
            ("org.mozilla.firefox", true, 400),
            ("org.mozilla.firefox", false, 50),
            ("org.kde.konsole", true, 100),
            ("org.kde.konsole", false, 100),
            ("com.valvesoftware.Steam", true, 1000),
            ("com.valvesoftware.Steam", false, 1000),
            ("org.kde.dolphin", true, 600),
            ("org.kde.dolphin", false, 100),
            ("other", true, 400),
            ("other", false, 100),
        ];
        for (id, focused, want) in cases {
            assert_eq!(c.weight_for(id, focused), want, "{id} focused={focused}");
        }
    }

    #[test]
    fn empty_file_is_default() {
        let c = Config::parse("", 4).unwrap();
        assert_eq!(c.weight_for("x", true), 400);
        assert_eq!(c.weight_for("x", false), 100);
    }

    #[test]
    fn rejections() {
        let cases = [
            ("[focus]\nweight = 0", "outside"),
            ("[focus]\nweight = 10001", "outside"),
            ("[focus]\nweight = -1", "parsing"),
            ("[focus]\nbogus = 1", "parsing"),
            ("bogus = 1", "parsing"),
            ("[[rule]]\napp = \"a\"\nbogus = 1", "parsing"),
            ("[[rule]]\nweight = 5", "parsing"),
            ("[[rule]]\napp = \"\"", "must not be empty"),
            ("[[rule]]\napp = \"a\"\nalways_weight = 0", "always_weight"),
            (
                "[[rule]]\napp = \"a\"\nbackground_weight = 20000",
                "background_weight",
            ),
            ("[[rule]]\napp = \"a\"\nquota_percent = 0", "quota_percent"),
            (
                "[[rule]]\napp = \"a\"\nquota_percent = 401",
                "quota_percent",
            ),
            (
                "[[rule]]\napp = \"a\"\nallowed_cpus = \"0-3\"",
                "allowed_cpus",
            ),
            ("[[rule]]\napp = \"a\"\nnever_boost = 1", "parsing"),
            ("not toml [", "parsing"),
        ];
        for (text, want) in cases {
            let err = Config::parse(text, 4).unwrap_err().to_string();
            assert!(err.contains(want), "{text:?}: {err}");
        }
    }

    #[test]
    fn weight_boundaries() {
        let fields = [
            "[focus]\nweight",
            "[[rule]]\napp = \"a\"\nweight",
            "[[rule]]\napp = \"a\"\nbackground_weight",
            "[[rule]]\napp = \"a\"\nalways_weight",
            "[[rule]]\napp = \"a\"\nquota_percent",
        ];
        for f in fields {
            let max = if f.ends_with("quota_percent") {
                400
            } else {
                10_000
            };
            for v in [1_u64, max] {
                assert!(Config::parse(&format!("{f} = {v}"), 4).is_ok(), "{f} {v}");
            }
            for v in [0_u64, max + 1, u64::from(u32::MAX), u64::from(u32::MAX) + 1] {
                assert!(Config::parse(&format!("{f} = {v}"), 4).is_err(), "{f} {v}");
            }
        }
    }

    #[test]
    fn quota_bound_scales_with_cpus() {
        let t = "[[rule]]\napp = \"a\"\nquota_percent = 400";
        assert!(Config::parse(t, 4).is_ok());
        assert!(Config::parse(t, 3).is_err());
    }

    #[test]
    fn load_limits() {
        let tmp = TempDir::new("limits");
        let dir = &tmp.0;
        let big = dir.join("big.toml");
        std::fs::write(&big, "#".repeat(70_000)).unwrap();
        assert!(matches!(load_config(&big, 4), Err(ConfigError::TooLarge)));
        let ok = dir.join("ok.toml");
        std::fs::write(&ok, SAMPLE).unwrap();
        assert_eq!(load_config(&ok, 24).unwrap().rules.len(), 4);
        let at_cap = dir.join("at_cap.toml");
        std::fs::write(&at_cap, "#".repeat(65_536)).unwrap();
        assert!(load_config(&at_cap, 4).is_ok());
        let over = dir.join("over.toml");
        std::fs::write(&over, "#".repeat(65_537)).unwrap();
        assert!(matches!(load_config(&over, 4), Err(ConfigError::TooLarge)));
        assert!(
            load_config(&dir.join("missing.toml"), 4)
                .unwrap()
                .rules
                .is_empty()
        );
    }

    #[test]
    fn load_rejects_fifo_without_blocking() {
        let tmp = TempDir::new("fifo");
        let fifo = tmp.0.join("rules.toml");
        let status = std::process::Command::new("mkfifo")
            .arg("--")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(matches!(
            load_config(&fifo, 4),
            Err(ConfigError::NotRegular)
        ));
    }

    #[test]
    fn config_paths() {
        let s = |v: &str| Some(OsString::from(v));
        let cases = [
            (s("/x"), s("/home/u"), Some("/x/focusd/rules.toml")),
            (
                None,
                s("/home/u"),
                Some("/home/u/.config/focusd/rules.toml"),
            ),
            (
                s(""),
                s("/home/u"),
                Some("/home/u/.config/focusd/rules.toml"),
            ),
            (
                s("rel"),
                s("/home/u"),
                Some("/home/u/.config/focusd/rules.toml"),
            ),
            (None, s("rel"), None),
            (None, None, None),
        ];
        for (xdg, home, want) in cases {
            let got = config_path_from(xdg.clone(), home.clone());
            assert_eq!(got.as_deref(), want.map(Path::new), "{xdg:?} {home:?}");
        }
    }
}
