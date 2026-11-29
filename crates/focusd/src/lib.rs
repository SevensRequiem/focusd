#![cfg_attr(test, expect(clippy::unwrap_used, reason = "tests may unwrap"))]

pub mod kwin;
pub mod script;
pub mod service;

use std::future::poll_fn;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use focus_core::{config_path, current_uid, load_config};
use parking_lot::Mutex;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing::{error, info, warn};
use zbus::export::futures_core::Stream;
use zbus::fdo::DBusProxy;
use zbus::{Connection, connection};

use service::{Focusd, KWIN, NAME, PATH, Shared};

async fn next<S: Stream>(s: &mut std::pin::Pin<&mut S>) -> Option<S::Item> {
    poll_fn(|cx| s.as_mut().poll_next(cx)).await
}

async fn load_script(conn: &Connection) {
    let res = async {
        let dir =
            script::runtime_dir().context("XDG_RUNTIME_DIR is not set to an absolute path")?;
        let path = tokio::task::spawn_blocking(move || script::write_script(&dir))
            .await?
            .context("writing the KWin script")?;
        kwin::load(conn, &path).await
    }
    .await;
    if let Err(e) = res {
        error!(error = format!("{e:#}"), "loading the KWin script failed");
    }
}

/// Runs the daemon until SIGTERM or SIGINT.
///
/// # Errors
/// Fails if the bus, the name or the signal handlers can't be set up.
pub async fn run() -> anyhow::Result<()> {
    let uid = current_uid().context("reading own uid")?;
    let ncpus = std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
    let rules_path = config_path();
    let config = rules_path
        .as_deref()
        .map(|p| load_config(p, ncpus))
        .transpose()
        .unwrap_or_else(|e| {
            warn!(error = %e, "rules file is invalid, starting with defaults");
            None
        })
        .unwrap_or_default();
    let state = Arc::new(Mutex::new(Shared {
        config,
        focused_unit: String::new(),
    }));
    let (events, rx) = watch::channel(None);

    let conn = connection::Builder::session()
        .name(NAME)
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .method_timeout(Duration::from_secs(5))
        .serve_at(
            PATH,
            Focusd {
                state: Arc::clone(&state),
                events,
                rules_path,
                ncpus,
            },
        )
        .build()
        .await
        .context("connecting to the session bus")?;
    tokio::spawn(service::run_worker(
        rx,
        state,
        zbus::object_server::SignalEmitter::new(&conn, PATH)?,
        uid,
    ));

    let bus = DBusProxy::new(&conn).await?;
    let changes = bus
        .receive_name_owner_changed_with_args(&[(0, KWIN)])
        .await?;
    let mut changes = pin!(changes);
    if bus
        .name_has_owner(zbus::names::BusName::from_static_str(KWIN)?)
        .await?
    {
        load_script(&conn).await;
    }

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    info!("focusd running");
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = int.recv() => break,
            change = next(&mut changes) => {
                let Some(change) = change else { break };
                let Ok(args) = change.args() else { continue };
                if args.name().as_str() == KWIN && args.new_owner().is_some() {
                    info!("KWin appeared, loading script");
                    load_script(&conn).await;
                }
            }
        }
    }
    kwin::unload(&conn).await;
    Ok(())
}
