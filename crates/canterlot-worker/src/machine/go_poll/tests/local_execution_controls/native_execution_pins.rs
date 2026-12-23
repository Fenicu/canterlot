use canterlot_proto::worker::v1::GoNativeExecutionBinding;

use super::*;
use crate::go_execution::acquire_local_native_execution_profile;

fn wire_pin(f: &Fixture, index: usize) -> GoNativeExecutionBinding {
    let native = &f.native[index];
    let source = &f.sources[index];
    assert_eq!(native.usage_source, source.account);
    assert_ne!(native.profile_name, source.account);
    assert_ne!(native.native_profile_id, source.profile_id);
    assert_ne!(native.revision, source.binding_revision);

    GoNativeExecutionBinding {
        profile_name: native.profile_name.clone(),
        harness: native.harness.clone(),
        native_profile_id: native.native_profile_id.clone(),
        native_revision: native.revision.clone(),
        usage_source: source.account.clone(),
        source_profile_id: source.profile_id.clone(),
        source_binding_revision: source.binding_revision.clone(),
        target_machine_id: f.config.machine_id.to_string(),
        // Эти поля нужны для формы сообщения. Локальная сверка не выдаёт допуск.
        account_revision: 1,
        pair_generation: 1,
        approval_request_id: Uuid::new_v4().to_string(),
        restore_generation: f.config.restore_generation.to_string(),
        model: "opencode-go/fixture".to_owned(),
        pricing: GoPricing::Paid as i32,
    }
}

#[tokio::test]
async fn distinct_local_pins_can_hold_profiles_concurrently_and_share_catalog_lock() {
    let f = Fixture::new();
    f.calibrate_usage_observer().await;
    let [main, pi] = [wire_pin(&f, 0), wire_pin(&f, 1)];
    let probe = acquire_profile_lease(&f.config.data_dir, &main.native_profile_id).unwrap();

    let blocked = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(blocked.is_err(), "catalog owns the target profile lock");
    let pi_lease = acquire_local_native_execution_profile(&f.config, &pi)
        .expect("catalog must leave the other profile available");
    f.assert_no_key_opens();
    assert_eq!(pi_lease.profile(), &f.native[1]);

    drop(probe);
    let main_lease = acquire_local_native_execution_profile(&f.config, &main)
        .expect("main must be available while Pi is held");
    f.assert_no_key_opens();
    assert_eq!(main_lease.profile(), &f.native[0]);
    assert!(acquire_profile_lease(&f.config.data_dir, &main.native_profile_id).is_none());
    assert!(acquire_profile_lease(&f.config.data_dir, &pi.native_profile_id).is_none());
    let main_check = main_lease.revalidate(&f.config);
    f.assert_no_key_opens();
    main_check.expect("held main pin");
    let pi_check = pi_lease.revalidate(&f.config);
    f.assert_no_key_opens();
    pi_check.expect("held Pi pin");

    drop((main_lease, pi_lease));
    assert!(acquire_profile_lease(&f.config.data_dir, &main.native_profile_id).is_some());
    assert!(acquire_profile_lease(&f.config.data_dir, &pi.native_profile_id).is_some());
}

