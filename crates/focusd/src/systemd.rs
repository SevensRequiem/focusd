#![expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "unit suffixes are exact, case-sensitive systemd types, not file extensions"
)]
use focus_core::{Unit, parse_cgroup};
use zbus::proxy::CacheProperties;
use zbus::{Connection, ObjectPath, OwnedObjectPath, Variant, proxy};

use crate::managed::Props;

type UnitRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
pub trait Manager {
    fn load_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
    #[zbus(name = "GetUnitByPID")]
    fn get_unit_by_pid(&self, pid: u32) -> zbus::Result<OwnedObjectPath>;
    fn set_unit_properties(
        &self,
        name: &str,
        runtime: bool,
        properties: &[(&str, Variant<'_>)],
    ) -> zbus::Result<()>;
    fn subscribe(&self) -> zbus::Result<()>;
    fn list_units_by_patterns(
        &self,
        states: &[&str],
        patterns: &[&str],
    ) -> zbus::Result<Vec<UnitRow>>;
    #[zbus(signal)]
    fn unit_new(&self, id: String, unit: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    fn unit_removed(&self, id: String, unit: OwnedObjectPath) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Unit",
    default_service = "org.freedesktop.systemd1"
)]
trait SysUnit {
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn load_state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn active_state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn transient(&self) -> zbus::Result<bool>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Scope",
    default_service = "org.freedesktop.systemd1"
)]
trait Scope {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn slice(&self) -> zbus::Result<String>;
    #[zbus(property, name = "CPUWeight")]
    fn cpu_weight(&self) -> zbus::Result<u64>;
    #[zbus(property, name = "CPUQuotaPerSecUSec")]
    fn cpu_quota(&self) -> zbus::Result<u64>;
}

#[proxy(
    interface = "org.freedesktop.systemd1.Service",
    default_service = "org.freedesktop.systemd1"
)]
trait Service {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn slice(&self) -> zbus::Result<String>;
    #[zbus(property, name = "CPUWeight")]
    fn cpu_weight(&self) -> zbus::Result<u64>;
    #[zbus(property, name = "CPUQuotaPerSecUSec")]
    fn cpu_quota(&self) -> zbus::Result<u64>;
}

#[derive(Clone, Copy)]
enum Kind {
    Scope,
    Service,
}

fn kind(name: &str) -> Option<Kind> {
    if name.ends_with(".scope") {
        Some(Kind::Scope)
    } else if name.ends_with(".service") {
        Some(Kind::Service)
    } else {
        None
    }
}

macro_rules! read {
    ($proxy:ident, $conn:expr, $path:expr, $($getter:ident),+) => {{
        let p = $proxy::builder($conn)
            .path($path)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        ($(p.$getter().await?),+)
    }};
}

/// A loaded unit the manager reported with `Id` equal to its name, placed
/// under the user's `app.slice` by its cgroup or, when stopped, its `Slice`. Only [`Systemd`] builds one (the field is private)
/// and `set_props` takes one, so no write reaches an unconfirmed unit.
///
/// ```compile_fail,E0423
/// let u = focus_core::unit_for_pid(1, 0).unwrap();
/// let _ = focusd::systemd::ConfirmedUnit(u);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedUnit(Unit);

impl ConfirmedUnit {
    #[must_use]
    pub fn unit(&self) -> &Unit {
        &self.0
    }

    #[must_use]
    pub fn name(&self) -> &str {
        self.0.name()
    }
}

/// The systemd calls that name a user-manager unit are asked of the
/// manager, never taken from `/proc` alone.
#[derive(Clone)]
pub struct Systemd {
    conn: Connection,
    mgr: ManagerProxy<'static>,
    uid: u32,
}

fn place(
    uid: u32,
    id: &str,
    load: &str,
    active: &str,
    transient: bool,
    cgroup: &str,
    slice: &str,
) -> Option<Unit> {
    if load != "loaded" {
        return None;
    }
    let unit = if cgroup.is_empty() {
        if transient && matches!(active, "inactive" | "failed") {
            return None;
        }
        let dir = if slice == "app.slice" {
            String::new()
        } else if slice.starts_with("app-") {
            format!("{slice}/")
        } else {
            return None;
        };
        parse_cgroup(
            &format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{dir}{id}\n"),
            uid,
        )
    } else {
        parse_cgroup(&format!("0::{cgroup}\n"), uid)
    };
    unit.filter(|u| u.name() == id)
}

/// True when the unit or its object is already gone.
#[must_use]
pub fn is_gone(e: &zbus::Error) -> bool {
    matches!(
        e,
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.systemd1.NoSuchUnit"
                    | "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.systemd1.NoSuchProcess"
            )
    )
}

impl Systemd {
    /// Connects to the user manager on `conn` and subscribes to its signals.
    ///
    /// # Errors
    /// Any `D-Bus` failure.
    pub async fn new(conn: &Connection, uid: u32) -> zbus::Result<Self> {
        let mgr = ManagerProxy::new(conn).await?;
        mgr.subscribe().await?;
        Ok(Self {
            conn: conn.clone(),
            mgr,
            uid,
        })
    }

