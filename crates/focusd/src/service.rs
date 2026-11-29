use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use focus_core::{Config, load_config};
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};
use zbus::export::futures_core::Stream;
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

use crate::managed::{Managed, Props};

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
    pub managed: Managed,
}

pub type SharedState = Arc<Mutex<Shared>>;

const MAX_CLASS_CHARS: usize = 255;

pub async fn next<S: Stream>(s: &mut Pin<&mut S>) -> Option<S::Item> {
    poll_fn(|cx| s.as_mut().poll_next(cx)).await
}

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

/// What an app should be set to and why. `Props::default()` means "leave it at
/// its original values", and a unit focusd never changed is then not touched.
#[must_use]
pub fn want(config: &Config, app_id: &str, focused: bool) -> (Props, &'static str) {
    let Some(rule) = config.rule_for(app_id) else {
        return if focused {
            (
                Props {
                    weight: Some(config.weight_for(app_id, true)),
                    quota: None,
                },
                "focus",
            )
        } else {
            (Props::default(), "unfocused")
        };
    };
    let quota = rule.quota_percent.map(|p| u64::from(p) * 10_000);
    let (weight, reason) = if let Some(w) = rule.always_weight {
        (Some(w), "always")
    } else if focused && !rule.never_boost {
        (Some(config.weight_for(app_id, true)), "focus")
    } else if rule.background_weight.is_some() {
        (rule.background_weight, "background")
    } else if focused {
        (None, "never_boost")
    } else {
        (None, "unfocused")
    };
    let reason = if weight.is_none() && quota.is_some() {
        "quota"
    } else {
        reason
    };
    (Props { weight, quota }, reason)
}

pub struct Focusd {
    pub state: SharedState,
    pub events: watch::Sender<Option<FocusEvent>>,
    pub reload: Arc<Notify>,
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
                self.reload.notify_one();
                Ok(())
            }
            Err(e) => {
                warn!(path = %path.display(), error = %e, "reload failed, keeping old rules");
                Err(fdo::Error::Failed(e.to_string()))
            }
        }
    }

    fn status(&self) -> (String, Vec<(String, u32, String)>) {
        let s = self.state.lock();
        (s.focused_unit.clone(), s.managed.status())
    }

    #[zbus(signal)]
    pub async fn focus_changed(emitter: &SignalEmitter<'_>, unit: &str) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(rules: &str) -> Config {
        Config::parse(rules, 8).unwrap()
    }

    fn w(weight: Option<u32>, quota: Option<u64>) -> Props {
        Props { weight, quota }
    }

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

    const RULES: &str = "[focus]\nweight = 400\n\
        [[rule]]\napp = \"org.kde.konsole\"\nnever_boost = true\n\
        [[rule]]\napp = \"org.mozilla.firefox\"\nbackground_weight = 50\n\
        [[rule]]\napp = \"com.valvesoftware.Steam\"\nalways_weight = 1000\nquota_percent = 200\n\
        [[rule]]\napp = \"org.kde.ark\"\nweight = 800\nquota_percent = 50\n";

    #[test]
    fn unruled_app_is_boosted_only_while_focused() {
        let c = cfg(RULES);
        assert_eq!(
            want(&c, "org.kde.dolphin", true),
            (w(Some(400), None), "focus")
        );
        assert_eq!(
            want(&c, "org.kde.dolphin", false),
            (Props::default(), "unfocused")
        );
    }

    #[test]
    fn never_boost_stays_at_background() {
        let c = cfg(RULES);
        assert_eq!(
            want(&c, "org.kde.konsole", true),
            (Props::default(), "never_boost")
        );
        assert_eq!(
            want(&c, "org.kde.konsole", false),
            (Props::default(), "unfocused")
        );
    }

    #[test]
    fn background_weight_applies_while_unfocused() {
        let c = cfg(RULES);
        assert_eq!(
            want(&c, "org.mozilla.firefox", false),
            (w(Some(50), None), "background")
        );
        assert_eq!(want(&c, "org.mozilla.firefox", true).0, w(Some(400), None));
    }

    #[test]
    fn always_weight_ignores_focus_and_quota_converts_to_usec() {
        let c = cfg(RULES);
        for focused in [true, false] {
            assert_eq!(
                want(&c, "com.valvesoftware.Steam", focused),
                (w(Some(1000), Some(2_000_000)), "always")
            );
        }
    }

    #[test]
    fn quota_applies_when_unfocused_with_no_weight() {
        let c = cfg(RULES);
        assert_eq!(
            want(&c, "org.kde.ark", false),
            (w(None, Some(500_000)), "quota")
        );
        assert_eq!(
            want(&c, "org.kde.ark", true),
            (w(Some(800), Some(500_000)), "focus")
        );
    }
}
