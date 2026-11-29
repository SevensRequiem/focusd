#![expect(clippy::unwrap_used, reason = "tests may unwrap")]

use std::process::Command;
use std::sync::Arc;

use focus_core::current_uid;
use focusd::control::Control;
use focusd::managed::Props;
use focusd::service::Shared;
use focusd::systemd::Systemd;
use parking_lot::Mutex;

struct Transient(String);

impl Drop for Transient {
    fn drop(&mut self) {
        let _ = Command::new("systemctl")
            .args(["--user", "stop", "--", &self.0])
            .status();
    }
}

#[tokio::test]
#[ignore = "needs the user systemd manager"]
async fn weight_and_quota_are_applied_and_restored() {
    let unit = format!("focusd-it-{}.service", std::process::id());
    let started = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--unit",
            &unit,
            "sleep",
            "30",
        ])
        .status()
        .unwrap();
    assert!(started.success());
    let _guard = Transient(unit.clone());

    let conn = zbus::Connection::session().await.unwrap();
    let uid = current_uid().unwrap();
    let sys = Systemd::new(&conn, uid).await.unwrap();
    assert!(
        sys.confirm_name(&unit).await.unwrap().is_some(),
        "the transient unit should sit under app.slice"
    );
    let ctl = Control {
        sys: sys.clone(),
        state: Arc::new(Mutex::new(Shared::default())),
        runtime_dir: None,
        uid,
    };

    let orig = sys.read_props(&unit).await.unwrap();
    let want = Props {
        weight: Some(777),
        quota: Some(250_000),
    };
    ctl.apply(&unit, want, "test").await;
    assert_eq!(sys.read_props(&unit).await.unwrap(), want);
    assert!(ctl.state.lock().managed.contains(&unit));

    ctl.apply(&unit, Props::default(), "").await;
    assert_eq!(sys.read_props(&unit).await.unwrap(), orig);
    assert!(!ctl.state.lock().managed.contains(&unit));

    ctl.apply(
        &unit,
        Props {
            weight: Some(300),
            quota: None,
        },
        "test",
    )
    .await;
    assert_eq!(sys.read_props(&unit).await.unwrap().weight, Some(300));
    ctl.restore_all().await;
    assert_eq!(sys.read_props(&unit).await.unwrap(), orig);
}
