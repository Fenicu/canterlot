use crate::{
    adapter::HarnessCatalog,
    config::WorkerConfig,
    machine::{
        cli_versions::HarnessVersion,
        slash_catalog::{CatalogEntry, EntryKind},
    },
};
use canterlot_proto::{
    limits::{MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS_PER_INPUT, MAX_MESSAGE_BYTES},
    worker::v1::{
        CatalogEntry as ProtoCatalogEntry, ControlUp, HarnessInfo, MachineReport, MissingCli,
        ModelInfo, control_up,
    },
};
use prost::Message as _;
use std::{
    collections::BTreeMap,
    fs::DirBuilder,
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
pub mod cgroup;
pub mod cgroup_isolation;
pub mod claude_history;
pub mod cli_versions;
pub mod codexbar;
pub mod go_catalog;
pub mod go_discovery;
pub mod go_native;
pub mod go_poll;
pub mod go_usage;
pub mod hotspots;
pub mod leaks;
pub mod limits;
pub mod mcp_config;
pub mod mcp_servers;
pub mod metrics;
pub(crate) mod nofollow;
pub mod owner_instructions;
pub mod precheck;
pub mod probe;
pub mod project_instructions;
pub mod share;
pub mod slash_catalog;
pub mod watch;
pub mod workdirs;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Новые поля версий уходят только хабу, объявившему `cli_versions_v1`.
/// Старый хаб получает прежнюю форму отчёта: пустые строки в добавленных полях.
pub fn gated_report(mut report: MachineReport, capabilities: &[String]) -> MachineReport {
    let go_v1 = capabilities.iter().any(|capability| {
        capability == canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1
    });
    if !go_v1 {
        report.go_declarations = None;
    }
    if !(go_v1
        && capabilities.iter().any(|capability| {
            capability == canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1
        }))
    {
        report.go_native_catalog = None;
    }
    // Ёмкость задач на месте видна только хабу, который их принимает.
    if !capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_JOBS_INPLACE_V1)
    {
        report.jobs_max_running = 0;
    }
    // Старый хаб не установленные CLI не хранит и не показывает.
    if !capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_CLI_MISSING_V1)
    {
        report.missing_clis.clear();
    }
    let versions = capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_CLI_VERSIONS_V1);
    let catalog = capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_SLASH_CATALOG_V1);
    // Старый хаб не знает пометки и маршрутизировал бы на мёртвые модели: её нет и в
    // отчёте, хотя воркер держит список сам.
    if !capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_OPENCODE_LOGIN_V1)
    {
        for harness in &mut report.harnesses {
            harness.auth_required.clear();
        }
    }
    if versions && catalog {
        return report;
    }
    for harness in &mut report.harnesses {
        if !versions {
            harness.installed_version.clear();
            harness.latest_version.clear();
            harness.min_version.clear();
            harness.update_command.clear();
        }
        if !catalog {
            harness.catalog.clear();
        }
    }
    report
}

/// Полный `ControlUp` с отчётом машины обязан помещаться в предел протокола.
/// Нативный каталог не урезается: при нехватке места поле опускается целиком,
/// а обычные поля отчёта остаются без изменений.
pub fn fit_report_budget(mut report: MachineReport) -> MachineReport {
    let total = ControlUp {
        msg: Some(control_up::Msg::MachineReport(report.clone())),
    }
    .encoded_len();
    if report.go_native_catalog.is_some() && total > MAX_MESSAGE_BYTES {
        tracing::warn!(
            kind = "go_native_catalog_over_protocol_limit",
            "native Go catalog omitted from machine report: complete ControlUp exceeds protocol limit"
        );
        report.go_native_catalog = None;
    }
    report
}

pub fn build_report(config: &WorkerConfig, catalog: &[HarnessCatalog]) -> MachineReport {
    build_report_with_versions(config, catalog, &BTreeMap::new())
}

