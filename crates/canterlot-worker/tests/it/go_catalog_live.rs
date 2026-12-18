#![forbid(unsafe_code)]

//! L2: настоящие Pi 1.10.0 и OpenCode 2.6.3 на изолированном стенде раннера.
//! Только отсоединённое непривилегированное окружение, loopback/offline и
//! синтетические ключи; без входа, платных запросов и рабочего состояния.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use canterlot_worker::{
    adapter::{opencode::go_catalog as opencode_catalog, pi::go_catalog as pi_catalog},
    config::{OpenCodeConfig, PiConfig},
    go_profiles::GoProfiles,
};
use tempfile::TempDir;
use uuid::Uuid;

const KEY_A: &str = "SYNTHETIC-GO-CATALOG-KEY-A-0001";
const KEY_B: &str = "SYNTHETIC-GO-CATALOG-KEY-B-0002";

fn require_isolated_runner() {
    assert_eq!(
        std::env::var("CANTERLOT_GO_L2_ISOLATED").as_deref(),
        Ok("1"),
        "CANTERLOT_GO_L2_ISOLATED=1 is required for real Go catalog tests"
    );
    assert_ne!(
        rustix::process::geteuid().as_raw(),
        0,
        "real Go catalog tests must run as a non-root user"
    );
}

fn locked_root() -> TempDir {
    let root = tempfile::tempdir().expect("fixture root");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("private root");
    root
}

fn data_dir(root: &Path) -> PathBuf {
    let data = root.join("store");
    fs::create_dir_all(&data).expect("data dir");
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("private data");
    data
}

fn tmpfs_root() -> PathBuf {
    let base = Path::new("/dev/shm");
    assert!(base.is_dir(), "/dev/shm must be a writable tmpfs");
    let path = base.join(format!("canterlot-go-catalog-{}", Uuid::now_v7()));
    fs::create_dir(&path).expect("private tmpfs fixture");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("private tmpfs mode");
    path
}

fn executable(var: &str) -> PathBuf {
    let value = std::env::var_os(var).unwrap_or_else(|| panic!("{var} is required"));
    let path = PathBuf::from(value);
    assert!(path.is_absolute(), "{var} must be absolute");
    assert!(
        fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0),
        "{var} must point to an executable file"
    );
    path
}

fn assert_no_process_cwd_under(root: &Path) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let cwd = format!("/proc/{pid}/cwd");
        if let Ok(target) = fs::read_link(cwd)
            && target.starts_with(root)
        {
            panic!(
                "probe left a process with cwd under fixture: {}",
                target.display()
            );
        }
    }
}

#[tokio::test]
#[ignore = "L2: настоящий pi 1.10.0, см. заголовок файла"]
async fn real_named_pi_catalog_lists_only_profile_go_models_and_releases_guard() {
    require_isolated_runner();
    let pi = executable("CANTERLOT_PI_EXECUTABLE");
    let root = locked_root();
    let data = data_dir(root.path());
    let profiles = GoProfiles::new(&data);
    let profile = profiles
        .create(
            "pi-catalog",
            &["pi".to_owned()],
            true,
            true,
            KEY_A.as_bytes(),
        )
        .expect("create synthetic profile");
    let owner = root.path().join("owner");
    fs::create_dir_all(owner.join("extensions")).unwrap();
    fs::write(
        owner.join("extensions/trusted.js"),
        b"export default function () {}\n",
    )
    .unwrap();
    fs::write(
        owner.join("settings.json"),
        r#"{"steeringMode":"all","unknownKey":true}"#,
    )
    .unwrap();
    fs::write(
        owner.join("auth.json"),
        r#"{"opencode-go":{"type":"api_key","key":"SYNTHETIC-HOSTILE-OWNER-KEY"}}"#,
    )
    .unwrap();
    fs::write(
        owner.join("models.json"),
        r#"{"providers":{"opencode-go":{"models":[{"id":"trap-model"}]},"trap":{"models":[{"id":"trap"}]}}}"#,
    )
    .unwrap();
    let cfg = PiConfig {
        executable: pi,
        agent_dir: Some(owner),
        ..PiConfig::default()
    };
    let runtime = tmpfs_root();
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        pi_catalog::probe_named_models(
            &cfg,
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
            &runtime,
            &data,
        ),
    )
    .await
    .expect("pi catalog probe finishes");
    let models = result.expect("real Pi lists Go models");
    assert!(!models.is_empty());
    assert!(models.windows(2).all(|pair| pair[0].model < pair[1].model));
    assert!(models.iter().all(|model| {
        model.model.starts_with("opencode-go/")
            && canterlot_proto::go_declarations::valid_launch_model(&model.model)
            && !model.efforts.is_empty()
            && model.efforts.windows(2).all(|pair| pair[0] < pair[1])
            && model
                .efforts
                .iter()
                .any(|effort| effort == &model.default_effort)
    }));
    let by_name = |name: &str| {
        models
            .iter()
            .find(|model| model.model == name)
            .unwrap_or_else(|| panic!("known Pi Go model {name}"))
    };
    let deepseek = by_name("opencode-go/deepseek-v4.1-flash");
    assert_eq!(
        deepseek
            .efforts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["high", "low", "max"]
    );
    assert_eq!(deepseek.default_effort, "high");
    let kimi = by_name("opencode-go/kimi-k3.1-pro");
    assert_eq!(
        kimi.efforts.iter().map(String::as_str).collect::<Vec<_>>(),
        ["high", "low", "max"]
    );
    // У этой модели состояние задаёт недефолтный max, а не первый high.
    assert_eq!(kimi.default_effort, "max");
    assert!(
        !models
            .iter()
            .any(|model| model.model.contains("trap-model"))
    );
    assert_no_process_cwd_under(&root.path().join("store"));
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            KEY_B.as_bytes(),
        )
        .expect("probe releases lease and guard for rotation");
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    let _ = fs::remove_dir_all(&runtime);
}

