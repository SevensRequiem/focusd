use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use focus_core::{Unit, parse_cgroup};
use serde::{Deserialize, Serialize};

use crate::script::write_atomic;

/// systemd's "unset" for `CPUWeight` and `CPUQuotaPerSecUSec`.
pub const UNSET: u64 = u64::MAX;
pub const MAX_WEIGHT: u32 = 10_000;
/// A quota in usec per second: 1e6 cpus is far beyond any machine.
pub const MAX_QUOTA_USEC: u64 = 1_000_000_000_000;
const MAX_FILE_BYTES: u64 = 64 * 1024;
const FILE: &str = "managed.toml";

/// The two properties focusd manages. `None` is "unset".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Props {
    pub weight: Option<u32>,
    pub quota: Option<u64>,
}

impl Props {
    /// From raw systemd values, rejecting anything outside the valid ranges.
    #[must_use]
    pub fn from_wire(weight: u64, quota: u64) -> Option<Self> {
        let weight = match weight {
            UNSET => None,
            w => Some(
                u32::try_from(w)
                    .ok()
                    .filter(|w| (1..=MAX_WEIGHT).contains(w))?,
            ),
        };
        let quota = match quota {
            UNSET => None,
            q => Some((1..=MAX_QUOTA_USEC).contains(&q).then_some(q)?),
        };
        Some(Self { weight, quota })
    }

    #[must_use]
    pub fn wire(self) -> [(&'static str, u64); 2] {
        [
            ("CPUWeight", self.weight.map_or(UNSET, u64::from)),
            ("CPUQuotaPerSecUSec", self.quota.unwrap_or(UNSET)),
        ]
    }
}

impl fmt::Display for Props {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "weight {} quota {}",
            Val(self.weight.map(u64::from)),
            Val(self.quota)
        )
    }
}

/// A property value for logs: the number, or `unset`.
pub struct Val(pub Option<u64>);

impl fmt::Display for Val {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(v) => write!(f, "{v}"),
            None => f.write_str("unset"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub prop: &'static str,
    pub old: Option<u64>,
    pub new: Option<u64>,
}

impl Change {
    #[must_use]
    pub fn wire(&self) -> (&'static str, u64) {
        (self.prop, self.new.unwrap_or(UNSET))
    }
}

/// Differs from every valid value, so a diff against it lists both properties.
const UNKNOWN: Props = Props {
    weight: Some(0),
    quota: Some(0),
};

fn diff(cur: Props, target: Props) -> Vec<Change> {
    let mut v = Vec::new();
    if cur.weight != target.weight {
        v.push(Change {
            prop: "CPUWeight",
            old: cur.weight.map(u64::from),
            new: target.weight.map(u64::from),
        });
    }
    if cur.quota != target.quota {
        v.push(Change {
            prop: "CPUQuotaPerSecUSec",
            old: cur.quota,
            new: target.quota,
        });
    }
    v
}

#[derive(Debug, Clone)]
pub struct Entry {
    orig: Props,
    /// What focusd last set, or `None` when the unit's values are unknown (a
    /// leftover from a crash, or a call that may or may not have applied).
    cur: Option<Props>,
    reason: String,
}

/// The units focusd has changed, with the values they had before.
#[derive(Debug, Default)]
pub struct Managed {
    map: BTreeMap<String, Entry>,
    /// Crash leftovers whose unit isn't confirmed yet. They are not managed:
    /// nothing is written to them until a confirmation succeeds.
    leftovers: BTreeMap<String, Props>,
}

impl Managed {
    #[must_use]
    pub fn contains(&self, unit: &str) -> bool {
        self.map.contains_key(unit)
    }

    /// Moves `unit` towards `want`; a `None` field means its original value.
    /// `orig` is the unit's current values and is read only for an unmanaged
    /// unit. A unit that ends up at its originals leaves the set.
    pub fn update(
        &mut self,
        unit: &str,
        orig: Option<Props>,
        want: Props,
        reason: &str,
    ) -> Vec<Change> {
        if !self.map.contains_key(unit) {
            let Some(orig) = orig else { return Vec::new() };
            self.map.insert(
                unit.to_owned(),
                Entry {
                    orig,
                    cur: Some(orig),
                    reason: String::new(),
                },
            );
        }
        let Some(entry) = self.map.get_mut(unit) else {
            return Vec::new();
        };
        let target = Props {
            weight: want.weight.or(entry.orig.weight),
            quota: want.quota.or(entry.orig.quota),
        };
        let changes = diff(entry.cur.unwrap_or(UNKNOWN), target);
        entry.cur = Some(target);
        reason.clone_into(&mut entry.reason);
        if target == entry.orig {
            self.map.remove(unit);
        }
        changes
    }

