use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;

use focus_core::{Unit, unit_for_pid};
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};
use zbus::export::futures_core::Stream;
use zbus::object_server::SignalEmitter;

use crate::managed::{self, Props, Val, unit_from_name};
use crate::service::{FocusEvent, Focusd, SharedState, next, want};
use crate::systemd::{ConfirmedUnit, Systemd, is_gone};

/// What the manager says about a unit name right now.
enum Check {
    Unit(ConfirmedUnit),
    /// Not found, not under `app.slice`, or a transient unit that has ended:
    /// nothing of ours to write to. A stopped unit with a unit file is not
    /// gone, it keeps its runtime drop-in.
    Gone,
    /// The manager couldn't tell. Nothing is written, the record stays.
    Failed,
}

/// Applies the weight policy to the user manager and tracks what it changed.
/// Only the worker and the shutdown path call it, one after the other.
///
/// Every write takes a [`ConfirmedUnit`] the caller just got from the
/// manager. Being in the managed set never stands in for that.
pub struct Control {
    pub sys: Systemd,
    pub state: SharedState,
    pub runtime_dir: Option<PathBuf>,
    pub uid: u32,
}

impl Control {
    async fn persist(&self) {
        let Some(dir) = self.runtime_dir.clone() else {
            return;
        };
        let snapshot = self.state.lock().managed.saved();
        match tokio::task::spawn_blocking(move || managed::save(&dir, &snapshot)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = format!("{e:#}"), "saving managed.toml failed"),
            Err(e) => warn!(error = %e, "saving managed.toml failed"),
        }
    }

    async fn check(&self, name: &str) -> Check {
        match self.sys.confirm_name(name).await {
            Ok(Some(u)) => Check::Unit(u),
            Ok(None) => {
                debug!(unit = name, "not a confirmed app.slice unit, skipping");
                Check::Gone
            }
            Err(e) if is_gone(&e) => Check::Gone,
            Err(e) => {
                debug!(unit = name, error = %e, "confirming the unit failed, skipping");
                Check::Failed
            }
        }
    }

    /// A fresh confirmation of `name`. A unit that is gone is forgotten.
    async fn confirmed(&self, name: &str) -> Option<ConfirmedUnit> {
        match self.check(name).await {
            Check::Unit(u) => Some(u),
            Check::Gone => {
                self.forget(name).await;
                None
            }
            Check::Failed => None,
        }
    }

    async fn forget(&self, name: &str) {
        if self.state.lock().managed.forget(name) {
            debug!(unit = name, "unit is gone, dropped");
            self.persist().await;
        }
    }

    /// Moves `unit` towards `want`.
    pub async fn apply(&self, unit: &ConfirmedUnit, want: Props, reason: &str) {
        let name = unit.name();
        if !self.clear_leftover(unit).await {
            return;
        }
        let known = self.state.lock().managed.contains(name);
        let orig = if known {
            None
        } else if want == Props::default() {
            return;
        } else {
            match self.sys.read_props(name).await {
                Ok(p) => Some(p),
                Err(e) => {
                    debug!(unit = name, error = %e, "can't read the unit's limits, leaving it alone");
                    return;
                }
            }
        };
        let (before, changes) = {
            let mut s = self.state.lock();
            let before = s.managed.entry(name);
            (before, s.managed.update(name, orig, want, reason))
        };
        if changes.is_empty() {
            return;
        }
        let now = self.state.lock().managed.contains(name);
        if !known && now {
            self.persist().await;
        }
        let wire: Vec<_> = changes.iter().map(managed::Change::wire).collect();
        match self.sys.set_props(unit, &wire).await {
            Ok(()) => {
                for c in &changes {
                    info!(
                        unit = name,
                        property = c.prop,
                        change = format!("{} -> {}", Val(c.old), Val(c.new)),
                        reason,
                        "property changed"
                    );
                }
            }
            Err(e) if is_gone(&e) => {
                self.forget(name).await;
                return;
            }
            Err(e) => {
                warn!(unit = name, error = %e, "SetUnitProperties failed, will retry");
                self.state.lock().managed.rollback(name, before, orig);
                return;
            }
        }
        if known && !now {
            self.persist().await;
        }
    }

    fn want_for(&self, unit: &Unit) -> (Props, &'static str) {
        let s = self.state.lock();
        want(&s.config, &unit.app_id(), s.focused_unit == unit.name())
    }

    /// Handles a focus event. Returns the newly focused unit, or `None` when
    /// nothing changed: same unit as before, or a pid focusd must not touch.
    pub async fn on_focus(&self, ev: &FocusEvent) -> Option<String> {
        let (pid, uid) = (ev.pid, self.uid);
        let unit = tokio::task::spawn_blocking(move || unit_for_pid(pid, uid))
            .await
            .ok()
            .flatten();
        let Some(unit) = unit else {
            debug!(pid, "pid is not in an app.slice unit, ignoring");
            return None;
        };
        if self.state.lock().focused_unit == unit.name() {
            return None;
        }
        let confirmed = match self.sys.confirm_pid(pid, &unit).await {
            Ok(Some(u)) => u,
            Ok(None) => {
                debug!(
                    pid,
                    unit = unit.name(),
                    "the manager disagrees about the unit, ignoring"
                );
                return None;
            }
            Err(e) => {
                debug!(pid, error = %e, "confirming the unit failed, ignoring");
                return None;
            }
        };
        let prev = std::mem::replace(&mut self.state.lock().focused_unit, unit.name().to_owned());
        debug!(unit = unit.name(), class = ?ev.resource_class, "focus changed");
        if let Some(prev) = unit_from_name(self.uid, &prev)
            && let Some(prev) = self.confirmed(prev.name()).await
        {
            let (want, reason) = self.want_for(prev.unit());
            self.apply(&prev, want, reason).await;
        }
        let (want, reason) = self.want_for(&unit);
        self.apply(&confirmed, want, reason).await;
        Some(unit.name().to_owned())
    }

    /// Applies the rules to every existing `app.slice` unit, restoring the
    /// managed ones whose rule no longer applies, and drops managed units
    /// that are gone. Pending crash leftovers are retried first.
    pub async fn sweep(&self) {
        self.retry_leftovers().await;
        let names = match self.sys.list_app_units().await {
            Ok(u) => u,
            Err(e) => {
                warn!(error = %e, "listing units failed");
                return;
            }
        };
        for name in &names {
            let Some(unit) = unit_from_name(self.uid, name) else {
                continue;
            };
            let (want, reason) = self.want_for(&unit);
            if want == Props::default() && !self.state.lock().managed.contains(name) {
                continue;
            }
            if let Some(unit) = self.confirmed(name).await {
                self.apply(&unit, want, reason).await;
            }
        }
        let managed = self.state.lock().managed.names();
        for name in managed.iter().filter(|m| !names.contains(m)) {
            if let Some(unit) = self.confirmed(name).await {
                let (want, reason) = self.want_for(unit.unit());
                self.apply(&unit, want, reason).await;
            }
        }
    }

    async fn on_new(&self, id: &str) {
        let Some(unit) = unit_from_name(self.uid, id) else {
            return;
        };
        let (want, reason) = self.want_for(&unit);
        if want != Props::default()
            && let Some(unit) = self.confirmed(id).await
        {
            self.apply(&unit, want, reason).await;
        }
    }

    async fn on_removed(&self, id: &str) {
        if self.release(id).await {
            debug!(unit = id, "managed unit removed");
        }
    }

    /// Writes a managed unit's original values back, then forgets it. Returns
    /// true when the unit left the set. A unit that can't be confirmed or
    /// restored stays in the set with its originals.
    async fn release(&self, name: &str) -> bool {
        let Some(orig) = self.state.lock().managed.orig(name) else {
            return false;
        };
        let Some(unit) = self.confirmed(name).await else {
            return !self.state.lock().managed.contains(name);
        };
        if !self.restore_one(&unit, orig).await {
            return false;
        }
        self.forget(name).await;
        true
    }

    /// False when the restore failed and the unit may still hold focusd's values.
    async fn restore_one(&self, unit: &ConfirmedUnit, orig: Props) -> bool {
        match self.sys.set_props(unit, &orig.wire()).await {
            Ok(()) => info!(unit = unit.name(), restored = %orig, "restored"),
            Err(e) if is_gone(&e) => {
                debug!(unit = unit.name(), "unit is gone, nothing to restore");
            }
            Err(e) => {
                warn!(unit = unit.name(), error = %e, "restoring failed");
                return false;
            }
        }
        true
    }

    /// Restores a pending crash leftover for this confirmed unit. False when
    /// the restore failed: the unit must not be touched until it succeeds.
    async fn clear_leftover(&self, unit: &ConfirmedUnit) -> bool {
        let Some(orig) = self.state.lock().managed.leftover(unit.name()) else {
            return true;
        };
        if !self.restore_one(unit, orig).await {
            return false;
        }
        self.state.lock().managed.drop_leftover(unit.name());
        self.persist().await;
        true
    }

    async fn retry_leftovers(&self) {
        let names = self.state.lock().managed.leftover_names();
        for name in names {
            match self.check(&name).await {
                Check::Unit(unit) => {
                    self.clear_leftover(&unit).await;
                }
                Check::Gone => self.forget(&name).await,
                Check::Failed => {}
            }
        }
    }

    /// Resets every managed unit to the values it had. Units that fail to
    /// restore stay in the set and in `managed.toml`.
    pub async fn restore_all(&self) {
        self.retry_leftovers().await;
        let names = self.state.lock().managed.names();
        for name in names {
            self.release(&name).await;
        }
    }

    /// After a crash `managed.toml` still lists the changed units. They stay
    /// pending, out of the managed set, until each one is confirmed and
    /// restored.
    pub async fn restore_leftovers(&self) {
        let Some(dir) = self.runtime_dir.clone() else {
            return;
        };
        let (path, uid) = (managed::file_path(&dir), self.uid);
        match tokio::task::spawn_blocking(move || managed::load(&path, uid)).await {
            Ok(Ok(Some(entries))) => {
                let mut s = self.state.lock();
                for (unit, orig) in entries {
                    s.managed.add_leftover(&unit, orig);
                }
            }
            Ok(Ok(None)) => return,
            Ok(Err(e)) => warn!(error = format!("{e:#}"), "ignoring invalid managed.toml"),
            Err(e) => warn!(error = %e, "reading managed.toml failed"),
        }
        self.retry_leftovers().await;
        self.persist().await;
    }
}

