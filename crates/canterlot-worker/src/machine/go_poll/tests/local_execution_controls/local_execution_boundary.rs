use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

use canterlot_proto::worker::v1::{GoNativeExecutionBinding, GoPricing};
use uuid::Uuid;

use crate::{
    go_execution::acquire_local_native_execution_profile,
    machine::go_native::{STORE_FILE, acquire_profile_lease},
};

fn wire_pin(f: &Fixture, index: usize) -> GoNativeExecutionBinding {
    let native = &f.native[index];
    let source = &f.sources[index];
    assert_eq!(native.usage_source, source.account);
    GoNativeExecutionBinding {
        profile_name: native.profile_name.clone(),
        harness: native.harness.clone(),
        native_profile_id: native.native_profile_id.clone(),
        native_revision: native.revision.clone(),
        usage_source: source.account.clone(),
        source_profile_id: source.profile_id.clone(),
        source_binding_revision: source.binding_revision.clone(),
        target_machine_id: f.config.machine_id.to_string(),
        account_revision: 1,
        pair_generation: 1,
        approval_request_id: Uuid::new_v4().to_string(),
        restore_generation: f.config.restore_generation.to_string(),
        model: "opencode-go/fixture".to_owned(),
        pricing: GoPricing::Paid as i32,
    }
}

#[test]
fn concurrent_same_profile_execution_handles_exclude_catalog_until_released() {
    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let first = acquire_local_native_execution_profile(&f.config, &main)
        .expect("first shared execution handle");
    let second = acquire_local_native_execution_profile(&f.config, &main)
        .expect("second shared execution handle");
    f.assert_no_key_opens();
    assert!(
        acquire_profile_lease(&f.config.data_dir, &f.native[0].native_profile_id).is_none(),
        "catalog exclusive lease must exclude active execution handles"
    );
    let sibling = acquire_profile_lease(&f.config.data_dir, &f.native[1].native_profile_id)
        .expect("distinct profile stays independent");
    drop(sibling);
    first.revalidate(&f.config).expect("held first handle");
    second.revalidate(&f.config).expect("held second handle");
    f.assert_no_key_opens();
    drop(first);
    assert!(
        acquire_profile_lease(&f.config.data_dir, &f.native[0].native_profile_id).is_none(),
        "catalog stays excluded while one execution handle remains"
    );
    drop(second);
    let released = acquire_profile_lease(&f.config.data_dir, &f.native[0].native_profile_id)
        .expect("catalog lease must be available after release");
    drop(released);
}

#[test]
fn held_pin_rejects_restore_generation_and_configured_pin_changes() {
    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let held = acquire_local_native_execution_profile(&f.config, &main).expect("held handle");

    let mut restore_changed = f.config.clone();
    restore_changed.restore_generation = Uuid::new_v4();
    assert!(held.revalidate(&restore_changed).is_err());
    assert!(acquire_local_native_execution_profile(&restore_changed, &main).is_err());

    let mut revision_changed = f.config.clone();
    revision_changed
        .go_profiles
        .get_mut(MAIN_NAME)
        .unwrap()
        .revision = Uuid::new_v4().to_string();
    assert!(held.revalidate(&revision_changed).is_err());
    assert!(acquire_local_native_execution_profile(&revision_changed, &main).is_err());

    let mut source_changed = f.config.clone();
    source_changed
        .go_profiles
        .get_mut(MAIN_NAME)
        .unwrap()
        .usage_source = "changed-source".to_owned();
    assert!(held.revalidate(&source_changed).is_err());
    assert!(acquire_local_native_execution_profile(&source_changed, &main).is_err());

    held.revalidate(&f.config)
        .expect("original config remains valid");
    f.assert_no_key_opens();
    drop(held);
}

#[test]
fn missing_damaged_or_stale_persisted_identity_fails_closed_without_rewrite() {
    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let store = f.config.data_dir.join(STORE_FILE);
    fs::remove_file(&store).unwrap();
    assert!(acquire_local_native_execution_profile(&f.config, &main).is_err());
    assert!(
        !store.exists(),
        "resolver must not recreate a missing identity store"
    );
    f.assert_no_key_opens();

    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let held = acquire_local_native_execution_profile(&f.config, &main).expect("held handle");
    let store = f.config.data_dir.join(STORE_FILE);
    fs::write(&store, b"{not-json").unwrap();
    let damaged = fs::read(&store).unwrap();
    assert!(held.revalidate(&f.config).is_err());
    assert!(acquire_local_native_execution_profile(&f.config, &main).is_err());
    assert_eq!(
        fs::read(&store).unwrap(),
        damaged,
        "damaged store must stay untouched"
    );
    f.assert_no_key_opens();
    drop(held);

    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let store = f.config.data_dir.join(STORE_FILE);
    let current = fs::read_to_string(&store).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&current).unwrap();
    value["profiles"][MAIN_NAME]["native_profile_id"] =
        serde_json::Value::String(Uuid::new_v4().to_string());
    let stale = serde_json::to_vec(&value).unwrap();
    fs::write(&store, &stale).unwrap();
    assert!(acquire_local_native_execution_profile(&f.config, &main).is_err());
    assert_eq!(
        fs::read(&store).unwrap(),
        stale,
        "stale identity must not be rotated"
    );
    f.assert_no_key_opens();
}

#[test]
fn source_metadata_refusal_does_not_open_missing_or_overpermissive_key() {
    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let key_file = f
        .profiles
        .acquire(&f.sources[0].account)
        .expect("synthetic source lease")
        .key_file()
        .to_path_buf();
    let _ = f.key_opens();

    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(acquire_local_native_execution_profile(&f.config, &main).is_err());
    f.assert_no_key_opens();

    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o400)).unwrap();
    let held = acquire_local_native_execution_profile(&f.config, &main)
        .expect("metadata-valid source must acquire");
    held.revalidate(&f.config).expect("metadata-valid held pin");
    f.assert_no_key_opens();
    drop(held);

    fs::remove_file(&key_file).unwrap();
    assert!(acquire_local_native_execution_profile(&f.config, &main).is_err());
    f.assert_no_key_opens();
}
