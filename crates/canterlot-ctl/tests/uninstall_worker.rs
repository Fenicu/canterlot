//! Удаление воркера: живые сессии останавливают его без `--force`, тождество и данные
//! остаются без `--purge`, а `--purge` не ходит по подложенным ссылкам.

mod support;

use std::path::Path;

use canterlot_ctl::{
    cli::UninstallArgs,
    error::CtlError,
    layout::Layout,
    runner::{FakeRunner, Output},
    uninstall::uninstall_worker,
};
use support::{MACHINE, home_of, host};

struct Installed {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    layout: Layout,
}

fn installed() -> Installed {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let home = home_of(&root);
    let layout = Layout::new(root.clone(), Some(home.clone()));
    let config = layout.worker_config_dir();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("worker.toml"),
        format!("machine_id = \"{MACHINE}\"\n"),
    )
    .unwrap();
    std::fs::write(config.join("token"), "token").unwrap();
    std::fs::create_dir_all(layout.worker_unit().parent().unwrap()).unwrap();
    std::fs::write(layout.worker_unit(), "[Unit]\n").unwrap();
    let bin = layout.worker_releases().join("1.2.3/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("canterlot-worker"), "worker").unwrap();
    std::os::unix::fs::symlink(Path::new("releases/1.2.3"), layout.worker_current()).unwrap();
    let ctl = layout.worker_opt().join("ctl/1.2.3/canterlot");
    std::fs::create_dir_all(ctl.parent().unwrap()).unwrap();
    std::fs::write(&ctl, "ctl").unwrap();
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    std::os::unix::fs::symlink(&ctl, layout.worker_ctl_link()).unwrap();
    std::fs::create_dir_all(layout.worker_data_dir().join("store")).unwrap();
    Installed {
        _dir: dir,
        root,
        layout,
    }
}

fn worker_with(executions: &str) -> FakeRunner {
    let runner = FakeRunner::new();
    let body = format!(
        r#"{{"version":"1.2.3","connected":true,"hub_version":"1.2.3","executions":{executions}}}"#
    );
    runner.respond(move |cmd| {
        (cmd.args.first().map(String::as_str) == Some("status")).then(|| Output::ok(body.clone()))
    });
    runner
}

fn replace_link(layout: &Layout, target: &Path) {
    let link = layout.worker_ctl_link();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn collect_paths(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        out.push(path.clone());
        if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            collect_paths(&path, out);
        }
    }
}

#[tokio::test]
async fn uninstall_worker_removes_link_to_the_hub_host_utility() {
    let m = installed();
    replace_link(&m.layout, &m.layout.ctl_link());
    uninstall_worker(
        &UninstallArgs::default(),
        &m.layout,
        &worker_with("[]"),
        &host(),
    )
    .await
    .unwrap();
    assert!(std::fs::symlink_metadata(m.layout.worker_ctl_link()).is_err());
}

#[tokio::test]
async fn uninstall_worker_removes_a_dangling_link_to_the_hub_host_utility() {
    let m = installed();
    let absent = m.layout.ctl_link();
    assert!(!absent.exists());
    replace_link(&m.layout, &absent);
    uninstall_worker(
        &UninstallArgs::default(),
        &m.layout,
        &worker_with("[]"),
        &host(),
    )
    .await
    .unwrap();
    assert!(std::fs::symlink_metadata(m.layout.worker_ctl_link()).is_err());
}

#[tokio::test]
async fn uninstall_worker_keeps_a_link_to_a_foreign_utility() {
    let m = installed();
    let foreign = m.root.join("other/canterlot");
    replace_link(&m.layout, &foreign);
    uninstall_worker(
        &UninstallArgs::default(),
        &m.layout,
        &worker_with("[]"),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_link(m.layout.worker_ctl_link()).unwrap(),
        foreign
    );
}

#[tokio::test]
async fn uninstall_worker_keeps_a_regular_file_at_the_link_path() {
    let m = installed();
    let link = m.layout.worker_ctl_link();
    std::fs::remove_file(&link).unwrap();
    std::fs::write(&link, "a different utility").unwrap();
    uninstall_worker(
        &UninstallArgs::default(),
        &m.layout,
        &worker_with("[]"),
        &host(),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&link).unwrap(),
        "a different utility"
    );
}

#[tokio::test]
async fn uninstall_worker_refuses_live_sessions() {
    let m = installed();
    let runner = worker_with(r#"[{"id":"e1","attached":true}]"#);
    let err = uninstall_worker(&UninstallArgs::default(), &m.layout, &runner, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::SessionsAlive(1)), "{err}");
    assert!(m.layout.worker_unit().is_file());
    assert!(m.layout.worker_opt().is_dir());
    assert!(!runner.called("systemctl"));
}