/// Отчёт с версиями CLI, собранными пробами старта. Без записи о харнессе поля пусты.
pub fn build_report_with_versions(
    config: &WorkerConfig,
    catalog: &[HarnessCatalog],
    versions: &BTreeMap<String, HarnessVersion>,
) -> MachineReport {
    build_report_with_extras(config, catalog, versions, &BTreeMap::new())
}

fn proto_catalog(entries: &[CatalogEntry]) -> Vec<ProtoCatalogEntry> {
    entries
        .iter()
        .map(|entry| ProtoCatalogEntry {
            name: entry.name.clone(),
            description: entry.description.clone(),
            kind: match entry.kind {
                EntryKind::Command => "command",
                EntryKind::Skill => "skill",
            }
            .into(),
            argument_hint: entry.argument_hint.clone(),
        })
        .collect()
}

/// Отчёт с каталогом slash-команд, собранным фоновыми пробами.
pub fn build_report_with_extras(
    config: &WorkerConfig,
    catalog: &[HarnessCatalog],
    versions: &BTreeMap<String, HarnessVersion>,
    catalogs: &BTreeMap<String, Vec<CatalogEntry>>,
) -> MachineReport {
    let mut roots: Vec<_> = config
        .execution
        .allowed_workdir_roots
        .iter()
        .filter_map(|r| r.canonicalize().ok())
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    roots.sort();
    roots.dedup();
    MachineReport {
        worker_version: env!("CARGO_PKG_VERSION").into(),
        allowed_roots: roots,
        harnesses: catalog
            .iter()
            .map(|c| {
                let version = versions.get(c.harness);
                HarnessInfo {
                    harness: c.harness.into(),
                    provider: c.provider.into(),
                    title: c.title.into(),
                    images: c.images,
                    settings_midsession: c.settings_midsession,
                    settings_midsession_effort: Some(c.settings_midsession_effort),
                    goals: c.goals,
                    account: config.account_for_harness(c.harness).into(),
                    installed_version: version.map_or_else(String::new, |v| v.installed.clone()),
                    latest_version: if config.container.enabled {
                        String::new()
                    } else {
                        version.map_or_else(String::new, |v| v.latest.clone())
                    },
                    min_version: version.map_or_else(String::new, |v| v.minimum.clone()),
                    update_command: if config.container.enabled {
                        cli_versions::container_update_command(c.harness)
                    } else {
                        version.map_or_else(String::new, |v| v.update_command.clone())
                    },
                    catalog: catalogs
                        .get(c.harness)
                        .map(|entries| proto_catalog(entries))
                        .unwrap_or_default(),
                    permission_modes: c.permission_modes.iter().map(|s| (*s).into()).collect(),
                    sandbox_unavailable: c.sandbox_unavailable.into(),
                    auth_required: c
                        .auth_required
                        .iter()
                        .map(
                            |mark| canterlot_proto::worker::v1::ProviderAuthRequirement {
                                provider: mark.provider.clone(),
                                reason: mark.reason.clone(),
                            },
                        )
                        .collect(),
                    models: c
                        .models
                        .iter()
                        .map(|m| ModelInfo {
                            id: m.id.clone(),
                            title: m.title.clone(),
                            efforts: m.efforts.to_vec(),
                            images: m.images,
                            context_window: m.context_window,
                            free: m.free,
                        })
                        .collect(),
                }
            })
            .collect(),
        max_attachment_bytes: MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: MAX_ATTACHMENTS_PER_INPUT as u32,
        containment: if config.container.enabled {
            "container".into()
        } else {
            "tree".into()
        },
        os: os_line(),
        home_dir: std::env::home_dir()
            .filter(|home| home.is_absolute())
            .and_then(|home| home.to_str().map(str::to_owned))
            .unwrap_or_default(),
        worktree_root: worktree_root(&config.data_dir),
        memory_work_roots: std::env::home_dir()
            .filter(|home| home.is_absolute())
            .map(|home| crate::memory_scope::canonical_roots(&config.memory.work_roots, &home))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|root| root.to_str().map(str::to_owned))
            .collect(),
        jobs_max_running: config.jobs.max_running(),
        missing_clis: missing_clis(config, catalog),
        go_declarations: None,
        go_native_catalog: None,
    }
}

