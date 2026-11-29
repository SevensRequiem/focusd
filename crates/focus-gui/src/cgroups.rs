use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use focus_core::{Unit, parse_cgroup};

const ROOT: &str = "/sys/fs/cgroup";
const MAX_UNITS: usize = 4096;
const MAX_STAT_BYTES: u64 = 8 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct UnitRow {
    pub name: String,
    pub app_id: String,
    /// Share of the whole machine over the last sample, `None` until a second
    /// reading exists or after a counter reset.
    pub cpu: Option<f64>,
}

/// CPU use as a percentage of all cores over `elapsed`. A counter that went
/// backwards (the unit restarted under the same name) or no elapsed time gives
/// `None`.
#[must_use]
pub fn cpu_percent(prev_usec: u64, cur_usec: u64, elapsed: Duration, ncpus: u32) -> Option<f64> {
    let used = cur_usec.checked_sub(prev_usec)?;
    let wall = elapsed.as_micros();
    if wall == 0 || ncpus == 0 {
        return None;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a percentage needs no more precision"
    )]
    Some(used as f64 * 100.0 / (wall as f64 * f64::from(ncpus)))
}

#[must_use]
pub fn parse_usage_usec(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

/// A directory entry of `app.slice` as a trusted unit, through the same check
/// focusd applies to `/proc/<pid>/cgroup`.
#[must_use]
pub fn unit_from_entry(name: &str, uid: u32) -> Option<Unit> {
    parse_cgroup(
        &format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{name}\n"),
        uid,
    )
}

fn app_slice(root: &Path, uid: u32) -> PathBuf {
    root.join(format!(
        "user.slice/user-{uid}.slice/user@{uid}.service/app.slice"
    ))
}

fn list_units(root: &Path, uid: u32) -> Vec<Unit> {
    let Ok(dir) = fs::read_dir(app_slice(root, uid)) else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| unit_from_entry(e.file_name().to_str()?, uid))
        .take(MAX_UNITS)
        .collect()
}

fn read_usage(root: &Path, unit: &Unit) -> Option<u64> {
    let path = root
        .join(unit.cgroup().trim_start_matches('/'))
        .join("cpu.stat");
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_STAT_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    parse_usage_usec(&text)
}

/// Replaces `prev` with `current` and returns each unit's percentage.
/// Units that vanished drop out, new ones start without a percentage.
pub fn update(
    prev: &mut HashMap<String, u64>,
    current: &[(String, Option<u64>)],
    elapsed: Duration,
    ncpus: u32,
) -> Vec<Option<f64>> {
    let out = current
        .iter()
        .map(|(name, cur)| {
            let (p, c) = (prev.get(name)?, (*cur)?);
            cpu_percent(*p, c, elapsed, ncpus)
        })
        .collect();
    *prev = current
        .iter()
        .filter_map(|(n, c)| Some((n.clone(), (*c)?)))
        .collect();
    out
}

pub struct Sampler {
    root: PathBuf,
    uid: u32,
    ncpus: u32,
    prev: HashMap<String, u64>,
    last: Option<Instant>,
}

impl Sampler {
    #[must_use]
    pub fn new(uid: u32, ncpus: u32) -> Self {
        Self {
            root: PathBuf::from(ROOT),
            uid,
            ncpus,
            prev: HashMap::new(),
            last: None,
        }
    }

    /// Blocking: lists the directory and reads one file per unit.
    pub fn sample(&mut self) -> Vec<UnitRow> {
        let now = Instant::now();
        let units = list_units(&self.root, self.uid);
        let current: Vec<_> = units
            .iter()
            .map(|u| (u.name().to_owned(), read_usage(&self.root, u)))
            .collect();
        let elapsed = self.last.map_or(Duration::ZERO, |t| now - t);
        let cpu = update(&mut self.prev, &current, elapsed, self.ncpus);
        self.last = Some(now);
        let mut rows: Vec<_> = units
            .iter()
            .zip(cpu)
            .map(|(u, cpu)| UnitRow {
                name: u.name().to_owned(),
                app_id: u.app_id(),
                cpu,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.name.cmp(&b.name))
        });
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn percent_is_share_of_all_cores() {
        assert_eq!(cpu_percent(0, 1_000_000, SEC, 1), Some(100.0));
        assert_eq!(cpu_percent(0, 1_000_000, SEC, 4), Some(25.0));
        assert_eq!(cpu_percent(500, 500, SEC, 4), Some(0.0));
        let p = cpu_percent(0, 600_000, Duration::from_millis(500), 24).unwrap();
        assert!((p - 5.0).abs() < 1e-4, "{p}");
    }

    #[test]
    fn percent_rejects_resets_and_degenerate_input() {
        assert_eq!(cpu_percent(10, 9, SEC, 4), None);
        assert_eq!(cpu_percent(0, 1, Duration::ZERO, 4), None);
        assert_eq!(cpu_percent(0, 1, SEC, 0), None);
        assert!(cpu_percent(0, u64::MAX, Duration::from_micros(1), u32::MAX).is_some());
    }

    #[test]
    fn usage_is_read_from_cpu_stat() {
        let s = "usage_usec 123456\nuser_usec 100\nsystem_usec 23\n";
        assert_eq!(parse_usage_usec(s), Some(123_456));
        assert_eq!(parse_usage_usec("user_usec 5\n"), None);
        assert_eq!(parse_usage_usec("usage_usec -4\n"), None);
        assert_eq!(parse_usage_usec("usage_usec x\n"), None);
        assert_eq!(parse_usage_usec(""), None);
    }

    #[test]
    fn only_app_units_pass_the_listing_filter() {
        let ok = |n| unit_from_entry(n, 1000).map(|u| u.name().to_owned());
        assert_eq!(
            ok("app-org.kde.konsole-4552.scope").as_deref(),
            Some("app-org.kde.konsole-4552.scope")
        );
        assert!(ok("app-firefox@abc.service").is_some());
        for bad in [
            "",
            ".",
            "..",
            "cpu.stat",
            "app-glib.slice",
            "a/b.service",
            "../x.service",
            ".hidden.scope",
            "bad name.scope",
        ] {
            assert!(ok(bad).is_none(), "{bad:?}");
        }
    }

    fn cur(items: &[(&str, Option<u64>)]) -> Vec<(String, Option<u64>)> {
        items.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect()
    }

    #[test]
    fn units_appear_disappear_and_reset() {
        let mut prev = HashMap::new();
        let first = update(&mut prev, &cur(&[("a", Some(0)), ("b", Some(100))]), SEC, 1);
        assert_eq!(first, vec![None, None]);

        let second = update(
            &mut prev,
            &cur(&[("a", Some(500_000)), ("c", Some(7)), ("b", Some(50))]),
            SEC,
            1,
        );
        assert_eq!(second, vec![Some(50.0), None, None]);

        let third = update(
            &mut prev,
            &cur(&[("a", Some(500_000)), ("c", None)]),
            SEC,
            1,
        );
        assert_eq!(third, vec![Some(0.0), None]);
        assert!(!prev.contains_key("b") && !prev.contains_key("c"));

        // "b" comes back after having vanished: no stale baseline.
        let fourth = update(&mut prev, &cur(&[("b", Some(900))]), SEC, 1);
        assert_eq!(fourth, vec![None]);
    }
}