#[tokio::test]
#[ignore = "L2: настоящий opencode 2.6.3, см. заголовок файла"]
async fn real_named_opencode_catalog_lists_only_profile_go_models_without_leaks() {
    require_isolated_runner();
    let opencode = executable("CANTERLOT_OPENCODE_BIN");
    let root = locked_root();
    let data = data_dir(root.path());
    let profiles = GoProfiles::new(&data);
    let profile = profiles
        .create(
            "oc-catalog",
            &["opencode".to_owned()],
            true,
            true,
            KEY_A.as_bytes(),
        )
        .expect("create synthetic profile");
    let cfg = OpenCodeConfig {
        executable: opencode.clone(),
        ..OpenCodeConfig::default()
    };
    let models = tokio::time::timeout(
        Duration::from_secs(120),
        opencode_catalog::probe_named_models(
            &cfg,
            &profiles,
            &profile.account,
            &profile.profile_id,
            &profile.binding_revision,
            &data,
        ),
    )
    .await
    .expect("opencode catalog probe finishes")
    .expect("real OpenCode lists Go models");
    assert!(!models.is_empty());
    assert!(models.windows(2).all(|pair| pair[0].model < pair[1].model));
    assert!(models.iter().all(|model| {
        model.model.starts_with("opencode-go/")
            && canterlot_proto::go_declarations::valid_launch_model(&model.model)
            && !model.efforts.is_empty()
            && model.efforts.windows(2).all(|pair| pair[0] < pair[1])
            && model.default_effort == "default"
            && model.efforts.iter().any(|effort| effort == "default")
    }));
    let by_name = |name: &str| {
        models
            .iter()
            .find(|model| model.model == name)
            .unwrap_or_else(|| panic!("known OpenCode Go model {name}"))
    };
    let deepseek = by_name("opencode-go/deepseek-v4.1-flash");
    assert_eq!(
        deepseek
            .efforts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["default", "high", "low", "max"]
    );
    assert_eq!(deepseek.default_effort, "default");
    let minimax = by_name("opencode-go/minimax-m3");
    assert_eq!(
        minimax
            .efforts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["default", "none", "thinking"]
    );
    assert_eq!(minimax.default_effort, "default");
    let gemini = by_name("opencode-go/gemini-4-argon");
    assert_eq!(
        gemini
            .efforts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["default", "high", "low", "medium"]
    );
    assert_eq!(gemini.default_effort, "default");
    let single = by_name("opencode-go/iceman-contributor-free");
    assert_eq!(
        single
            .efforts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["default"]
    );
    assert_eq!(single.default_effort, "default");
    assert_no_process_cwd_under(&data);
    let rotated = profiles
        .rotate(
            &profile.account,
            &profile.binding_revision,
            true,
            true,
            true,
            KEY_B.as_bytes(),
        )
        .expect("probe releases lease and guard for rotation");
    assert_ne!(rotated.binding_revision, profile.binding_revision);
    let rotated_models = tokio::time::timeout(
        Duration::from_secs(120),
        opencode_catalog::probe_named_models(
            &cfg,
            &profiles,
            &rotated.account,
            &rotated.profile_id,
            &rotated.binding_revision,
            &data,
        ),
    )
    .await
    .expect("rotated opencode catalog probe finishes")
    .expect("rotated OpenCode lists Go models");
    assert_eq!(rotated_models, models);

    let missing = OpenCodeConfig {
        executable: root.path().join("missing-opencode"),
        ..OpenCodeConfig::default()
    };
    let missing_result = tokio::time::timeout(
        Duration::from_secs(15),
        opencode_catalog::probe_named_models(
            &missing,
            &profiles,
            &rotated.account,
            &rotated.profile_id,
            &rotated.binding_revision,
            &data,
        ),
    )
    .await
    .expect("missing executable probe is bounded");
    assert_eq!(
        missing_result,
        Err(opencode_catalog::OpenCodeCatalogError::Missing)
    );
}