/// CLI, обещанные образом контейнера и не установленные. На нативном воркере манифеста нет:
/// там отсутствующий CLI в отчёт не попадает. Выключенный в конфигурации и прошедший пробу
/// харнесс не называется.
fn missing_clis(config: &WorkerConfig, catalog: &[HarnessCatalog]) -> Vec<MissingCli> {
    if !config.container.enabled {
        return Vec::new();
    }
    let Some(prefix) = config.container.cli_prefix() else {
        return Vec::new();
    };
    crate::cli_install::missing(&config.container.cli_manifest, &prefix)
        .into_iter()
        .filter(|cli| match cli.harness {
            "claude_code" => config.claude_code.is_some(),
            "codex" => config.codex.is_some(),
            "opencode" => config.opencode.is_some(),
            "pi" => config.pi.is_some(),
            _ => false,
        })
        .filter(|cli| catalog.iter().all(|entry| entry.harness != cli.harness))
        .map(|cli| MissingCli {
            harness: cli.harness.into(),
            title: cli.title.into(),
            error: cli.error,
        })
        .collect()
}

/// Корень изолированных рабочих копий: личный каталог воркера; пусто, если создать не удалось.
pub fn worktree_root(data_dir: &Path) -> String {
    let root = data_dir.join("worktrees");
    let created = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .and_then(|()| {
            if root.is_dir() {
                Ok(())
            } else {
                Err(std::io::ErrorKind::NotADirectory.into())
            }
        });
    match (created, root.to_str()) {
        (Ok(()), Some(text)) => text.to_owned(),
        _ => String::new(),
    }
}
fn os_line() -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let field = |name: &str| {
        release
            .lines()
            .find_map(|line| {
                line.strip_prefix(&format!("{name}="))
                    .map(|v| v.trim_matches(['\'', '"']))
            })
            .unwrap_or("unknown")
    };
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    format!(
        "{} {} · {}",
        field("NAME"),
        field("VERSION_ID"),
        kernel
            .trim()
            .split('.')
            .take(2)
            .collect::<Vec<_>>()
            .join(".")
    )
}

#[cfg(test)]
mod cli_versions_gate_tests {
    use super::*;
    use crate::machine::slash_catalog::{CatalogEntry, EntryKind};

    fn catalog() -> Vec<ProtoCatalogEntry> {
        proto_catalog(&[CatalogEntry {
            name: "review".into(),
            description: "Review changes".into(),
            kind: EntryKind::Command,
            argument_hint: String::new(),
        }])
    }

