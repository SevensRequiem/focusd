use std::collections::HashMap;
use std::future::poll_fn;
use std::pin::Pin;

use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{debug, warn};
use zbus::export::futures_core::Stream;
use zbus::fdo::{self, PropertiesProxy};
use zbus::proxy::{CacheProperties, MethodFlags};
use zbus::{Connection, Proxy};

use crate::sched::is_auth_error;
use crate::state::Shared;

const NAME: &str = "org.scx.Loader";
const PATH: &str = "/org/scx/Loader";
const MAX_SCHEDULERS: usize = 256;

#[derive(Debug)]
pub enum Cmd {
    Refresh,
    Start(String, u32),
    Switch(String, u32),
    Stop,
    Restore,
    StartWithArgs(String, Vec<String>),
    SwitchWithArgs(String, Vec<String>),
}

#[derive(Default)]
struct Modes {
    modes: HashMap<String, Vec<u32>>,
    args: HashMap<String, Vec<(u32, Vec<String>)>>,
}

/// Polkit refusals get their own wording, everything else is shown as zbus words it.
fn explain(e: &zbus::Error) -> String {
    let denied = match e {
        zbus::Error::MethodError(name, _, _) => is_auth_error(name.as_str()),
        zbus::Error::FDO(f) => matches!(
            **f,
            fdo::Error::AccessDenied(_)
                | fdo::Error::AuthFailed(_)
                | fdo::Error::InteractiveAuthorizationRequired(_)
        ),
        _ => false,
    };
    if denied {
        format!("not authorized (the password prompt was cancelled or refused): {e}")
    } else {
        e.to_string()
    }
}

async fn recv<S: Stream>(s: &mut Option<Pin<Box<S>>>) -> Option<S::Item> {
    match s {
        Some(s) => poll_fn(|cx| s.as_mut().poll_next(cx)).await,
        None => std::future::pending().await,
    }
}

async fn connect() -> zbus::Result<(Proxy<'static>, PropertiesProxy<'static>)> {
    let conn = Connection::system().await?;
    let proxy = zbus::proxy::Builder::new(&conn)
        .destination(NAME)
        .path(PATH)
        .interface(NAME)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let props = PropertiesProxy::builder(&conn)
        .destination(NAME)
        .path(PATH)
        .build()
        .await?;
    Ok((proxy, props))
}

async fn refresh(shared: &Shared, p: &Proxy<'_>, cache: &mut Modes) {
    let read = async {
        let mut supported: Vec<String> = p.get_property("SupportedSchedulers").await?;
        supported.truncate(MAX_SCHEDULERS);
        let current: String = p.get_property("CurrentScheduler").await?;
        let mode: u32 = p.get_property("SchedulerMode").await?;
        let args: Vec<String> = p.get_property("CurrentSchedulerArgs").await?;
        let default_sched: String = p.get_property("DefaultScheduler").await.unwrap_or_default();
        let default_mode: u32 = p.get_property("DefaultMode").await.unwrap_or_default();
        for s in &supported {
            if cache.modes.contains_key(s) {
                continue;
            }
            let loaded = async {
                let modes: Vec<u32> = p.call("SchedulerModes", &s.as_str()).await?;
                let args: Vec<(u32, Vec<String>)> =
                    p.call("SchedulerModeArgs", &s.as_str()).await?;
                zbus::Result::Ok((modes, args))
            };
            match loaded.await {
                Ok((modes, args)) => {
                    cache.modes.insert(s.clone(), modes);
                    cache.args.insert(s.clone(), args);
                }
                Err(e) => warn!(scheduler = %s, error = %e, "reading modes failed"),
            }
        }
        zbus::Result::Ok((supported, current, mode, args, default_sched, default_mode))
    };
    match read.await {
        Ok((supported, current, mode, args, default_sched, default_mode)) => {
            shared.update(|s| {
                let v = &mut s.scx;
                v.error = None;
                (v.supported, v.current, v.mode, v.args) = (supported, current, mode, args);
                (v.default_sched, v.default_mode) = (default_sched, default_mode);
                v.modes.clone_from(&cache.modes);
                v.mode_args.clone_from(&cache.args);
            });
        }
        Err(e) => {
            debug!(error = %e, "scx_loader unreadable");
            shared.update(|s| {
                s.scx.error = Some(format!("scx_loader: {}", explain(&e)));
                s.scx.supported.clear();
                s.scx.current.clear();
            });
        }
    }
}

async fn apply(p: &Proxy<'_>, cmd: Cmd) -> (String, zbus::Result<()>) {
    const AUTH: MethodFlags = MethodFlags::ALLOW_INTERACTIVE_AUTH;
    match cmd {
        Cmd::Refresh => (String::new(), Ok(())),
        Cmd::Start(s, m) => (
            format!("Started {s}, mode {m}"),
            p.call_with_flags::<_, _, ()>("StartScheduler", AUTH, &(&s, m))
                .await
                .map(drop),
        ),
        Cmd::Switch(s, m) => (
            format!("Switched to {s}, mode {m}"),
            p.call_with_flags::<_, _, ()>("SwitchScheduler", AUTH, &(&s, m))
                .await
                .map(drop),
        ),
        Cmd::Stop => (
            "Stopped the scheduler".into(),
            p.call_with_flags::<_, _, ()>("StopScheduler", AUTH, &())
                .await
                .map(drop),
        ),
        Cmd::Restore => (
            "Restored the default scheduler".into(),
            p.call_with_flags::<_, _, ()>("RestoreDefault", AUTH, &())
                .await
                .map(drop),
        ),
        Cmd::StartWithArgs(s, a) => (
            format!("Started {s} with {} argument(s)", a.len()),
            p.call_with_flags::<_, _, ()>("StartSchedulerWithArgs", AUTH, &(&s, &a))
                .await
                .map(drop),
        ),
        Cmd::SwitchWithArgs(s, a) => (
            format!("Switched to {s} with {} argument(s)", a.len()),
            p.call_with_flags::<_, _, ()>("SwitchSchedulerWithArgs", AUTH, &(&s, &a))
                .await
                .map(drop),
        ),
    }
}

pub async fn run(shared: Shared, mut cmds: UnboundedReceiver<Cmd>) {
    let (proxy, props) = match connect().await {
        Ok(c) => c,
        Err(e) => {
            shared.update(|s| s.scx.error = Some(format!("system bus: {}", explain(&e))));
            return;
        }
    };
    let mut changes = props.receive_properties_changed().await.ok().map(Box::pin);
    let mut cache = Modes::default();
    refresh(&shared, &proxy, &mut cache).await;
    loop {
        tokio::select! {
            change = recv(&mut changes) => {
                if change.is_none() {
                    changes = None;
                }
                refresh(&shared, &proxy, &mut cache).await;
            }
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else { return };
                if !matches!(cmd, Cmd::Refresh) {
                    shared.update(|s| (s.scx.busy, s.scx.result) = (true, None));
                    let (done, res) = apply(&proxy, cmd).await;
                    let result = res.map(|()| done).map_err(|e| explain(&e));
                    shared.update(|s| (s.scx.busy, s.scx.result) = (false, Some(result)));
                }
                refresh(&shared, &proxy, &mut cache).await;
            }
        }
    }
}