    #[must_use]
    pub fn manager(&self) -> &ManagerProxy<'static> {
        &self.mgr
    }

    /// Reads a unit object and returns it only if it is loaded, its `Id` is
    /// the name and it sits under the user's `app.slice`. A running unit is
    /// placed by its cgroup. One with no cgroup (stopped but loaded) is
    /// placed by its `Slice`, so a unit file's runtime drop-in can still be
    /// restored. A transient unit that is no longer active has nothing left.
    async fn resolve(&self, path: ObjectPath<'_>) -> zbus::Result<Option<ConfirmedUnit>> {
        let (id, load, active, transient) = read!(
            SysUnitProxy,
            &self.conn,
            &path,
            id,
            load_state,
            active_state,
            transient
        );
        let (cg, slice) = match kind(&id) {
            Some(Kind::Scope) => read!(ScopeProxy, &self.conn, &path, control_group, slice),
            Some(Kind::Service) => read!(ServiceProxy, &self.conn, &path, control_group, slice),
            None => return Ok(None),
        };
        Ok(place(self.uid, &id, &load, &active, transient, &cg, &slice).map(ConfirmedUnit))
    }

    /// The manager's unit for `pid`, if it is exactly `parsed` and confirmed.
    ///
    /// # Errors
    /// Any `D-Bus` failure.
    pub async fn confirm_pid(
        &self,
        pid: u32,
        parsed: &Unit,
    ) -> zbus::Result<Option<ConfirmedUnit>> {
        let path = self.mgr.get_unit_by_pid(pid).await?;
        Ok(self
            .resolve(path.as_ref())
            .await?
            .filter(|u| u.unit() == parsed))
    }

    /// The unit named `name`, if the manager has it under `app.slice`. The
    /// manager loads a unit that has a unit file but isn't in memory.
    ///
    /// # Errors
    /// Any `D-Bus` failure, `NoSuchUnit` included.
    pub async fn confirm_name(&self, name: &str) -> zbus::Result<Option<ConfirmedUnit>> {
        let path = self.mgr.load_unit(name).await?;
        Ok(self
            .resolve(path.as_ref())
            .await?
            .filter(|u| u.name() == name))
    }

    /// Names of the loaded `app-*` scopes and services, unchecked.
    ///
    /// # Errors
    /// Any `D-Bus` failure.
    pub async fn list_app_units(&self) -> zbus::Result<Vec<String>> {
        Ok(self
            .mgr
            .list_units_by_patterns(&[], &["app-*.scope", "app-*.service"])
            .await?
            .into_iter()
            .map(|r| r.0)
            .collect())
    }

    /// The unit's current `CPUWeight` and `CPUQuotaPerSecUSec`.
    ///
    /// # Errors
    /// Any `D-Bus` failure, or values outside the valid ranges.
    pub async fn read_props(&self, name: &str) -> zbus::Result<Props> {
        let path = self.mgr.get_unit(name).await?;
        let (w, q) = match kind(name) {
            Some(Kind::Scope) => read!(ScopeProxy, &self.conn, &path, cpu_weight, cpu_quota),
            Some(Kind::Service) => read!(ServiceProxy, &self.conn, &path, cpu_weight, cpu_quota),
            None => {
                return Err(zbus::Error::Failure(format!(
                    "{name}: not a scope or service"
                )));
            }
        };
        Props::from_wire(w, q)
            .ok_or_else(|| zbus::Error::Failure(format!("{name}: unexpected cpu values {w} {q}")))
    }

    /// `SetUnitProperties` with `runtime=true`: nothing survives a reboot.
    ///
    /// # Errors
    /// Any `D-Bus` failure; check [`is_gone`].
    pub async fn set_props(
        &self,
        unit: &ConfirmedUnit,
        props: &[(&'static str, u64)],
    ) -> zbus::Result<()> {
        let props: Vec<(&str, Variant<'_>)> =
            props.iter().map(|(k, v)| (*k, Variant::U64(*v))).collect();
        self.mgr
            .set_unit_properties(unit.name(), true, &props)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::place;

    const CG: &str = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-a.service";

    fn name(
        id: &str,
        load: &str,
        active: &str,
        transient: bool,
        cg: &str,
        slice: &str,
    ) -> Option<String> {
        place(1000, id, load, active, transient, cg, slice).map(|u| u.name().to_owned())
    }

    #[test]
    fn running_unit_is_placed_by_cgroup() {
        assert_eq!(
            name("app-a.service", "loaded", "active", false, CG, "app.slice").as_deref(),
            Some("app-a.service")
        );
        assert_eq!(
            name("app-b.service", "loaded", "active", false, CG, "app.slice"),
            None
        );
        let other = "/user.slice/user-1000.slice/user@1000.service/session.slice/app-a.service";
        assert_eq!(
            name(
                "app-a.service",
                "loaded",
                "active",
                false,
                other,
                "app.slice"
            ),
            None
        );
    }

    #[test]
    fn stopped_unit_with_a_unit_file_is_still_confirmed_by_slice() {
        for active in ["inactive", "failed"] {
            for slice in ["app.slice", "app-x.slice"] {
                assert_eq!(
                    name("app-a.service", "loaded", active, false, "", slice).as_deref(),
                    Some("app-a.service")
                );
            }
        }
    }

    #[test]
    fn stopped_unit_outside_app_slice_is_refused() {
        for slice in [
            "session.slice",
            "system.slice",
            "",
            "../app.slice",
            "app.scope",
        ] {
            assert_eq!(
                name("app-a.service", "loaded", "inactive", false, "", slice),
                None
            );
        }
    }

    #[test]
    fn dead_transient_and_unknown_units_have_nothing_to_restore() {
        for active in ["inactive", "failed"] {
            assert_eq!(
                name("app-a.scope", "loaded", active, true, "", "app.slice"),
                None
            );
        }
        assert_eq!(
            name(
                "app-a.service",
                "not-found",
                "inactive",
                false,
                "",
                "app.slice"
            ),
            None
        );
    }
}
