use canterlot_proto::go_declarations::{
    MAX_DECLARED_LAUNCHES, MAX_DECLARED_MODELS, MAX_DECLARED_SOURCES, SCHEMA_VERSION,
    valid_declarations,
};
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
    GoSourceState, MachineReport,
};
use prost::Message;

const PROFILE_A: &str = "00000000-0000-4000-8000-000000000030";
const PROFILE_B: &str = "00000000-0000-4000-8000-000000000031";
const REV_A: &str = "00000000-0000-4000-8000-000000000040";
const REV_B: &str = "00000000-0000-4000-8000-000000000041";
const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const SENTINEL: &str = "go-declarations-wire-secret-sentinel";

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoSource {
    #[prost(string, tag = "1")]
    account: String,
    #[prost(string, tag = "2")]
    profile_id: String,
    #[prost(string, tag = "3")]
    binding_revision: String,
    #[prost(int32, tag = "4")]
    source_state: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoLaunchModel {
    #[prost(string, tag = "1")]
    model: String,
    #[prost(string, repeated, tag = "2")]
    efforts: Vec<String>,
    #[prost(string, tag = "3")]
    default_effort: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoLaunch {
    #[prost(string, tag = "1")]
    harness: String,
    #[prost(string, tag = "2")]
    account: String,
    #[prost(string, tag = "3")]
    profile_id: String,
    #[prost(string, tag = "4")]
    binding_revision: String,
    #[prost(int32, tag = "5")]
    catalog_state: i32,
    #[prost(string, repeated, tag = "6")]
    models: Vec<String>,
    #[prost(message, repeated, tag = "7")]
    model_details: Vec<WireGoLaunchModel>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireGoDeclarations {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(message, repeated, tag = "2")]
    sources: Vec<WireGoSource>,
    #[prost(message, repeated, tag = "3")]
    launches: Vec<WireGoLaunch>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WireMachineReport {
    #[prost(string, tag = "1")]
    worker_version: String,
    #[prost(message, optional, tag = "14")]
    go_declarations: Option<WireGoDeclarations>,
}

// Старый читатель знает только теги до 13 и обязан молча пропустить поле 14.
#[derive(Clone, PartialEq, prost::Message)]
struct OldMachineReport {
    #[prost(string, tag = "1")]
    worker_version: String,
    #[prost(string, tag = "8")]
    os: String,
}

fn model_details(models: &[&str]) -> Vec<GoLaunchModel> {
    models
        .iter()
        .map(|model| GoLaunchModel {
            model: (*model).into(),
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "medium".into(),
        })
        .collect()
}

fn wire_model_details(models: &[&str]) -> Vec<WireGoLaunchModel> {
    models
        .iter()
        .map(|model| WireGoLaunchModel {
            model: (*model).into(),
            efforts: vec!["medium".into(), "high".into()],
            default_effort: "medium".into(),
        })
        .collect()
}

fn fixture() -> GoDeclarations {
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![
            GoSourceDeclaration {
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                source_state: GoSourceState::Ready as i32,
            },
            GoSourceDeclaration {
                account: "go-pi".into(),
                profile_id: PROFILE_B.into(),
                binding_revision: REV_B.into(),
                source_state: GoSourceState::Ready as i32,
            },
        ],
        launches: vec![
            GoLaunchDeclaration {
                harness: "pi".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into(), MODEL_FREE.into()],
                model_details: model_details(&[MODEL_PAID, MODEL_FREE]),
            },
            GoLaunchDeclaration {
                harness: "opencode".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: model_details(&[MODEL_PAID]),
            },
            GoLaunchDeclaration {
                harness: "pi".into(),
                account: "go-pi".into(),
                profile_id: PROFILE_B.into(),
                binding_revision: REV_B.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: model_details(&[MODEL_PAID]),
            },
        ],
    }
}

fn wire_fixture() -> WireGoDeclarations {
    WireGoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: vec![
            WireGoSource {
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                source_state: GoSourceState::Ready as i32,
            },
            WireGoSource {
                account: "go-pi".into(),
                profile_id: PROFILE_B.into(),
                binding_revision: REV_B.into(),
                source_state: GoSourceState::Ready as i32,
            },
        ],
        launches: vec![
            WireGoLaunch {
                harness: "pi".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into(), MODEL_FREE.into()],
                model_details: wire_model_details(&[MODEL_PAID, MODEL_FREE]),
            },
            WireGoLaunch {
                harness: "opencode".into(),
                account: "go-primary".into(),
                profile_id: PROFILE_A.into(),
                binding_revision: REV_A.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: wire_model_details(&[MODEL_PAID]),
            },
            WireGoLaunch {
                harness: "pi".into(),
                account: "go-pi".into(),
                profile_id: PROFILE_B.into(),
                binding_revision: REV_B.into(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL_PAID.into()],
                model_details: wire_model_details(&[MODEL_PAID]),
            },
        ],
    }
}