#[tokio::test]
async fn uninstall_worker_refuses_supervisors_of_a_stopped_worker() {
    let m = installed();
    // Воркер не отвечает, но каталог исполнения на месте: сопровождение может жить.
    let runner = FakeRunner::new();
    runner.set_default(Output::failed(1, ""));
    std::fs::create_dir_all(m.layout.worker_data_dir().join("executions/e1")).unwrap();
    let err = uninstall_worker(&UninstallArgs::default(), &m.layout, &runner, &host())
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::SessionsAlive(1)), "{err}");
}

#[tokio::test]
async fn uninstall_worker_keeps_identity() {
    let m = installed();
    let runner = worker_with("[]");
    let report = uninstall_worker(&UninstallArgs::default(), &m.layout, &runner, &host())
        .await
        .unwrap();
    assert!(!m.layout.worker_unit().exists());
    assert!(!m.layout.worker_opt().exists());
    assert!(std::fs::symlink_metadata(m.layout.worker_ctl_link()).is_err());
    assert!(m.layout.worker_config_dir().join("token").is_file());
    assert!(m.layout.worker_data_dir().join("store").is_dir());
    let calls: Vec<String> = runner
        .calls()
        .iter()
        .map(|c| format!("{} {}", c.program, c.args.join(" ")))
        .collect();
    assert!(
        calls.contains(&"systemctl --user disable --now canterlot-worker".to_owned()),
        "{calls:?}"
    );
    let text = report.to_string();
    assert!(text.contains(&format!("--machine-id {MACHINE}")), "{text}");
    assert!(
        text.contains(&m.layout.worker_config_dir().display().to_string()),
        "{text}"
    );
}

#[tokio::test]
async fn worker_uninstall_prints_a_revoke_command_for_the_compose_hub() {
    let m = installed();
    let report = uninstall_worker(
        &UninstallArgs::default(),
        &m.layout,
        &worker_with("[]"),
        &host(),
    )
    .await
    .unwrap();
    let text = report.to_string();
    let want = format!(
        "sudo docker compose -f /etc/canterlot/compose/compose.yaml exec hub \
         /opt/canterlot/hub/current/bin/canterlot-hub machine revoke \
         --config /etc/canterlot/hub/hub.toml --machine-id {MACHINE}"
    );
    assert!(text.contains(&want), "{text}");
    assert!(text.contains("«Машины» → «Отозвать доступ»"), "{text}");
    assert!(!text.contains("`canterlot-hub machine revoke"), "{text}");
}

#[tokio::test]
async fn worker_uninstall_within_hub_host_does_not_offer_a_revoke_command() {
    let m = installed();
    let args = UninstallArgs {
        hub_host: true,
        ..UninstallArgs::default()
    };
    let report = uninstall_worker(&args, &m.layout, &worker_with("[]"), &host())
        .await
        .unwrap();
    let text = report.to_string();
    assert!(report.revoke_hint.is_none(), "{text}");
    assert!(!text.contains("Revoke the machine"), "{text}");
}

#[tokio::test]
async fn uninstall_worker_purge_does_not_follow_symlinks() {
    let m = installed();
    let outside = m.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "owner data").unwrap();
    std::os::unix::fs::symlink(&outside, m.layout.worker_data_dir().join("planted")).unwrap();
    let runner = worker_with("[]");
    let args = UninstallArgs {
        purge: true,
        force: false,
        ..UninstallArgs::default()
    };

    let mut wrong = host();
    wrong.answer = Some("another-host".into());
    let err = uninstall_worker(&args, &m.layout, &runner, &wrong)
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::ConfirmationMismatch(_)), "{err}");
    assert!(
        m.layout.worker_unit().is_file(),
        "changed before confirmation"
    );

    let mut confirmed = host();
    confirmed.answer = Some(confirmed.hostname.clone());
    uninstall_worker(&args, &m.layout, &runner, &confirmed)
        .await
        .unwrap();
    assert!(!m.layout.worker_config_dir().exists());
    assert!(!m.layout.worker_data_dir().exists());
    assert_eq!(
        std::fs::read_to_string(outside.join("keep")).unwrap(),
        "owner data"
    );
}

#[tokio::test]
async fn uninstall_worker_purge_leaves_nothing_of_canterlot_in_the_home() {
    let m = installed();
    let args = UninstallArgs {
        purge: true,
        ..UninstallArgs::default()
    };
    let mut confirmed = host();
    confirmed.answer = Some(confirmed.hostname.clone());
    uninstall_worker(&args, &m.layout, &worker_with("[]"), &confirmed)
        .await
        .unwrap();
    let mut paths = Vec::new();
    collect_paths(m.layout.home.as_deref().unwrap(), &mut paths);
    let left: Vec<_> = paths
        .iter()
        .filter(|p| p.to_string_lossy().contains("canterlot"))
        .collect();
    assert!(left.is_empty(), "{left:?} in {paths:?}");
    assert!(!m.layout.worker_ctl_link().exists());
}