    /// Drops a unit without restoring it (it's gone).
    pub fn forget(&mut self, unit: &str) -> bool {
        let leftover = self.leftovers.remove(unit).is_some();
        self.map.remove(unit).is_some() || leftover
    }

    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    /// What to restore, and what the crash-recovery file holds.
    #[must_use]
    pub fn originals(&self) -> Vec<(String, Props)> {
        self.map.iter().map(|(k, e)| (k.clone(), e.orig)).collect()
    }

    /// The unit's state, to hand back to `rollback` if applying a change fails.
    #[must_use]
    pub fn entry(&self, unit: &str) -> Option<Entry> {
        self.map.get(unit).cloned()
    }

    /// After a failed apply: puts the unit back to the state `entry` returned
    /// before the `update` (or, for a new unit, to `orig`), with its current
    /// values unknown. The call may have gone through, so the unit stays
    /// tracked and the next `update` re-sends everything.
    pub fn rollback(&mut self, unit: &str, entry: Option<Entry>, orig: Option<Props>) {
        let entry = entry.or_else(|| {
            orig.map(|orig| Entry {
                orig,
                cur: None,
                reason: String::new(),
            })
        });
        if let Some(mut e) = entry {
            e.cur = None;
            self.map.insert(unit.to_owned(), e);
        }
    }

    /// Notes a unit left over from a crash: it may still hold focusd's values.
    pub fn add_leftover(&mut self, unit: &str, orig: Props) {
        self.leftovers.insert(unit.to_owned(), orig);
    }

    #[must_use]
    pub fn leftover(&self, unit: &str) -> Option<Props> {
        self.leftovers.get(unit).copied()
    }

    pub fn drop_leftover(&mut self, unit: &str) {
        self.leftovers.remove(unit);
    }

    #[must_use]
    pub fn leftover_names(&self) -> Vec<String> {
        self.leftovers.keys().cloned().collect()
    }

    /// What `managed.toml` holds: the managed units and the pending leftovers.
    #[must_use]
    pub fn saved(&self) -> Vec<(String, Props)> {
        let mut all = self.leftovers.clone();
        all.extend(self.map.iter().map(|(k, e)| (k.clone(), e.orig)));
        all.into_iter().collect()
    }

    #[must_use]
    pub fn orig(&self, unit: &str) -> Option<Props> {
        self.map.get(unit).map(|e| e.orig)
    }

    /// `(unit, weight focusd set, reason)`; weight 0 means focusd only set a quota.
    #[must_use]
    pub fn status(&self) -> Vec<(String, u32, String)> {
        self.map
            .iter()
            .map(|(k, e)| {
                let w = match e.cur {
                    Some(c) if c.weight != e.orig.weight => c.weight.unwrap_or(0),
                    _ => 0,
                };
                (k.clone(), w, e.reason.clone())
            })
            .collect()
    }
}

/// A unit under the user's `app.slice` with this exact name, or `None`.
#[must_use]
pub fn unit_from_name(uid: u32, name: &str) -> Option<Unit> {
    parse_cgroup(
        &format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{name}\n"),
        uid,
    )
    .filter(|u| u.name() == name)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileUnit {
    name: String,
    weight: Option<u32>,
    quota: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, rename = "unit")]
    units: Vec<FileUnit>,
}

/// Parses a crash-recovery file. It's untrusted: every name must pass the
/// `app.slice` check and every value its range.
///
/// # Errors
/// Bad syntax, unknown keys, out-of-range values or a unit outside `app.slice`.
pub fn parse(text: &str, uid: u32) -> anyhow::Result<Vec<(String, Props)>> {
    let file: File = toml::from_str(text).context("parsing managed.toml")?;
    file.units
        .into_iter()
        .map(|u| {
            ensure!(
                unit_from_name(uid, &u.name).is_some(),
                "{:?} is not an app.slice unit",
                u.name
            );
            if let Some(w) = u.weight {
                ensure!((1..=MAX_WEIGHT).contains(&w), "weight {w} out of range");
            }
            if let Some(q) = u.quota {
                ensure!((1..=MAX_QUOTA_USEC).contains(&q), "quota {q} out of range");
            }
            Ok((
                u.name,
                Props {
                    weight: u.weight,
                    quota: u.quota,
                },
            ))
        })
        .collect()
}

#[must_use]
pub fn file_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("focusd").join(FILE)
}

/// Reads at most 64 KiB. A missing file is `None`.
///
/// # Errors
/// I/O errors, a non-regular or oversized file, or invalid contents.
pub fn load(path: &Path, uid: u32) -> anyhow::Result<Option<Vec<(String, Props)>>> {
    // O_NONBLOCK keeps open() on a FIFO from blocking; 0o4000 is its Linux value.
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(0o4000)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        bail!("managed.toml is not a regular file");
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_FILE_BYTES,
        "managed.toml is larger than {MAX_FILE_BYTES} bytes"
    );
    parse(&text, uid).map(Some)
}

