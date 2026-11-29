use std::path::Path;

use tracing::{info, warn};
use zbus::{Connection, proxy};

pub const SCRIPT_NAME: &str = "focusd";

#[proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting"
)]
trait Scripting {
    #[zbus(name = "isScriptLoaded")]
    fn is_script_loaded(&self, name: &str) -> zbus::Result<bool>;
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str, name: &str) -> zbus::Result<i32>;
    #[zbus(name = "unloadScript")]
    fn unload_script(&self, name: &str) -> zbus::Result<bool>;
    #[zbus(name = "start")]
    fn start(&self) -> zbus::Result<()>;
}

/// Loads and starts the script at `path`, unloading a leftover one first.
///
/// # Errors
/// Any `D-Bus` failure, or `KWin` refusing the script.
pub async fn load(conn: &Connection, path: &Path) -> anyhow::Result<()> {
    let scripting = ScriptingProxy::new(conn).await?;
    if scripting.is_script_loaded(SCRIPT_NAME).await? {
        info!("unloading leftover KWin script");
        scripting.unload_script(SCRIPT_NAME).await?;
    }
    let path = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("script path is not UTF-8"))?;
    let id = scripting.load_script(path, SCRIPT_NAME).await?;
    anyhow::ensure!(id >= 0, "KWin refused to load the script (id {id})");
    scripting.start().await?;
    info!(id, "KWin script loaded");
    Ok(())
}

pub async fn unload(conn: &Connection) {
    let res = async {
        ScriptingProxy::new(conn)
            .await?
            .unload_script(SCRIPT_NAME)
            .await
    }
    .await;
    if let Err(e) = res {
        warn!(error = %e, "unloading KWin script failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs a session bus with KWin"]
    async fn load_and_unload_on_live_kwin() {
        let conn = Connection::session().await.unwrap();
        let dir = crate::script::runtime_dir().unwrap();
        let path = crate::script::write_script(&dir).unwrap();
        load(&conn, &path).await.unwrap();
        let s = ScriptingProxy::new(&conn).await.unwrap();
        assert!(s.is_script_loaded(SCRIPT_NAME).await.unwrap());
        unload(&conn).await;
        assert!(!s.is_script_loaded(SCRIPT_NAME).await.unwrap());
    }
}