/// Unit signals waiting for the worker, by unit name; the last signal for a
/// name wins. `true` is a new unit, `false` a removed one.
#[derive(Default)]
struct Inbox {
    names: BTreeMap<String, bool>,
    overflowed: bool,
}

/// More distinct names than this is a flood.
const MAX_PENDING: usize = 4096;

impl Inbox {
    /// Keeps signals for `app.slice` unit names only. Past the limit a signal
    /// is dropped and `overflowed` asks the worker for a full sweep.
    fn push(&mut self, uid: u32, id: String, added: bool) {
        if unit_from_name(uid, &id).is_none() {
            return;
        }
        if self.names.len() >= MAX_PENDING && !self.names.contains_key(&id) {
            if !self.overflowed {
                warn!("unit signal flood, dropping signals and sweeping after this batch");
            }
            self.overflowed = true;
            return;
        }
        self.names.insert(id, added);
    }

    fn take(&mut self) -> (BTreeMap<String, bool>, bool) {
        (
            std::mem::take(&mut self.names),
            std::mem::take(&mut self.overflowed),
        )
    }
}

type Pending = Arc<Mutex<Inbox>>;

/// Reads a signal stream without awaiting any D-Bus call, so zbus's socket
/// reader is never blocked behind a full signal queue.
async fn drain<S: Stream + Send + 'static>(
    stream: S,
    uid: u32,
    pending: Pending,
    wake: Arc<Notify>,
    pick: impl Fn(S::Item) -> Option<(String, bool)> + Send,
) {
    let mut stream = pin!(stream);
    while let Some(item) = next(&mut stream).await {
        let Some((id, added)) = pick(item) else {
            continue;
        };
        pending.lock().push(uid, id, added);
        wake.notify_one();
    }
}

