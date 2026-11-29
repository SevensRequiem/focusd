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
use zbus::{ObjectPath, OwnedObjectPath};

use crate::managed::{self, Props, Val, unit_from_name};
use crate::service::{FocusEvent, Focusd, SharedState, next, want};
use crate::systemd::{Systemd, is_gone};

/// Applies the weight policy to the user manager and tracks what it changed.
/// Only the worker and the shutdown path call it, one after the other.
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
        let snapshot = self.state.lock().managed.originals();
        match tokio::task::spawn_blocking(move || managed::save(&dir, &snapshot)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!(error = format!("{e:#}"), "saving managed.toml failed"),
            Err(e) => warn!(error = %e, "saving managed.toml failed"),
        }
    }

    /// Moves `unit` towards `want`. The caller has confirmed the unit.
    pub async fn apply(&self, unit: &str, want: Props, reason: &str) {
        let known = self.state.lock().managed.contains(unit);
        let orig = if known {
            None
        } else if want == Props::default() {
            return;
        } else {
            match self.sys.read_props(unit).await {
                Ok(p) => Some(p),
                Err(e) => {
                    debug!(unit, error = %e, "can't read the unit's limits, leaving it alone");
                    return;
                }
            }
        };
        let (before, changes) = {
            let mut s = self.state.lock();
            let before = s.managed.entry(unit);
            (before, s.managed.update(unit, orig, want, reason))
        };
        if changes.is_empty() {
            return;
        }
        let now = self.state.lock().managed.contains(unit);
        if !known && now {
            self.persist().await;
        }
        let wire: Vec<_> = changes.iter().map(managed::Change::wire).collect();
        match self.sys.set_props(unit, &wire).await {
            Ok(()) => {
                for c in &changes {
                    info!(
                        unit,
                        property = c.prop,
                        change = format!("{} -> {}", Val(c.old), Val(c.new)),
                        reason,
                        "property changed"
                    );
                }
            }
            Err(e) if is_gone(&e) => {
                self.state.lock().managed.forget(unit);
                debug!(unit, "unit is gone, dropped");
                self.persist().await;
                return;
            }
            Err(e) => {
                warn!(unit, error = %e, "SetUnitProperties failed, will retry");
                self.state.lock().managed.rollback(unit, before, orig);
                return;
            }
        }
        if known && !now {
            self.persist().await;
        }
    }

    async fn apply_for(&self, unit: &Unit, focused: bool) {
        let (want, reason) = want(&self.state.lock().config, &unit.app_id(), focused);
        self.apply(unit.name(), want, reason).await;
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
        match self.sys.confirm_pid(pid, &unit).await {
            Ok(true) => {}
            Ok(false) => {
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
        }
        let prev = std::mem::replace(&mut self.state.lock().focused_unit, unit.name().to_owned());
        debug!(unit = unit.name(), class = ?ev.resource_class, "focus changed");
        if let Some(prev) = unit_from_name(self.uid, &prev) {
            self.apply_for(&prev, false).await;
        }
        self.apply_for(&unit, true).await;
        Some(unit.name().to_owned())
    }

    async fn trusted(&self, name: &str, path: ObjectPath<'_>) -> bool {
        match self.sys.resolve(path).await {
            Ok(Some(u)) => u.name() == name,
            Ok(None) => {
                debug!(unit = name, "not a confirmed app.slice unit, skipping");
                false
            }
            Err(e) => {
                debug!(unit = name, error = %e, "confirming the unit failed, skipping");
                false
            }
        }
    }

    /// Applies the rules to every existing `app.slice` unit, restoring the
    /// managed ones whose rule no longer applies, and drops managed units
    /// that are gone.
    pub async fn sweep(&self) {
        let units = match self.sys.list_app_units().await {
            Ok(u) => u,
            Err(e) => {
                warn!(error = %e, "listing units failed");
                return;
            }
        };
        for (name, path) in &units {
            let Some(unit) = unit_from_name(self.uid, name) else {
                continue;
            };
            let (want, reason) = {
                let s = self.state.lock();
                want(&s.config, &unit.app_id(), s.focused_unit == *name)
            };
            let known = self.state.lock().managed.contains(name);
            if !known && (want == Props::default() || !self.trusted(name, path.as_ref()).await) {
                continue;
            }
            self.apply(name, want, reason).await;
        }
        let names = self.state.lock().managed.names();
        let mut dropped = false;
        for name in names {
            if units.iter().any(|(n, _)| *n == name) {
                continue;
            }
            match self.sys.confirm_name(&name).await {
                Ok(Some(unit)) => {
                    let (want, reason) = {
                        let s = self.state.lock();
                        want(&s.config, &unit.app_id(), s.focused_unit == name)
                    };
                    self.apply(&name, want, reason).await;
                }
                Ok(None) => {}
                Err(e) if is_gone(&e) => dropped |= self.release(&name).await,
                Err(e) => debug!(unit = name, error = %e, "checking the managed unit failed"),
            }
        }
        if dropped {
            self.persist().await;
        }
    }

    async fn on_new(&self, id: &str, path: ObjectPath<'_>) {
        let Some(unit) = unit_from_name(self.uid, id) else {
            return;
        };
        let (want, reason) = {
            let s = self.state.lock();
            want(&s.config, &unit.app_id(), s.focused_unit == id)
        };
        if want != Props::default() && self.trusted(id, path).await {
            self.apply(id, want, reason).await;
        }
    }

    async fn on_removed(&self, id: &str) {
        if self.release(id).await {
            debug!(unit = id, "managed unit removed");
            self.persist().await;
        }
    }

    /// Forgets a managed unit that is no longer loaded, after writing its
    /// original values back: a unit with a unit file keeps focusd's runtime
    /// drop-in past its unload, a transient one answers "gone". Returns true
    /// when the unit left the set.
    async fn release(&self, unit: &str) -> bool {
        let Some(orig) = self.state.lock().managed.orig(unit) else {
            return false;
        };
        self.restore_one(unit, orig).await && self.state.lock().managed.forget(unit)
    }

    /// False when the restore failed and the unit may still hold focusd's values.
    async fn restore_one(&self, unit: &str, orig: Props) -> bool {
        match self.sys.set_props(unit, &orig.wire()).await {
            Ok(()) => info!(unit, restored = %orig, "restored"),
            Err(e) if is_gone(&e) => debug!(unit, "unit is gone, nothing to restore"),
            Err(e) => {
                warn!(unit, error = %e, "restoring failed");
                return false;
            }
        }
        true
    }

    /// Resets every managed unit to the values it had. Units that fail to
    /// restore stay in the set and in `managed.toml`.
    pub async fn restore_all(&self) {
        let entries = self.state.lock().managed.originals();
        for (unit, orig) in entries {
            if self.restore_one(&unit, orig).await {
                self.state.lock().managed.forget(&unit);
            }
        }
        self.persist().await;
    }

    /// After a crash `managed.toml` still lists the changed units: restore
    /// the ones that exist, then delete the file.
    pub async fn restore_leftovers(&self) {
        let Some(dir) = self.runtime_dir.clone() else {
            return;
        };
        let (path, uid) = (managed::file_path(&dir), self.uid);
        let loaded = tokio::task::spawn_blocking(move || managed::load(&path, uid)).await;
        let mut failed = Vec::new();
        match loaded {
            Ok(Ok(Some(entries))) => {
                for (unit, orig) in entries {
                    let ok = match self.sys.confirm_name(&unit).await {
                        Ok(Some(_)) => self.restore_one(&unit, orig).await,
                        Ok(None) => {
                            debug!(unit, "leftover is not an app.slice unit, skipped");
                            true
                        }
                        Err(e) if is_gone(&e) => true,
                        Err(e) => {
                            warn!(unit, error = %e, "leftover unit not available, keeping it");
                            false
                        }
                    };
                    if !ok {
                        failed.push((unit, orig));
                    }
                }
            }
            Ok(Ok(None)) => return,
            Ok(Err(e)) => warn!(error = format!("{e:#}"), "ignoring invalid managed.toml"),
            Err(e) => warn!(error = %e, "reading managed.toml failed"),
        }
        {
            let mut s = self.state.lock();
            for (unit, orig) in &failed {
                s.managed.adopt(unit, *orig);
            }
        }
        self.persist().await;
    }
}