#[test]
fn rejects_each_independently_mismatched_pin_before_any_key_open() {
    type Mutator = fn(&mut GoNativeExecutionBinding, &GoNativeExecutionBinding);
    let f = Fixture::new();
    let [main, pi] = [wire_pin(&f, 0), wire_pin(&f, 1)];
    let cases: [(&str, Mutator); 8] = [
        ("machine", |pin, _| {
            pin.target_machine_id = Uuid::new_v4().to_string()
        }),
        ("harness", |pin, other| pin.harness = other.harness.clone()),
        ("name", |pin, other| {
            pin.profile_name = other.profile_name.clone()
        }),
        ("native id", |pin, other| {
            pin.native_profile_id = other.native_profile_id.clone()
        }),
        ("native revision", |pin, other| {
            pin.native_revision = other.native_revision.clone()
        }),
        ("configured source", |pin, other| {
            pin.usage_source = other.usage_source.clone()
        }),
        ("source id", |pin, other| {
            pin.source_profile_id = other.source_profile_id.clone()
        }),
        ("source revision", |pin, other| {
            pin.source_binding_revision = other.source_binding_revision.clone();
        }),
    ];
    for (field, mutate) in cases {
        let mut bad = main.clone();
        mutate(&mut bad, &pi);
        assert!(canterlot_proto::go_native_execution::valid_binding(&bad));
        let result = acquire_local_native_execution_profile(&f.config, &bad);
        f.assert_no_key_opens();
        assert!(result.is_err(), "accepted a mismatched {field} pin");
    }

    // Чужая тройка источника полностью существует в реестре, но не назначена этому корню.
    let mut decoy = main.clone();
    decoy.usage_source = pi.usage_source.clone();
    decoy.source_profile_id = pi.source_profile_id.clone();
    decoy.source_binding_revision = pi.source_binding_revision.clone();
    assert_eq!(decoy.usage_source, main.profile_name);
    let result = acquire_local_native_execution_profile(&f.config, &decoy);
    f.assert_no_key_opens();
    assert!(
        result.is_err(),
        "a matching label bypassed the configured source"
    );
    let good = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(
        good.is_ok(),
        "rejected acquisitions must release their locks"
    );
}

#[test]
fn held_pin_fails_when_root_disappears_or_is_replaced_and_sibling_stays_valid() {
    let f = Fixture::new();
    let [main, pi] = [wire_pin(&f, 0), wire_pin(&f, 1)];
    let held = acquire_local_native_execution_profile(&f.config, &main).expect("held main pin");
    f.assert_no_key_opens();
    let root = &f.native[0].root;
    fs::rename(root, root.with_extension("old")).unwrap();

    let missing = held.revalidate(&f.config);
    f.assert_no_key_opens();
    assert!(missing.is_err(), "held profile accepted a missing root");
    let sibling =
        acquire_local_native_execution_profile(&f.config, &pi).expect("unaffected Pi pin");
    f.assert_no_key_opens();
    drop(held);
    let start_missing = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(
        start_missing.is_err(),
        "acquisition accepted a missing root"
    );

    private_dir(root);
    let start_replaced = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(
        start_replaced.is_err(),
        "acquisition reused a pin after root replacement"
    );
    drop(sibling);

    let f = Fixture::new();
    let main = wire_pin(&f, 0);
    let held = acquire_local_native_execution_profile(&f.config, &main).expect("held main pin");
    f.assert_no_key_opens();
    let root = &f.native[0].root;
    fs::rename(root, root.with_extension("old")).unwrap();
    private_dir(root);
    let replaced = held.revalidate(&f.config);
    f.assert_no_key_opens();
    assert!(
        replaced.is_err(),
        "held profile accepted a different inode at the same path"
    );
}

#[test]
fn source_rotation_while_held_rejects_stale_reuse_without_blocking_sibling() {
    let f = Fixture::new();
    let [mut main, pi] = [wire_pin(&f, 0), wire_pin(&f, 1)];
    let held = acquire_local_native_execution_profile(&f.config, &main).expect("held main pin");
    let sibling = acquire_local_native_execution_profile(&f.config, &pi).expect("held Pi pin");
    f.assert_no_key_opens();
    let rotated = f.rotate_main_source();
    // Отделяем файловые события самой ротации от сверок запуска.
    f.key_opens();

    let stale = held.revalidate(&f.config);
    f.assert_no_key_opens();
    assert!(
        stale.is_err(),
        "accepted the old source revision while held"
    );
    let unaffected = sibling.revalidate(&f.config);
    f.assert_no_key_opens();
    unaffected.expect("rotation of main must leave Pi valid");
    drop(held);
    let stale = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(stale.is_err(), "accepted the old source revision on reuse");

    main.source_binding_revision = rotated.binding_revision;
    let fresh = acquire_local_native_execution_profile(&f.config, &main);
    f.assert_no_key_opens();
    assert!(
        fresh.is_ok(),
        "new source revision should pass local checks"
    );
    drop(sibling);
}
