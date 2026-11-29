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
}

#[proxy(
    interface = "org.freedesktop.systemd1.Scope",
    default_service = "org.freedesktop.systemd1"
)]
trait Scope {
    #[zbus(property)]
    fn control_group(&self) -> zbus::Result<String>;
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

/// A unit the manager reported with `Id` equal to its name and a cgroup under
/// the user's `app.slice`. Only [`Systemd`] builds one (the field is private)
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

    /// Reads a unit object's `Id` and `ControlGroup` and returns the unit only
    /// if the cgroup is under the user's `app.slice` and ends in that `Id`.
    async fn resolve(&self, path: ObjectPath<'_>) -> zbus::Result<Option<ConfirmedUnit>> {
        let id = read!(SysUnitProxy, &self.conn, &path, id);
        let cg = match kind(&id) {
            Some(Kind::Scope) => read!(ScopeProxy, &self.conn, &path, control_group),
            Some(Kind::Service) => read!(ServiceProxy, &self.conn, &path, control_group),
            None => return Ok(None),
        };
        Ok(parse_cgroup(&format!("0::{cg}\n"), self.uid)
            .filter(|u| u.name() == id)
            .map(ConfirmedUnit))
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

    /// The unit named `name`, if the manager has it under `app.slice`.
    ///
    /// # Errors
    /// Any `D-Bus` failure, `NoSuchUnit` included.
    pub async fn confirm_name(&self, name: &str) -> zbus::Result<Option<ConfirmedUnit>> {
        let path = self.mgr.get_unit(name).await?;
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
