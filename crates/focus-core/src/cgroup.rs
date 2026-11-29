#![expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "unit suffixes are exact, case-sensitive systemd types, not file extensions"
)]

use std::{fs, io, os::unix::fs::MetadataExt};

const NAME_MAX: usize = 255;

/// A systemd unit that passed the `app.slice` trust check.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Unit(String);

impl Unit {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.0
    }

    /// `app-org.kde.konsole-4552.scope` gives `org.kde.konsole`.
    #[must_use]
    pub fn app_id(&self) -> String {
        let name = self.0.as_str();
        let name = name.strip_prefix("app-").unwrap_or(name);
        let stem = if let Some(s) = name.strip_suffix(".service") {
            s.rsplit_once('@').map_or(s, |(id, _)| id)
        } else {
            let s = name.strip_suffix(".scope").unwrap_or(name);
            match s.rsplit_once('-') {
                Some((id, pid)) if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => id,
                _ => s,
            }
        };
        unescape(stem)
    }
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(hex) = b.get(i + 2..i + 4)
            && hex.iter().all(u8::is_ascii_hexdigit)
            && let Ok(v) = u8::from_str_radix(&String::from_utf8_lossy(hex), 16)
        {
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn valid_component(c: &str) -> bool {
    !c.is_empty()
        && c.len() <= NAME_MAX
        && !c.starts_with('.')
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":_.\\@-".contains(&b))
}

/// Parses the contents of `/proc/<pid>/cgroup`. Accepts only a unit under
/// `user.slice/user-<uid>.slice/user@<uid>.service/app.slice/`, optionally
/// inside nested `.slice` components.
#[must_use]
pub fn parse_cgroup(contents: &str, uid: u32) -> Option<Unit> {
    let path = contents
        .lines()
        .find_map(|l| l.strip_prefix("0::"))?
        .strip_prefix('/')?;
    let mut parts = path.split('/');
    if parts.next()? != "user.slice"
        || parts.next()? != format!("user-{uid}.slice")
        || parts.next()? != format!("user@{uid}.service")
        || parts.next()? != "app.slice"
    {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let (unit, slices) = rest.split_last()?;
    let ok = rest.iter().all(|c| valid_component(c))
        && slices.iter().all(|s| s.ends_with(".slice"))
        && (unit.ends_with(".service") || unit.ends_with(".scope"));
    ok.then(|| Unit((*unit).to_owned()))
}

/// Reads `/proc/<pid>/cgroup`. A vanished process or unreadable file is `None`.
#[must_use]
pub fn unit_for_pid(pid: u32, uid: u32) -> Option<Unit> {
    let contents = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_cgroup(&contents, uid)
}

/// The uid of this process, from the owner of `/proc/self`.
///
/// # Errors
/// Fails if `/proc/self` can't be read.
pub fn current_uid() -> io::Result<u32> {
    Ok(fs::metadata("/proc/self")?.uid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const BASE: &str = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/";

    #[test]
    fn parse_table() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "app-org.kde.konsole-4552.scope",
                Some("app-org.kde.konsole-4552.scope"),
            ),
            (
                "app-firefox@0123abcd.service",
                Some("app-firefox@0123abcd.service"),
            ),
            ("app-x.slice/app-x-1.scope", Some("app-x-1.scope")),
            ("app-x.slice/sub/app-x-1.scope", None),
            ("app-x.service/inner", None),
            ("app-x.service/inner.scope", None),
            ("foo.slice", None),
            ("..", None),
            (".scope", None),
            ("../app-x.scope", None),
            ("app-x.scope ", None),
            ("app-x y.scope", None),
            ("", None),
        ];
        for (tail, want) in cases {
            let got = parse_cgroup(&format!("{BASE}{tail}\n"), 1000);
            assert_eq!(got.as_ref().map(Unit::name), *want, "tail {tail:?}");
        }
    }

    #[test]
    fn parse_rejects_wrong_paths() {
        let cases = [
            "0::/user.slice/user-1000.slice/user@1000.service/session.slice/app-x.scope",
            "0::/user.slice/user-1001.slice/user@1001.service/app.slice/app-x.scope",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/../app-x.scope",
            "0::/user.slice/user-1000.slice/session-3.scope",
            "0::/system.slice/foo.service",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-x.scope (deleted)",
            "0::user.slice/user-1000.slice/user@1000.service/app.slice/app-x.scope",
            "1:name=systemd:/user.slice/user-1000.slice/user@1000.service/app.slice/app-x.scope",
            "0::/user.slice/user-01000.slice/user@1000.service/app.slice/app-x.scope",
            "",
        ];
        for c in cases {
            assert_eq!(parse_cgroup(c, 1000), None, "{c:?}");
        }
    }

    #[test]
    fn parse_finds_line_among_others() {
        let c = format!("1:cpu:/foo\n{BASE}app-a-1.scope\n");
        assert!(parse_cgroup(&c, 1000).is_some());
    }

    #[test]
    fn app_id_table() {
        let cases = [
            ("app-org.kde.konsole-4552.scope", "org.kde.konsole"),
            (
                "app-org.mozilla.firefox@0a1b2c3d.service",
                "org.mozilla.firefox",
            ),
            ("app-steam.service", "steam"),
            ("app-my\\x2dapp-12.scope", "my-app"),
            ("app-my\\x2dapp@abc.service", "my-app"),
            ("app-foo-bar.scope", "foo-bar"),
            ("app-foo-1.5.scope", "foo-1.5"),
            ("dbus-:1.2-org.x@0.service", "dbus-:1.2-org.x"),
            ("app-bad\\xzz-1.scope", "bad\\xzz"),
            ("app-trunc\\x2-1.scope", "trunc\\x2"),
            ("app-x\\x2b+-1.scope", "x++"),
        ];
        for (unit, want) in cases {
            assert_eq!(Unit(unit.to_owned()).app_id(), want, "{unit}");
        }
    }

    proptest! {
        #[test]
        fn never_panics_and_only_accepts_app_units(s in "\\PC{0,200}", uid in any::<u32>()) {
            if let Some(u) = parse_cgroup(&s, uid) {
                let prefix = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/");
                prop_assert!(s.contains(&prefix));
                prop_assert!(u.name().ends_with(".service") || u.name().ends_with(".scope"));
                prop_assert!(!u.name().contains('/') && !u.name().starts_with('.'));
            }
        }

        #[test]
        fn accepts_generated_units(id in "[a-zA-Z0-9._]{1,40}", pid in 1u32.., uid in any::<u32>()) {
            let s = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/app-x{id}-{pid}.scope\n");
            let u = parse_cgroup(&s, uid);
            prop_assert!(u.is_some());
            prop_assert_eq!(u.unwrap().app_id(), format!("x{id}"));
            prop_assert_eq!(parse_cgroup(&s, uid.wrapping_add(1)), None);
        }

        #[test]
        fn app_id_never_panics(s in "\\PC{0,100}") {
            let _ = Unit(s).app_id();
        }
    }
}
