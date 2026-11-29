#![expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "unit suffixes are exact, case-sensitive systemd types, not file extensions"
)]

use std::{fs, io, os::unix::fs::MetadataExt};

const NAME_MAX: usize = 255;

/// A unit found under the `app.slice` cgroup path. The name alone is not
/// trusted: systemd resolves it across every unit of the user manager, so
/// before any property change the unit's `ControlGroup` must equal
/// [`Unit::cgroup`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Unit {
    name: String,
    cgroup: String,
}

impl Unit {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The validated cgroup path of the unit, from the cgroup root, without
    /// any sub-cgroups the app made inside it.
    #[must_use]
    pub fn cgroup(&self) -> &str {
        &self.cgroup
    }

    /// `app-org.kde.konsole-4552.scope` gives `org.kde.konsole`. The XDG scheme
    /// is `app[-<launcher>]-<id>[-<random>].scope` or
    /// `app[-<launcher>]-<id>[@<random>].service`, with a literal `-` in an id
    /// escaped as `\x2d`. After dropping the random part the id is the last
    /// `-` field, so a launcher such as `flatpak` is dropped.
    #[must_use]
    pub fn app_id(&self) -> String {
        let (rest, is_app) = self
            .name
            .strip_prefix("app-")
            .map_or((self.name.as_str(), false), |n| (n, true));
        let stem = if let Some(s) = rest.strip_suffix(".service") {
            s.rsplit_once('@').map_or(s, |(id, _)| id)
        } else {
            let s = rest.strip_suffix(".scope").unwrap_or(rest);
            match s.rsplit_once('-') {
                Some((id, pid)) if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => id,
                _ => s,
            }
        };
        let id = if is_app {
            stem.rsplit_once('-').map_or(stem, |(_, id)| id)
        } else {
            stem
        };
        unescape(id)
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
/// inside nested `.slice` components. Sub-cgroups below the unit are allowed
/// (apps create them in their delegated subtree) and resolve to the unit.
#[must_use]
pub fn parse_cgroup(contents: &str, uid: u32) -> Option<Unit> {
    let path = contents
        .split('\n')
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
    let slices = rest.iter().take_while(|c| c.ends_with(".slice")).count();
    let unit = rest.get(slices)?;
    let ok = rest[..=slices].iter().all(|c| valid_component(c))
        && (unit.ends_with(".service") || unit.ends_with(".scope"))
        && rest[slices + 1..]
            .iter()
            .all(|c| !matches!(*c, "" | "." | ".."));
    ok.then(|| Unit {
        name: (*unit).to_owned(),
        cgroup: format!(
            "/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{}",
            rest[..=slices].join("/")
        ),
    })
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

    fn unit_named(name: &str) -> Unit {
        Unit {
            name: name.to_owned(),
            cgroup: String::new(),
        }
    }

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
            ("app-x.service/inner", Some("app-x.service")),
            ("app-x.service/inner.scope", Some("app-x.service")),
            (
                "app-org.kde.konsole-4552.scope/main.scope",
                Some("app-org.kde.konsole-4552.scope"),
            ),
            (
                "app-org.kde.konsole-4552.scope/tab(2076700).scope",
                Some("app-org.kde.konsole-4552.scope"),
            ),
            ("app-x.scope/a//b", None),
            ("app-x.scope/..", None),
            ("app-x.scope\r", None),
            ("x.slice/pipewire.service\r", None),
            ("app-x.slice", None),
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
    fn parse_keeps_full_path() {
        let c = format!("{BASE}app-x.slice/app-x-1.scope/sub.scope\n");
        let u = parse_cgroup(&c, 1000).unwrap();
        assert_eq!(
            u.cgroup(),
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-x.slice/app-x-1.scope"
        );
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
            ("app-foo-bar.scope", "bar"),
            ("app-gnome-org.gnome.Foo.service", "org.gnome.Foo"),
            (
                "app-flatpak-org.mozilla.firefox-1234.scope",
                "org.mozilla.firefox",
            ),
            (
                "app-gnome-org.gnome.Nautilus-99.scope",
                "org.gnome.Nautilus",
            ),
            ("app-flatpak-my\\x2dapp-1.scope", "my-app"),
            ("app-flatpak-org.x@ab.service", "org.x"),
            ("app-foo-1.5.scope", "1.5"),
            ("dbus-:1.2-org.x@0.service", "dbus-:1.2-org.x"),
            ("app-bad\\xzz-1.scope", "bad\\xzz"),
            ("app-trunc\\x2-1.scope", "trunc\\x2"),
            ("app-x\\x2b+-1.scope", "x++"),
        ];
        for (unit, want) in cases {
            assert_eq!(unit_named(unit).app_id(), want, "{unit}");
        }
    }

    fn root(uid: u32) -> String {
        format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/")
    }

    proptest! {
        #[test]
        fn structured_paths_accepted_iff_tail_is_sane(
            slices in prop::collection::vec("app-[a-z]{1,8}\\.slice", 0..=2),
            unit in "app-[a-z.]{1,12}(-[0-9]{1,6}\\.scope|@[0-9a-f]{1,32}\\.service)",
            tail in prop::collection::vec("[^/\n]{0,20}", 0..=3),
            uid in any::<u32>(),
        ) {
            let mut path = slices.clone();
            path.push(unit.clone());
            let want = format!("{}{}", root(uid), path.join("/"));
            path.extend(tail.iter().cloned());
            let s = format!("0::{}{}\n", root(uid), path.join("/"));
            let sane = tail.iter().all(|c| !matches!(c.as_str(), "" | "." | ".."));
            let got = parse_cgroup(&s, uid);
            prop_assert_eq!(got.is_some(), sane);
            if let Some(u) = got {
                prop_assert_eq!(u.name(), unit.as_str());
                prop_assert_eq!(u.cgroup(), want);
            }
        }

        #[test]
        fn injected_junk_in_slice_or_unit_is_rejected(
            slices in prop::collection::vec("app-[a-z]{1,8}\\.slice", 0..=2),
            unit in "app-[a-z.]{1,12}(-[0-9]{1,6}\\.scope|@[0-9a-f]{1,32}\\.service)",
            target in 0usize..3,
            pos in 0usize..64,
            junk in prop_oneof![Just('\r'), Just(' ')],
            uid in any::<u32>(),
        ) {
            let mut path = slices;
            path.push(unit);
            let i = target % path.len();
            let at = pos % (path[i].len() + 1);
            path[i].insert(at, junk);
            let s = format!("0::{}{}\n", root(uid), path.join("/"));
            prop_assert_eq!(parse_cgroup(&s, uid), None);
        }

        #[test]
        fn never_panics_and_only_accepts_app_units(
            suffix in "[a-z0-9.()/ \\\\\r\t@:_-]{0,60}",
            tail in "\\PC{0,60}",
            uid in any::<u32>(),
        ) {
            let prefix = format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/");
            for s in [format!("{prefix}{suffix}\n"), format!("{prefix}{suffix}"), tail] {
                if let Some(u) = parse_cgroup(&s, uid) {
                    prop_assert!(s.contains(&prefix));
                    let name = u.name();
                    prop_assert!(name.ends_with(".service") || name.ends_with(".scope"));
                    prop_assert!(valid_component(name));
                    prop_assert!(!u.cgroup().contains(['\r', '\n']));
                    prop_assert!(u.cgroup().ends_with(name));
                    prop_assert!(u.cgroup().starts_with(&prefix[3..prefix.len() - 1]));
                }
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
            let _ = unit_named(&s).app_id();
        }
    }
}
