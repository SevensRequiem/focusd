use std::path::PathBuf;
use std::sync::Arc;

use focus_core::{Config, Unit, load_config, unit_for_pid};
use parking_lot::Mutex;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

pub const NAME: &str = "moe.requiem.Focusd";
pub const PATH: &str = "/moe/requiem/Focusd";
pub const KWIN: &str = "org.kde.KWin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusEvent {
    pub pid: u32,
    pub resource_class: String,
}

#[derive(Debug, Default)]
pub struct Shared {
    pub config: Config,
    pub focused_unit: String,
}

pub type SharedState = Arc<Mutex<Shared>>;

const MAX_CLASS_CHARS: usize = 255;

/// The class is set by the window's client: drop control characters and cap
/// the length before it reaches a log line.
#[must_use]
pub fn clean_class(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLASS_CHARS)
        .collect()
}

/// True only when the sender is the current owner of `org.kde.KWin`.
#[must_use]
pub fn sender_is_kwin(sender: Option<&str>, kwin_owner: Option<&str>) -> bool {
    matches!((sender, kwin_owner), (Some(s), Some(o)) if s == o)
}

/// `KWin` sends a `JS` number as `int32`; a pid that isn't positive is no window.
#[must_use]
pub fn valid_pid(pid: i32) -> Option<u32> {
    u32::try_from(pid).ok().filter(|p| *p > 0)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub unit: String,
    pub app_id: String,
    pub rule: Option<String>,
    pub weight: u32,
}

#[must_use]
pub fn plan(config: &Config, unit: &Unit) -> Plan {
    let app_id = unit.app_id();
    Plan {
        unit: unit.name().to_owned(),
        rule: config.rule_for(&app_id).map(|r| r.app.clone()),
        weight: config.weight_for(&app_id, true),
        app_id,
    }
}

pub struct Focusd {
    pub state: SharedState,
    pub events: watch::Sender<Option<FocusEvent>>,
    pub rules_path: Option<PathBuf>,
    pub ncpus: u32,
}

#[interface(name = "moe.requiem.Focusd1")]
impl Focusd {
    async fn window_activated(
        &self,
        pid: i32,
        resource_class: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        let sender = header.sender().map(ToString::to_string);
        let bus = DBusProxy::new(conn).await?;
        let owner = bus
            .get_name_owner(BusName::from_static_str(KWIN)?)
            .await
            .ok()
            .map(|o| o.to_string());
        if !sender_is_kwin(sender.as_deref(), owner.as_deref()) {
            warn!(?sender, "WindowActivated rejected: caller is not KWin");
            return Err(fdo::Error::AccessDenied("only KWin may call this".into()));
        }
        let Some(pid) = valid_pid(pid) else {
            debug!(pid, "ignoring window without a valid pid");
            return Ok(());
        };
        self.events.send_replace(Some(FocusEvent {
            pid,
            resource_class: clean_class(&resource_class),
        }));
        Ok(())
    }

    async fn reload(&self) -> fdo::Result<()> {
        let Some(path) = &self.rules_path else {
            return Err(fdo::Error::Failed("no rules path".into()));
        };
        let (p, ncpus) = (path.clone(), self.ncpus);
        let loaded = tokio::task::spawn_blocking(move || load_config(&p, ncpus))
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        match loaded {
            Ok(cfg) => {
                self.state.lock().config = cfg;
                info!(path = %path.display(), "rules reloaded");
                Ok(())
            }
            Err(e) => {
                warn!(path = %path.display(), error = %e, "reload failed, keeping old rules");
                Err(fdo::Error::Failed(e.to_string()))
            }
        }
    }

    fn status(&self) -> (String, Vec<(String, u32, String)>) {
        (self.state.lock().focused_unit.clone(), Vec::new())
    }

    #[zbus(signal)]
    async fn focus_changed(emitter: &SignalEmitter<'_>, unit: &str) -> zbus::Result<()>;
}

/// Handles only the newest event: while one is being handled, newer ones
/// overwrite the watch value, so the older ones are never seen.
pub async fn run_worker(
    mut events: watch::Receiver<Option<FocusEvent>>,
    state: SharedState,
    emitter: SignalEmitter<'static>,
    uid: u32,
) {
    while events.changed().await.is_ok() {
        let Some(ev) = events.borrow_and_update().clone() else {
            continue;
        };
        let pid = ev.pid;
        let unit = tokio::task::spawn_blocking(move || unit_for_pid(pid, uid))
            .await
            .ok()
            .flatten();
        let Some(unit) = unit else {
            debug!(pid = ev.pid, "pid is not in an app.slice unit, ignoring");
            continue;
        };
        let p = plan(&state.lock().config, &unit);
        info!(
            unit = %p.unit,
            app_id = ?p.app_id,
            class = ?ev.resource_class,
            rule = ?p.rule,
            would_set = p.weight,
            "focus changed"
        );
        state.lock().focused_unit.clone_from(&p.unit);
        if let Err(e) = Focusd::focus_changed(&emitter, &p.unit).await {
            warn!(error = %e, "emitting FocusChanged failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use focus_core::parse_cgroup;

    #[test]
    fn caller_must_be_current_kwin_owner() {
        assert!(sender_is_kwin(Some(":1.5"), Some(":1.5")));
        assert!(!sender_is_kwin(Some(":1.6"), Some(":1.5")));
        assert!(!sender_is_kwin(None, Some(":1.5")));
        assert!(!sender_is_kwin(Some(":1.5"), None));
        assert!(!sender_is_kwin(None, None));
    }

    #[test]
    fn class_is_stripped_and_capped() {
        assert_eq!(clean_class("x\n\u{1b}[31mWARN"), "x[31mWARN");
        assert_eq!(clean_class(&"a".repeat(1000)).len(), MAX_CLASS_CHARS);
    }

    #[test]
    fn pid_must_be_positive_int() {
        assert_eq!(valid_pid(4552), Some(4552));
        assert_eq!(valid_pid(0), None);
        assert_eq!(valid_pid(-1), None);
        assert_eq!(valid_pid(i32::MIN), None);
    }

    #[test]
    fn plan_uses_matching_rule() {
        let cfg = Config::parse(
            "[focus]\nweight = 400\n[[rule]]\napp = \"org.kde.konsole\"\nnever_boost = true\n",
            8,
        )
        .unwrap();
        let cg = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole-4552.scope\n";
        let konsole = parse_cgroup(cg, 1000).unwrap();
        let p = plan(&cfg, &konsole);
        assert_eq!(p.app_id, "org.kde.konsole");
        assert_eq!(p.rule.as_deref(), Some("org.kde.konsole"));
        assert_eq!(p.weight, 100);

        let other = parse_cgroup(&cg.replace("konsole", "dolphin"), 1000).unwrap();
        let p = plan(&cfg, &other);
        assert_eq!((p.rule, p.weight), (None, 400));
    }
}
