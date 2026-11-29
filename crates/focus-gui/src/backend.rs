use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::Context;
use focus_core::{config_path, current_uid};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{MissedTickBehavior, interval};
use zbus::export::futures_core::Stream;
use zbus::{Connection, Proxy};

use crate::cgroups::Sampler;
use crate::editor;
use crate::scx;
use crate::state::Shared;

const NAME: &str = "moe.requiem.Focusd";
const PATH: &str = "/moe/requiem/Focusd";
const IFACE: &str = "moe.requiem.Focusd1";

#[derive(Debug)]
pub enum Cmd {
    LoadRules,
    SaveRules(String),
    Reload,
}

/// What the UI sends to the background thread.
pub struct Tx {
    pub focusd: UnboundedSender<Cmd>,
    pub scx: UnboundedSender<scx::Cmd>,
}

#[must_use]
pub fn ncpus() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
}

/// Starts the one background thread that owns every D-Bus call and every file read.
///
/// # Errors
/// Fails if the uid can't be read or the thread or runtime can't start.
pub fn spawn(shared: Shared) -> anyhow::Result<Tx> {
    let uid = current_uid().context("reading own uid")?;
    let (focusd_tx, focusd_rx) = unbounded_channel();
    let (scx_tx, scx_rx) = unbounded_channel();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?;
    std::thread::Builder::new()
        .name("focus-gui-bus".into())
        .spawn(move || {
            rt.block_on(async {
                tokio::join!(
                    sampler(shared.clone(), uid),
                    focusd(shared.clone(), focusd_rx),
                    scx::run(shared, scx_rx),
                );
            });
        })
        .context("starting the background thread")?;
    Ok(Tx {
        focusd: focusd_tx,
        scx: scx_tx,
    })
}

async fn sampler(shared: Shared, uid: u32) {
    let mut sampler = Sampler::new(uid, ncpus());
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Ok((back, units)) = tokio::task::spawn_blocking(move || {
            let units = sampler.sample();
            (sampler, units)
        })
        .await
        else {
            return;
        };
        sampler = back;
        shared.update(|s| s.units = units);
    }
}

async fn recv<S: Stream>(s: &mut Option<Pin<Box<S>>>) -> Option<S::Item> {
    match s {
        Some(s) => poll_fn(|cx| s.as_mut().poll_next(cx)).await,
        None => std::future::pending().await,
    }
}

async fn connect() -> zbus::Result<Proxy<'static>> {
    let conn = Connection::session().await?;
    Proxy::new(&conn, NAME, PATH, IFACE).await
}

async fn status(shared: &Shared, proxy: Option<&Proxy<'_>>) {
    let reply = match proxy {
        Some(p) => p
            .call::<_, _, (String, Vec<(String, u32, String)>)>("Status", &())
            .await
            .map_err(|e| e.to_string()),
        None => Err("no session bus".into()),
    };
    shared.update(|s| match reply {
        Ok((focused, managed)) => {
            s.focusd_error = None;
            (s.focused, s.managed) = (focused, managed);
        }
        Err(e) => {
            s.focusd_error = Some(format!("focusd: {e}"));
            s.focused.clear();
            s.managed.clear();
        }
    });
}

async fn reload(proxy: Option<&Proxy<'_>>) -> Result<(), String> {
    let p = proxy.ok_or("no session bus")?;
    p.call::<_, _, ()>("Reload", &())
        .await
        .map_err(|e| e.to_string())
}

async fn load_rules(shared: &Shared, path: Option<PathBuf>) {
    let loaded = match path {
        Some(p) => tokio::task::spawn_blocking(move || editor::load(&p).map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r),
        None => Err("no config directory: set XDG_CONFIG_HOME or HOME".into()),
    };
    shared.update(|s| match loaded {
        Ok(text) => {
            s.rules_text = text;
            s.rules_gen += 1;
            s.rules_loaded = true;
        }
        Err(e) => {
            s.rules_loaded = false;
            s.rules_result = Some(Err(format!("loading rules: {e}")));
        }
    });
}

async fn save_rules(
    shared: &Shared,
    proxy: Option<&Proxy<'_>>,
    path: Option<PathBuf>,
    text: String,
) {
    let saved = match path {
        Some(p) => {
            let ncpus = ncpus();
            tokio::task::spawn_blocking(move || editor::save(&p, &text, ncpus))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
        }
        None => Err("no config directory: set XDG_CONFIG_HOME or HOME".into()),
    };
    let result = match saved {
        Ok(()) => match reload(proxy).await {
            Ok(()) => Ok("Saved. focusd reloaded the rules.".to_owned()),
            Err(e) => Err(format!("Saved, but focusd's Reload failed: {e}")),
        },
        Err(e) => Err(e),
    };
    shared.update(|s| s.rules_result = Some(result));
}

async fn focusd(shared: Shared, mut cmds: UnboundedReceiver<Cmd>) {
    let path = config_path();
    let proxy = match connect().await {
        Ok(p) => Some(p),
        Err(e) => {
            shared.update(|s| s.focusd_error = Some(format!("session bus: {e}")));
            None
        }
    };
    let mut signals = match &proxy {
        Some(p) => p.receive_signal("FocusChanged").await.ok().map(Box::pin),
        None => None,
    };
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    load_rules(&shared, path.clone()).await;
    loop {
        tokio::select! {
            _ = tick.tick() => status(&shared, proxy.as_ref()).await,
            signal = recv(&mut signals) => {
                if signal.is_none() {
                    signals = None;
                }
                status(&shared, proxy.as_ref()).await;
            }
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else { return };
                shared.update(|s| (s.rules_busy, s.rules_result) = (true, None));
                match cmd {
                    Cmd::LoadRules => load_rules(&shared, path.clone()).await,
                    Cmd::SaveRules(text) => {
                        save_rules(&shared, proxy.as_ref(), path.clone(), text).await;
                    }
                    Cmd::Reload => {
                        let r = reload(proxy.as_ref()).await.map(|()| "focusd reloaded the rules.".to_owned());
                        shared.update(|s| s.rules_result = Some(r));
                    }
                }
                shared.update(|s| s.rules_busy = false);
            }
        }
    }
}