    fn report() -> MachineReport {
        MachineReport {
            harnesses: vec![HarnessInfo {
                harness: "codex".into(),
                installed_version: "0.164.0".into(),
                latest_version: "0.167.0".into(),
                min_version: "0.164.0".into(),
                update_command: "npm i -g @openai/codex@latest".into(),
                catalog: catalog(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn old_peer_gets_no_new_fields() {
        let report = gated_report(report(), &[]);
        let h = &report.harnesses[0];
        assert_eq!(h.installed_version, "");
        assert_eq!(h.latest_version, "");
        assert_eq!(h.min_version, "");
        assert_eq!(h.update_command, "");
        assert!(h.catalog.is_empty());
    }

    #[test]
    fn negotiated_peer_gets_all_new_fields() {
        let report = gated_report(
            report(),
            &["cli_versions_v1".into(), "slash_catalog_v1".into()],
        );
        let h = &report.harnesses[0];
        assert_eq!(h.installed_version, "0.164.0");
        assert_eq!(h.latest_version, "0.167.0");
        assert_eq!(h.min_version, "0.164.0");
        assert_eq!(h.update_command, "npm i -g @openai/codex@latest");
        assert_eq!(h.catalog.len(), 1);
    }

    #[test]
    fn catalog_is_hidden_without_its_own_capability() {
        let report = gated_report(report(), &["cli_versions_v1".into()]);
        assert!(report.harnesses[0].catalog.is_empty());
        assert_eq!(report.harnesses[0].installed_version, "0.164.0");
    }
}

#[cfg(test)]
mod go_native_report_tests {
    use super::*;
    use canterlot_proto::worker::v1::{
        GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry,
    };

    fn native_catalog() -> GoNativeCatalog {
        GoNativeCatalog {
            pending_profiles: Vec::new(),
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries: vec![GoNativeCatalogEntry {
                profile_name: "main".into(),
                harness: "opencode".into(),
                native_profile_id: "00000000-0000-0000-0000-000000000050".into(),
                native_revision: "00000000-0000-0000-0000-000000000060".into(),
                usage_source: "go-main".into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![GoLaunchModel {
                    model: "opencode-go/model".into(),
                    efforts: vec!["default".into()],
                    default_effort: "default".into(),
                }],
            }],
        }
    }

    #[test]
    fn native_catalog_requires_native_and_declarations_capabilities() {
        let report = MachineReport {
            go_declarations: Some(canterlot_proto::go_declarations::empty_declarations()),
            go_native_catalog: Some(native_catalog()),
            ..Default::default()
        };
        let gated = gated_report(
            report.clone(),
            &[canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1.into()],
        );
        assert!(gated.go_native_catalog.is_none());
        assert!(gated.go_declarations.is_none());

        let gated = gated_report(
            report.clone(),
            &[canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1.into()],
        );
        assert!(gated.go_native_catalog.is_none());
        assert!(gated.go_declarations.is_some());

        let gated = gated_report(
            report,
            &[
                canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1.into(),
                canterlot_proto::go_declarations::CAPABILITY_GO_DECLARATIONS_V1.into(),
            ],
        );
        assert!(gated.go_native_catalog.is_some());
        assert!(gated.go_declarations.is_some());
    }

    #[test]
    fn oversized_native_catalog_is_omitted_without_losing_ordinary_report() {
        let mut entries = Vec::new();
        for index in 0..24 {
            let efforts = (0..16)
                .map(|effort| format!("effort-{effort}-{}", "x".repeat(48)))
                .collect::<Vec<_>>();
            let models = (0..64)
                .map(|model| GoLaunchModel {
                    model: format!("opencode-go/m{index}-{model}-{}", "y".repeat(160)),
                    efforts: efforts.clone(),
                    default_effort: efforts[0].clone(),
                })
                .collect::<Vec<_>>();
            entries.push(GoNativeCatalogEntry {
                profile_name: format!("profile-{index}"),
                harness: "opencode".into(),
                native_profile_id: format!("00000000-0000-0000-0000-{:012}", index + 100),
                native_revision: format!("00000000-0000-0000-0000-{:012}", index + 200),
                usage_source: format!("source-{index}"),
                catalog_state: GoCatalogState::Ready as i32,
                models,
            });
        }
        let catalog = GoNativeCatalog {
            pending_profiles: Vec::new(),
            schema_version: canterlot_proto::go_native_catalog::SCHEMA_VERSION,
            entries,
        };
        assert!(canterlot_proto::go_native_catalog::valid_native_catalog(
            &catalog
        ));
        let report = MachineReport {
            worker_version: "1.80.0".into(),
            os: "linux".into(),
            containment: "process_group".into(),
            go_native_catalog: Some(catalog),
            ..Default::default()
        };
        assert!(
            ControlUp {
                msg: Some(control_up::Msg::MachineReport(report.clone())),
            }
            .encoded_len()
                > MAX_MESSAGE_BYTES
        );
        let fitted = fit_report_budget(report);
        assert!(fitted.go_native_catalog.is_none());
        assert_eq!(fitted.worker_version, "1.80.0");
        assert_eq!(fitted.os, "linux");
        assert_eq!(fitted.containment, "process_group");
        assert!(
            ControlUp {
                msg: Some(control_up::Msg::MachineReport(fitted)),
            }
            .encoded_len()
                <= MAX_MESSAGE_BYTES
        );
    }
}