/// The one task that changes weights. Focus events are coalesced: while one
/// is being handled, newer ones overwrite the watch value.
pub async fn run_worker(
    ctl: Arc<Control>,
    mut events: watch::Receiver<Option<FocusEvent>>,
    reload: Arc<Notify>,
    emitter: SignalEmitter<'static>,
) {
    let streams = async {
        let m = ctl.sys.manager();
        Ok::<_, zbus::Error>((m.receive_unit_new().await?, m.receive_unit_removed().await?))
    }
    .await;
    let (added, removed) = match streams {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "subscribing to unit signals failed, weights are not managed");
            return;
        }
    };
    let pending = Pending::default();
    let wake = Arc::new(Notify::new());
    let uid = ctl.uid;
    let readers = [
        tokio::spawn(drain(added, uid, pending.clone(), wake.clone(), |sig| {
            Some((sig.args().ok()?.id().clone(), true))
        })),
        tokio::spawn(drain(removed, uid, pending.clone(), wake.clone(), |sig| {
            Some((sig.args().ok()?.id().clone(), false))
        })),
    ];
    ctl.sweep().await;
    loop {
        tokio::select! {
            changed = events.changed() => {
                if changed.is_err() {
                    break;
                }
                let Some(ev) = events.borrow_and_update().clone() else { continue };
                if let Some(unit) = ctl.on_focus(&ev).await
                    && let Err(e) = Focusd::focus_changed(&emitter, &unit).await
                {
                    warn!(error = %e, "emitting FocusChanged failed");
                }
            }
            () = reload.notified() => ctl.sweep().await,
            () = wake.notified() => {
                let (batch, overflowed) = pending.lock().take();
                for (id, added) in batch {
                    if added {
                        ctl.on_new(&id).await;
                    } else {
                        ctl.on_removed(&id).await;
                    }
                }
                if overflowed {
                    ctl.sweep().await;
                }
            }
        }
    }
    for r in &readers {
        r.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_keeps_only_app_slice_unit_names() {
        let mut i = Inbox::default();
        for id in ["home.mount", "x.timer", "a/b.scope", "", "dev-sda1.device"] {
            i.push(1000, id.to_owned(), true);
        }
        assert!(i.names.is_empty());
        i.push(1000, "app-a.scope".to_owned(), true);
        i.push(1000, "app-a.scope".to_owned(), false);
        let (names, overflowed) = i.take();
        assert_eq!(names.len(), 1);
        assert_eq!(names.get("app-a.scope"), Some(&false));
        assert!(!overflowed);
    }

    #[test]
    fn junk_signals_do_not_take_slots() {
        let mut i = Inbox::default();
        for n in 0..MAX_PENDING + 10 {
            i.push(1000, format!("tmp-{n}.mount"), true);
        }
        assert!(i.names.is_empty());
        assert!(!i.overflowed);
    }

    #[test]
    fn overflow_sets_the_flag_once_and_take_clears_it() {
        let mut i = Inbox::default();
        for n in 0..MAX_PENDING {
            i.push(1000, format!("app-{n}.scope"), true);
        }
        assert!(!i.overflowed);
        i.push(1000, "app-extra.scope".to_owned(), true);
        assert!(i.overflowed);
        i.push(1000, "app-0.scope".to_owned(), false);
        let (names, overflowed) = i.take();
        assert_eq!(names.len(), MAX_PENDING);
        assert_eq!(names.get("app-0.scope"), Some(&false));
        assert!(!names.contains_key("app-extra.scope"));
        assert!(overflowed);
        assert!(!i.take().1);
    }
}