/// Unit signals waiting for the worker, by unit name; the last signal for a
/// name wins. `Some(path)` is a new unit, `None` a removed one.
type Pending = Arc<Mutex<BTreeMap<String, Option<OwnedObjectPath>>>>;

/// More distinct names than this is a flood; the rest wait for the next sweep.
const MAX_PENDING: usize = 4096;

/// Reads a signal stream without awaiting any D-Bus call, so zbus's socket
/// reader is never blocked behind a full signal queue.
async fn drain<S: Stream + Send + 'static>(
    stream: S,
    pending: Pending,
    wake: Arc<Notify>,
    pick: impl Fn(S::Item) -> Option<(String, Option<OwnedObjectPath>)> + Send,
) {
    let mut stream = pin!(stream);
    while let Some(item) = next(&mut stream).await {
        let Some((id, path)) = pick(item) else {
            continue;
        };
        {
            let mut p = pending.lock();
            if p.len() >= MAX_PENDING && !p.contains_key(&id) {
                continue;
            }
            p.insert(id, path);
        }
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
    let readers = [
        tokio::spawn(drain(added, pending.clone(), wake.clone(), |sig| {
            let a = sig.args().ok()?;
            Some((a.id().clone(), Some(a.unit().clone())))
        })),
        tokio::spawn(drain(removed, pending.clone(), wake.clone(), |sig| {
            Some((sig.args().ok()?.id().clone(), None))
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
                let batch = std::mem::take(&mut *pending.lock());
                for (id, path) in batch {
                    match path {
                        Some(path) => ctl.on_new(&id, path.as_ref()).await,
                        None => ctl.on_removed(&id).await,
                    }
                }
            }
        }
    }
    for r in &readers {
        r.abort();
    }
}
