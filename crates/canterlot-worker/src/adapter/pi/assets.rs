//! Встроенные файлы загрузчика и гейта Pi, которые пишутся в каталог исполнения.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::adapter::pi::install::PiInstall;

const LAUNCHER: &str = include_str!("assets/launcher.mjs");
const GATE_FIRST: &str = include_str!("assets/gate-first.mjs");
const GATE: &str = include_str!("assets/gate.mjs");
const USAGE: &str = include_str!("assets/usage.mjs");

#[derive(Clone)]
pub struct PiAssets {
    pub launcher: PathBuf,
    pub first_gate: PathBuf,
    pub gate: PathBuf,
    pub control: PathBuf,
}

pub fn write_assets(exec_dir: &Path) -> io::Result<PiAssets> {
    fs::create_dir_all(exec_dir)?;
    let launcher = exec_dir.join("canterlot-pi-launcher.mjs");
    let first_gate = exec_dir.join("canterlot-pi-gate-first.mjs");
    let gate = exec_dir.join("canterlot-pi-gate.mjs");
    let control = exec_dir.join("pi-control.json");
    write_private(&launcher, LAUNCHER.as_bytes())?;
    write_private(&first_gate, GATE_FIRST.as_bytes())?;
    write_private(&gate, GATE.as_bytes())?;
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let control_json = serde_json::json!({
        "version": 1,
        "generation": 0,
        "nonce": nonce,
        "mode": "owner",
        "isolated": false,
        "mcp_allowed": [],
        "free_tools": [],
        "protected_paths": [],
    });
    write_private(&control, control_json.to_string().as_bytes())?;
    Ok(PiAssets {
        launcher,
        first_gate,
        gate,
        control,
    })
}

/// Расширение лимитов Kimi: пишется только для отдельной пробы, в сессии не попадает.
pub fn write_usage_extension(exec_dir: &Path) -> io::Result<PathBuf> {
    let path = exec_dir.join("canterlot-pi-usage.mjs");
    write_private(&path, USAGE.as_bytes())?;
    Ok(path)
}

pub fn launch_command(install: &PiInstall, assets: &PiAssets, args: &[OsString]) -> Command {
    let mut command = Command::new(&install.node);
    command
        .arg(&assets.launcher)
        .args(args)
        .env("CANTERLOT_PI_PACKAGE_DIR", &install.package_dir)
        .env("CANTERLOT_PI_CONTROL", &assets.control)
        .env("PI_OFFLINE", "1");
    command
}

fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    fs::write(path, contents)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::cli_versions::InstallMethod;
    use serde_json::Value;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use tempfile::TempDir;

    fn install() -> PiInstall {
        PiInstall {
            package_dir: PathBuf::from("/opt/pi"),
            node: PathBuf::from("/usr/bin/node"),
            version: (1, 7, 0),
            version_label: "1.7.0".into(),
            method: InstallMethod::Native,
        }
    }

    #[test]
    fn assets_are_written_0600_with_owner_control() {
        let dir = TempDir::new().unwrap();
        let assets = write_assets(dir.path()).unwrap();

        for path in [
            &assets.launcher,
            &assets.first_gate,
            &assets.gate,
            &assets.control,
        ] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        let control: Value = serde_json::from_slice(&fs::read(&assets.control).unwrap()).unwrap();
        assert_eq!(control["version"], 1);
        assert_eq!(control["generation"], 0);
        assert_eq!(control["mode"], "owner");
        let nonce = control["nonce"].as_str().unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(nonce.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn gate_javascript_policy_tests_pass() {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapter/pi/assets/gate.test.mjs");
        let status = Command::new("node")
            .arg(script)
            .status()
            .expect("node must be installed for the Pi gate tests");
        assert!(status.success());
    }

    #[test]
    fn usage_extension_javascript_tests_pass() {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapter/pi/assets/usage.test.mjs");
        let status = Command::new("node")
            .arg(script)
            .status()
            .expect("node must be installed for the Pi usage tests");
        assert!(status.success());
    }

    #[test]
    fn suggestion_javascript_tests_pass() {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapter/pi/assets/suggestion.test.mjs");
        let status = Command::new("node")
            .arg(script)
            .status()
            .expect("node must be installed for the Pi suggestion tests");
        assert!(status.success());
    }

    #[test]
    fn launch_command_runs_node_with_launcher_and_env() {
        let dir = TempDir::new().unwrap();
        let assets = PiAssets {
            launcher: dir.path().join("launcher.mjs"),
            first_gate: dir.path().join("gate-first.mjs"),
            gate: dir.path().join("gate.mjs"),
            control: dir.path().join("pi-control.json"),
        };
        let install = install();
        let args = vec![
            OsString::from("--agent-dir"),
            OsString::from("/srv/agent"),
            OsString::from("--session-dir"),
            OsString::from("/srv/sessions"),
        ];

        let command = launch_command(&install, &assets, &args);

        let std = command.as_std();
        assert_eq!(std.get_program(), OsStr::new("/usr/bin/node"));
        let got: Vec<&OsStr> = std.get_args().collect();
        assert_eq!(got.first().copied(), Some(assets.launcher.as_os_str()));
        assert_eq!(
            &got[1..],
            args.iter().map(OsString::as_os_str).collect::<Vec<_>>()
        );
        let env: HashMap<&OsStr, Option<&OsStr>> = std.get_envs().collect();
        assert_eq!(
            env.get(OsStr::new("CANTERLOT_PI_PACKAGE_DIR")),
            Some(&Some(install.package_dir.as_os_str()))
        );
        assert_eq!(
            env.get(OsStr::new("CANTERLOT_PI_CONTROL")),
            Some(&Some(assets.control.as_os_str()))
        );
        assert_eq!(
            env.get(OsStr::new("PI_OFFLINE")),
            Some(&Some(OsStr::new("1")))
        );
    }
}