#[test]
fn machine_report_field_14_matches_independent_wire_contract() {
    let report = MachineReport {
        worker_version: "test".into(),
        go_declarations: Some(fixture()),
        ..Default::default()
    };
    let bytes = report.encode_to_vec();
    let expected = WireMachineReport {
        worker_version: "test".into(),
        go_declarations: Some(wire_fixture()),
    };
    assert_eq!(bytes, expected.encode_to_vec());
    assert_eq!(
        WireMachineReport::decode(bytes.as_slice()).unwrap(),
        expected
    );
    let decoded = MachineReport::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.go_declarations, Some(fixture()));
    assert_eq!(decoded.encode_to_vec(), bytes);
    for forbidden in [SENTINEL.as_bytes(), b".key".as_slice()] {
        assert!(
            !bytes
                .windows(forbidden.len())
                .any(|window| window == forbidden)
        );
    }
}

#[test]
fn old_reader_ignores_field_14_and_old_bytes_have_no_declarations() {
    let new_report = MachineReport {
        worker_version: "new-worker".into(),
        os: "linux".into(),
        go_declarations: Some(fixture()),
        ..Default::default()
    };
    let bytes = new_report.encode_to_vec();
    let old = OldMachineReport::decode(bytes.as_slice()).unwrap();
    assert_eq!(old.worker_version, "new-worker");
    assert_eq!(old.os, "linux");
    let old_bytes = old.encode_to_vec();
    assert_ne!(old_bytes, bytes);
    let from_old = MachineReport::decode(old_bytes.as_slice()).unwrap();
    assert_eq!(from_old.go_declarations, None);
    assert_eq!(from_old.worker_version, "new-worker");
}

#[test]
fn validation_rejects_wrong_shape_duplicates_bounds_and_mismatched_launches() {
    let base = fixture();
    assert!(valid_declarations(&base));

    let mut bad = base.clone();
    bad.schema_version = SCHEMA_VERSION + 1;
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.sources.push(base.sources[0].clone());
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches.push(base.launches[0].clone());
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.sources[0].source_state = GoSourceState::Unspecified as i32;
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.sources[0].profile_id = "not-a-uuid".into();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].harness = "codex".into();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].models.clear();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].catalog_state = GoCatalogState::Uncertain as i32;
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].models = vec![MODEL_PAID.to_string(), MODEL_PAID.to_string()];
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details.clear();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details[0].model = MODEL_FREE.into();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details[0].efforts.clear();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details[0].efforts = vec!["medium".into(), "medium".into()];
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details[0].efforts = vec!["medium".into(), "bad*effort".into()];
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].model_details[0].default_effort = "high".into();
    bad.launches[0].model_details[0].efforts = vec!["medium".into()];
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[1].catalog_state = GoCatalogState::Uncertain as i32;
    bad.launches[1].models.clear();
    assert!(!bad.launches[1].model_details.is_empty());
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].models = vec!["opencode-go/../secret".into()];
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].profile_id = PROFILE_B.into();
    bad.launches[0].binding_revision = REV_B.into();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches[0].models = (0..=MAX_DECLARED_MODELS)
        .map(|index| format!("opencode-go/model-{index}"))
        .collect();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.sources = (0..=MAX_DECLARED_SOURCES)
        .map(|index| GoSourceDeclaration {
            account: format!("go-{index}"),
            profile_id: format!("00000000-0000-4000-8000-{index:012}"),
            binding_revision: format!("00000000-0000-4001-8000-{index:012}"),
            source_state: GoSourceState::Ready as i32,
        })
        .collect();
    bad.launches.clear();
    assert!(!valid_declarations(&bad));

    let mut bad = base.clone();
    bad.launches = (0..=MAX_DECLARED_LAUNCHES)
        .map(|_| base.launches[0].clone())
        .collect();
    // Повтор также ломает границу; обе причины дают отказ.
    assert!(!valid_declarations(&bad));
}