/// Writes the set atomically, or removes the file when the set is empty.
///
/// # Errors
/// Any I/O or serialization failure.
pub fn save(runtime_dir: &Path, entries: &[(String, Props)]) -> anyhow::Result<()> {
    if entries.is_empty() {
        return match fs::remove_file(file_path(runtime_dir)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    let file = File {
        units: entries
            .iter()
            .map(|(name, p)| FileUnit {
                name: name.clone(),
                weight: p.weight,
                quota: p.quota,
            })
            .collect(),
    };
    write_atomic(runtime_dir, FILE, toml::to_string(&file)?.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const W400: Props = Props {
        weight: Some(400),
        quota: None,
    };

    #[test]
    fn new_unit_is_changed_then_restored_and_dropped() {
        let mut m = Managed::default();
        let orig = Props::default();
        let c = m.update("app-a.scope", Some(orig), W400, "focus");
        assert_eq!(
            c,
            vec![Change {
                prop: "CPUWeight",
                old: None,
                new: Some(400)
            }]
        );
        assert!(m.contains("app-a.scope"));
        assert_eq!(
            m.status(),
            vec![("app-a.scope".into(), 400, "focus".into())]
        );

        let c = m.update("app-a.scope", None, Props::default(), "");
        assert_eq!(c[0].new, None);
        assert_eq!(c[0].old, Some(400));
        assert!(!m.contains("app-a.scope"));
    }

    #[test]
    fn same_want_twice_is_a_no_op() {
        let mut m = Managed::default();
        m.update("app-a.scope", Some(Props::default()), W400, "focus");
        assert_eq!(m.update("app-a.scope", None, W400, "focus"), Vec::new());
    }

    #[test]
    fn restores_the_original_not_unset() {
        let mut m = Managed::default();
        let orig = Props {
            weight: Some(50),
            quota: Some(500_000),
        };
        let c = m.update("app-a.scope", Some(orig), W400, "focus");
        assert_eq!(c.len(), 1);
        let c = m.update("app-a.scope", None, Props::default(), "");
        assert_eq!(c[0].new, Some(50));
        assert_eq!(m.originals(), Vec::new());
    }

    #[test]
    fn weight_and_quota_move_independently() {
        let mut m = Managed::default();
        let both = Props {
            weight: Some(300),
            quota: Some(250_000),
        };
        assert_eq!(
            m.update("app-a.scope", Some(Props::default()), both, "x")
                .len(),
            2
        );
        let quota_only = Props {
            weight: None,
            quota: Some(250_000),
        };
        let c = m.update("app-a.scope", None, quota_only, "quota");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].prop, "CPUWeight");
        assert!(m.contains("app-a.scope"));
        assert_eq!(m.status()[0].1, 0);
    }

    #[test]
    fn unmanaged_without_originals_changes_nothing() {
        let mut m = Managed::default();
        assert_eq!(m.update("app-a.scope", None, W400, "focus"), Vec::new());
        assert!(!m.contains("app-a.scope"));
    }

    #[test]
    fn rollback_restores_the_state_before_update() {
        let mut m = Managed::default();
        m.update("app-a.scope", Some(Props::default()), W400, "focus");
        let before = m.entry("app-a.scope");
        m.update("app-a.scope", None, Props::default(), "");
        assert!(!m.contains("app-a.scope"));
        m.rollback("app-a.scope", before, None);
        assert_eq!(
            m.originals(),
            vec![("app-a.scope".into(), Props::default())]
        );
        assert_eq!(m.update("app-a.scope", None, Props::default(), "").len(), 2);
    }

    #[test]
    fn failed_new_unit_stays_tracked_and_resends() {
        let mut m = Managed::default();
        let orig = Props {
            weight: Some(50),
            quota: None,
        };
        let none = m.entry("app-b.scope");
        m.update("app-b.scope", Some(orig), W400, "focus");
        m.rollback("app-b.scope", none, Some(orig));
        assert_eq!(m.originals(), vec![("app-b.scope".into(), orig)]);
        assert_eq!(m.update("app-b.scope", None, W400, "focus").len(), 2);
        assert_eq!(m.update("app-b.scope", None, W400, "focus"), Vec::new());
    }

    #[test]
    fn leftovers_are_saved_but_not_managed() {
        let mut m = Managed::default();
        let orig = Props {
            weight: Some(50),
            quota: None,
        };
        m.add_leftover("app-a.scope", orig);
        m.update("app-b.scope", Some(Props::default()), W400, "focus");
        assert!(!m.contains("app-a.scope"));
        assert_eq!(m.orig("app-a.scope"), None);
        assert_eq!(
            m.originals(),
            vec![("app-b.scope".into(), Props::default())]
        );
        assert_eq!(
            m.saved(),
            vec![
                ("app-a.scope".into(), orig),
                ("app-b.scope".into(), Props::default())
            ]
        );
        assert_eq!(m.leftover("app-a.scope"), Some(orig));
        assert_eq!(m.leftover_names(), vec!["app-a.scope".to_owned()]);
        m.drop_leftover("app-a.scope");
        assert_eq!(m.saved().len(), 1);
        m.add_leftover("app-c.scope", orig);
        assert!(m.forget("app-c.scope"));
        assert_eq!(m.leftover("app-c.scope"), None);
    }

    #[test]
    fn forget_and_originals() {
        let mut m = Managed::default();
        m.update("app-a.scope", Some(Props::default()), W400, "focus");
        m.update("app-b.scope", Some(Props::default()), W400, "focus");
        assert!(m.forget("app-a.scope"));
        assert!(!m.forget("app-a.scope"));
        assert_eq!(m.originals().len(), 1);
        assert_eq!(m.names(), vec!["app-b.scope".to_owned()]);
    }

    #[test]
    fn wire_values() {
        assert_eq!(
            Props::default().wire(),
            [("CPUWeight", u64::MAX), ("CPUQuotaPerSecUSec", u64::MAX)]
        );
        assert_eq!(Props::from_wire(u64::MAX, u64::MAX), Some(Props::default()));
        assert_eq!(
            Props::from_wire(100, 500_000),
            Some(Props {
                weight: Some(100),
                quota: Some(500_000)
            })
        );
        assert_eq!(Props::from_wire(0, u64::MAX), None);
        assert_eq!(Props::from_wire(10_001, u64::MAX), None);
        assert_eq!(Props::from_wire(u64::MAX - 1, u64::MAX), None);
        assert_eq!(Props::from_wire(100, 0), None);
    }

    #[test]
    fn unit_names_must_be_app_slice_units() {
        assert!(unit_from_name(1000, "app-org.kde.konsole-4552.scope").is_some());
        assert!(unit_from_name(1000, "dbus.service").is_some());
        assert!(unit_from_name(1000, "a.slice/b.scope").is_none());
        assert!(unit_from_name(1000, "../x.scope").is_none());
        assert!(unit_from_name(1000, "x.timer").is_none());
        assert!(unit_from_name(1000, "").is_none());
    }

    #[test]
    fn parse_accepts_valid_file() {
        let t = "[[unit]]\nname = \"app-a.scope\"\nweight = 50\n\n[[unit]]\nname = \"app-b.service\"\nquota = 500000\n";
        let v = parse(t, 1000).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].1.weight, Some(50));
        assert_eq!(v[1].1.quota, Some(500_000));
        assert_eq!(parse("", 1000).unwrap(), Vec::new());
    }

    #[test]
    fn parse_rejects_bad_input() {
        for t in [
            "[[unit]]\nname = \"app-a.scope\"\nbogus = 1\n",
            "bogus = 1\n",
            "[[unit]]\nname = \"app-a.scope\"\nweight = 0\n",
            "[[unit]]\nname = \"app-a.scope\"\nweight = 10001\n",
            "[[unit]]\nname = \"app-a.scope\"\nweight = -1\n",
            "[[unit]]\nname = \"app-a.scope\"\nquota = 0\n",
            "[[unit]]\nname = \"app-a.scope\"\nquota = 9999999999999\n",
            "[[unit]]\nname = \"session-3.scope/../x\"\n",
            "[[unit]]\nname = \"sshd.timer\"\n",
            "[[unit]]\nweight = 5\n",
            "[[unit",
        ] {
            assert!(parse(t, 1000).is_err(), "{t}");
        }
    }

    #[test]
    fn save_load_roundtrip_and_limits() {
        let base = std::env::temp_dir().join(format!("focusd-managed-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let entries = vec![
            (
                "app-a.scope".to_owned(),
                Props {
                    weight: Some(50),
                    quota: Some(100_000),
                },
            ),
            ("app-b.service".to_owned(), Props::default()),
        ];
        save(&base, &entries).unwrap();
        let path = file_path(&base);
        assert_eq!(load(&path, 1000).unwrap().unwrap(), entries);

        fs::write(&path, "#".repeat(70 * 1024)).unwrap();
        assert!(load(&path, 1000).is_err());

        save(&base, &[]).unwrap();
        assert!(load(&path, 1000).unwrap().is_none());
        save(&base, &[]).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }
}
