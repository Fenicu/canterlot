use canterlot_proto::go_native_catalog::{
    MAX_ENTRIES, SCHEMA_VERSION, empty_native_catalog, valid_entry, valid_native_catalog,
};
use canterlot_proto::worker::v1::{
    ControlUp, GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry, MachineReport,
    control_up,
};
use prost::Message;

const PROFILE_ID_A: &str = "00000000-0000-0000-0000-000000000050";
const PROFILE_ID_B: &str = "00000000-0000-0000-0000-000000000051";
const REV_A: &str = "00000000-0000-0000-0000-000000000060";
const REV_B: &str = "00000000-0000-0000-0000-000000000061";
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

#[derive(Clone, PartialEq, prost::Message)]
struct WireModel {
    #[prost(string, tag = "1")]
    model: String,
    #[prost(string, repeated, tag = "2")]
    efforts: Vec<String>,
    #[prost(string, tag = "3")]
    default_effort: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireEntry {
    #[prost(string, tag = "1")]
    profile_name: String,
    #[prost(string, tag = "2")]
    harness: String,
    #[prost(string, tag = "3")]
    native_profile_id: String,
    #[prost(string, tag = "4")]
    native_revision: String,
    #[prost(string, tag = "5")]
    usage_source: String,
    #[prost(int32, tag = "6")]
    catalog_state: i32,
    #[prost(message, repeated, tag = "7")]
    models: Vec<WireModel>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireCatalog {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(message, repeated, tag = "2")]
    entries: Vec<WireEntry>,
    #[prost(string, repeated, tag = "3")]
    pending_profiles: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldWireCatalog {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(message, repeated, tag = "2")]
    entries: Vec<WireEntry>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireMachineReport {
    #[prost(string, tag = "1")]
    worker_version: String,
    #[prost(message, optional, tag = "15")]
    go_native_catalog: Option<WireCatalog>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldMachineReport {
    #[prost(string, tag = "1")]
    worker_version: String,
    #[prost(string, tag = "8")]
    os: String,
}

fn model() -> GoLaunchModel {
    GoLaunchModel {
        model: MODEL.into(),
        efforts: vec!["high".into(), "medium".into()],
        default_effort: "medium".into(),
    }
}

fn entry(name: &str, id: &str, revision: &str, source: &str) -> GoNativeCatalogEntry {
    GoNativeCatalogEntry {
        profile_name: name.into(),
        harness: "opencode".into(),
        native_profile_id: id.into(),
        native_revision: revision.into(),
        usage_source: source.into(),
        catalog_state: GoCatalogState::Ready as i32,
        models: vec![model()],
    }
}

fn fixture() -> GoNativeCatalog {
    GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![
            entry("main", PROFILE_ID_A, REV_A, "go-primary"),
            entry("pi-native", PROFILE_ID_B, REV_B, "go-pi"),
        ],
    }
}

fn wire_fixture() -> WireCatalog {
    WireCatalog {
        schema_version: SCHEMA_VERSION,
        pending_profiles: Vec::new(),
        entries: fixture()
            .entries
            .into_iter()
            .map(|row| WireEntry {
                profile_name: row.profile_name,
                harness: row.harness,
                native_profile_id: row.native_profile_id,
                native_revision: row.native_revision,
                usage_source: row.usage_source,
                catalog_state: row.catalog_state,
                models: row
                    .models
                    .into_iter()
                    .map(|m| WireModel {
                        model: m.model,
                        efforts: m.efforts,
                        default_effort: m.default_effort,
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[test]
fn machine_report_field_15_matches_independent_wire_contract() {
    let report = MachineReport {
        worker_version: "test".into(),
        go_native_catalog: Some(fixture()),
        ..Default::default()
    };
    let bytes = report.encode_to_vec();
    let expected = WireMachineReport {
        worker_version: "test".into(),
        go_native_catalog: Some(wire_fixture()),
    };
    assert_eq!(bytes, expected.encode_to_vec());
    assert_eq!(
        WireMachineReport::decode(bytes.as_slice()).unwrap(),
        expected
    );
    let decoded = MachineReport::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.go_native_catalog, Some(fixture()));
    assert_eq!(decoded.encode_to_vec(), bytes);
    let control = ControlUp {
        msg: Some(control_up::Msg::MachineReport(report)),
    };
    let decoded = ControlUp::decode(control.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, control);
}

#[test]
fn old_reader_ignores_field_15_and_old_bytes_have_no_native_catalog() {
    let new_report = MachineReport {
        worker_version: "new-worker".into(),
        os: "linux".into(),
        go_native_catalog: Some(fixture()),
        ..Default::default()
    };
    let bytes = new_report.encode_to_vec();
    let old = OldMachineReport::decode(bytes.as_slice()).unwrap();
    assert_eq!(old.worker_version, "new-worker");
    assert_eq!(old.os, "linux");
    let old_bytes = old.encode_to_vec();
    assert_ne!(old_bytes, bytes);
    let from_old = MachineReport::decode(old_bytes.as_slice()).unwrap();
    assert_eq!(from_old.go_native_catalog, None);
    assert_eq!(from_old.worker_version, "new-worker");
}

#[test]
fn empty_snapshot_is_valid_and_explicit() {
    let empty = empty_native_catalog();
    assert_eq!(empty.schema_version, SCHEMA_VERSION);
    assert!(valid_native_catalog(&empty));
    assert_ne!(
        MachineReport {
            go_native_catalog: Some(empty),
            ..Default::default()
        }
        .encode_to_vec(),
        MachineReport::default().encode_to_vec()
    );
}

#[test]
fn validation_rejects_malformed_duplicate_and_unready_evidence() {
    let base = fixture();
    assert!(valid_native_catalog(&base));
    for row in &base.entries {
        assert!(valid_entry(row));
    }

    let mut bad = base.clone();
    bad.schema_version = SCHEMA_VERSION + 1;
    assert!(!valid_native_catalog(&bad));

    let mut bad = base.clone();
    bad.entries[1].profile_name = bad.entries[0].profile_name.clone();
    assert!(!valid_native_catalog(&bad));

    let mut bad = base.clone();
    bad.entries[1].native_profile_id = bad.entries[0].native_profile_id.clone();
    assert!(!valid_native_catalog(&bad));

    let mut bad = base.clone();
    bad.entries[1].usage_source = bad.entries[0].usage_source.clone();
    assert!(!valid_native_catalog(&bad));

    for mutate in [
        |row: &mut GoNativeCatalogEntry| row.profile_name = "Bad".into(),
        |row: &mut GoNativeCatalogEntry| row.harness = "claude_code".into(),
        |row: &mut GoNativeCatalogEntry| row.native_profile_id = "not-a-uuid".into(),
        |row: &mut GoNativeCatalogEntry| {
            row.native_profile_id = "00000000-0000-0000-0000-000000000000".into()
        },
        |row: &mut GoNativeCatalogEntry| row.native_revision = "not-a-uuid".into(),
        |row: &mut GoNativeCatalogEntry| row.usage_source = "Bad".into(),
        |row: &mut GoNativeCatalogEntry| row.catalog_state = GoCatalogState::Unspecified as i32,
        |row: &mut GoNativeCatalogEntry| row.catalog_state = 99,
        |row: &mut GoNativeCatalogEntry| row.models.clear(),
        |row: &mut GoNativeCatalogEntry| row.models[0].model = "other/model".into(),
        |row: &mut GoNativeCatalogEntry| row.models[0].efforts.clear(),
        |row: &mut GoNativeCatalogEntry| row.models[0].efforts = vec!["high".into(), "high".into()],
        |row: &mut GoNativeCatalogEntry| row.models[0].default_effort = "low".into(),
        |row: &mut GoNativeCatalogEntry| row.models[0].model = "opencode-go/bad*model".into(),
    ] {
        let mut bad = base.clone();
        mutate(&mut bad.entries[0]);
        assert!(!valid_native_catalog(&bad), "{bad:?}");
    }

    let mut bad = base.clone();
    bad.entries[0].catalog_state = GoCatalogState::Missing as i32;
    assert!(
        !valid_native_catalog(&bad),
        "an unready entry must not carry models"
    );
    for state in [
        GoCatalogState::Missing,
        GoCatalogState::Stale,
        GoCatalogState::Uncertain,
        GoCatalogState::Unsupported,
    ] {
        bad.entries[0].catalog_state = state as i32;
        bad.entries[0].models.clear();
        assert!(valid_native_catalog(&bad), "{state:?}");
    }

    let mut duplicate_model = base.clone();
    duplicate_model.entries[0].models.push(model());
    assert!(!valid_native_catalog(&duplicate_model));

    let mut over = empty_native_catalog();
    for index in 0..=MAX_ENTRIES {
        let id = format!("00000000-0000-0000-0000-{:012}", index + 100);
        let rev = format!("00000000-0000-0000-0000-{:012}", index + 200);
        let name = format!("profile-{index}");
        let source = format!("source-{index}");
        over.entries.push(entry(&name, &id, &rev, &source));
    }
    assert!(!valid_native_catalog(&over));
}

#[test]
fn pending_profiles_are_bounded_unique_valid_names_disjoint_from_entries() {
    let base = fixture();
    let mut ok = base.clone();
    ok.pending_profiles = vec!["pending-one".into(), "pending-two".into()];
    assert!(valid_native_catalog(&ok));

    let mut duplicate = ok.clone();
    duplicate.pending_profiles = vec!["pending-one".into(), "pending-one".into()];
    assert!(!valid_native_catalog(&duplicate));

    let mut overlap = ok.clone();
    overlap.pending_profiles = vec!["main".into()];
    assert!(!valid_native_catalog(&overlap));

    for bad in [
        "",
        "UPPER",
        "with space",
        "with_underscore",
        &"x".repeat(41),
    ] {
        let mut invalid = base.clone();
        invalid.pending_profiles = vec![bad.into()];
        assert!(!valid_native_catalog(&invalid), "{bad:?}");
    }

    let mut combined = empty_native_catalog();
    for index in 0..MAX_ENTRIES - 1 {
        let id = format!("00000000-0000-0000-0000-{:012}", index + 100);
        let rev = format!("00000000-0000-0000-0000-{:012}", index + 200);
        let name = format!("profile-{index}");
        let source = format!("source-{index}");
        combined.entries.push(entry(&name, &id, &rev, &source));
    }
    combined.pending_profiles = vec!["pending-one".into()];
    assert!(valid_native_catalog(&combined));
    combined.pending_profiles.push("pending-two".into());
    assert!(!valid_native_catalog(&combined));

    let mut empty_with_pending = empty_native_catalog();
    empty_with_pending.pending_profiles = vec!["main".into()];
    assert!(valid_native_catalog(&empty_with_pending));
}

#[test]
fn pending_profiles_wire_tag_three_is_additive_and_old_reader_ignores_it() {
    let mut catalog = fixture();
    catalog.pending_profiles = vec!["pending-main".into(), "pending-pi".into()];
    let report = MachineReport {
        worker_version: "test".into(),
        go_native_catalog: Some(catalog.clone()),
        ..Default::default()
    };
    let bytes = report.encode_to_vec();
    let expected = WireCatalog {
        schema_version: SCHEMA_VERSION,
        entries: wire_fixture().entries,
        pending_profiles: vec!["pending-main".into(), "pending-pi".into()],
    };
    assert_eq!(
        ControlUp {
            msg: Some(control_up::Msg::MachineReport(report.clone()))
        }
        .msg
        .unwrap()
        .encode_to_vec(),
        WireMachineReport {
            worker_version: "test".into(),
            go_native_catalog: Some(expected.clone())
        }
        .encode_to_vec()
    );
    let wire_report = WireMachineReport::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        wire_report,
        WireMachineReport {
            worker_version: "test".into(),
            go_native_catalog: Some(expected)
        }
    );
    let old = OldWireCatalog::decode(
        report
            .go_native_catalog
            .as_ref()
            .unwrap()
            .encode_to_vec()
            .as_slice(),
    )
    .unwrap();
    assert_eq!(old.schema_version, SCHEMA_VERSION);
    assert_eq!(old.entries.len(), 2);
    let old_only = OldWireCatalog {
        schema_version: SCHEMA_VERSION,
        entries: old.entries,
    };
    let decoded = GoNativeCatalog::decode(old_only.encode_to_vec().as_slice()).unwrap();
    assert!(decoded.pending_profiles.is_empty());
    assert!(valid_native_catalog(&catalog));
}
