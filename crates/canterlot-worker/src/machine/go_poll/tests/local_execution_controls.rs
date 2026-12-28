use std::{fs, mem::MaybeUninit, os::unix::fs::DirBuilderExt};

use canterlot_proto::worker::v1::{GoExecutionBinding, GoPricing};
use rustix::{
    fd::OwnedFd,
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};

use super::*;
use crate::{
    config::{NativeGoProfileConfig, WorkerConfig},
    go_execution::verify_registry_binding,
    machine::go_native::{
        NativeProfile, acquire_profile_lease, profile_root_valid, reconcile_profiles,
    },
};

mod local_execution_boundary;
mod native_execution_pins;

const MAIN_NAME: &str = "source-pi";
const PI_NAME: &str = "source-opencode";
const LEGACY_NAME: &str = "legacy-only";
const LEGACY_KEY: &[u8] = b"SYNTHETIC-LEGACY-KEY";

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

struct Fixture {
    _temp: TempDir,
    config: WorkerConfig,
    profiles: GoProfiles,
    native: [NativeProfile; 2],
    sources: [PublicProfile; 2],
    legacy: PublicProfile,
    watches: [OwnedFd; 3],
}

impl Fixture {
    fn new() -> Self {
        let (temp, data_dir, profiles) = registry();
        let mut config: WorkerConfig = toml::from_str(&format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "{}"
installation_id = "{}"
restore_generation = "{}"
data_dir = "{}"
"#,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            data_dir.display()
        ))
        .unwrap();

        // Обе метки профилей совпадают с именем чужого источника.
        for (name, source, opencode) in [(MAIN_NAME, PI_NAME, true), (PI_NAME, MAIN_NAME, false)] {
            let root = temp.path().join(name);
            private_dir(&root);
            config.go_profiles.insert(
                name.to_owned(),
                NativeGoProfileConfig {
                    opencode_worker_data: false,
                    opencode_home: opencode.then(|| root.clone()),
                    pi_home: (!opencode).then_some(root),
                    revision: Uuid::new_v4().to_string(),
                    usage_source: source.to_owned(),
                },
            );
        }
        let native = reconcile_profiles(&config);
        let native = [MAIN_NAME, PI_NAME].map(|name| {
            native
                .iter()
                .find(|profile| profile.profile_name == name)
                .unwrap()
                .clone()
        });

        let sources = [
            create_profile(&profiles, PI_NAME, &["opencode", "pi"], KEY_A.as_bytes()),
            create_profile(&profiles, MAIN_NAME, &["opencode", "pi"], KEY_B.as_bytes()),
        ];
        let legacy = create_profile(&profiles, LEGACY_NAME, &["opencode"], LEGACY_KEY);
        let watches = [PI_NAME, MAIN_NAME, LEGACY_NAME].map(|account| {
            let verified = profiles.acquire(account).unwrap();
            let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
            // Наблюдаем каталог ключей, чтобы увидеть открытия и после ротации.
            inotify::add_watch(
                &fd,
                verified.key_file().parent().unwrap(),
                WatchFlags::OPEN | WatchFlags::CLOSE_NOWRITE | WatchFlags::CLOSE_WRITE,
            )
            .unwrap();
            fd
        });
        Self {
            _temp: temp,
            config,
            profiles,
            native,
            sources,
            legacy,
            watches,
        }
    }

    fn key_opens(&self) -> [usize; 3] {
        self.watches.each_ref().map(|fd| {
            let mut buffer = [MaybeUninit::uninit(); 1024];
            let mut reader = inotify::Reader::new(fd, &mut buffer);
            let mut opens = 0;
            loop {
                match reader.next() {
                    Ok(event) => {
                        assert!(
                            !event
                                .events()
                                .intersects(ReadFlags::QUEUE_OVERFLOW | ReadFlags::IGNORED)
                        );
                        if event.events().contains(ReadFlags::OPEN)
                            && event
                                .file_name()
                                .is_some_and(|name| name.to_bytes().ends_with(b".key"))
                        {
                            opens += 1;
                        }
                    }
                    Err(Errno::AGAIN) => return opens,
                    Err(error) => panic!("read synthetic key observations: {error}"),
                }
            }
        })
    }

    async fn calibrate_usage_observer(&self) {
        let (exchange, calls) = recording_exchange(|_| Ok(fixed_usage()));
        let poller =
            GoUsagePoller::with_test_exchange(self.profiles.clone(), exchange, frozen_clock());
        let connection = Uuid::new_v4();
        for (index, source) in self.sources.iter().enumerate() {
            let request = poll_request(source, 1, self.config.restore_generation, connection);
            let reply = poller.poll(request.clone()).await;
            assert_eq!(reply.correlation, request);
            assert!(matches!(reply.outcome, GoPollOutcome::Success { .. }));
            let opens = self.key_opens();
            assert!(
                opens[index] > 0,
                "pinned usage must open its own synthetic key"
            );
            assert_eq!(opens[1 - index], 0);
            assert_eq!(opens[2], 0);
        }
        assert_eq!(*calls.lock().unwrap(), [KEY_A, KEY_B]);
    }

    fn assert_no_key_opens(&self) {
        assert_eq!(self.key_opens(), [0; 3]);
    }

    fn rotate_main_source(&self) -> PublicProfile {
        let source = &self.sources[0];
        let rotated = self
            .profiles
            .rotate(
                &source.account,
                &source.binding_revision,
                true,
                true,
                true,
                KEY_A_ROTATED.as_bytes(),
            )
            .expect("native lease must leave the polling source free to rotate");
        assert_eq!(source.profile_id, rotated.profile_id);
        assert_ne!(source.binding_revision, rotated.binding_revision);
        rotated
    }
}

fn managed_binding(source: &PublicProfile) -> GoExecutionBinding {
    GoExecutionBinding {
        account: source.account.clone(),
        profile_id: source.profile_id.clone(),
        binding_revision: source.binding_revision.clone(),
        harness: "opencode".to_owned(),
        model: "opencode-go/fixture".to_owned(),
        pricing: GoPricing::Paid as i32,
    }
}

#[tokio::test]
async fn metadata_status_and_legacy_checks_keep_distinct_key_open_behavior() {
    let f = Fixture::new();
    f.calibrate_usage_observer().await;
    let usage_only = f.config.usage_only_sources();
    let status = f.profiles.status_nonblocking(&usage_only).unwrap();
    for source in &f.sources {
        let actual = status
            .profiles
            .iter()
            .find(|profile| profile.account == source.account)
            .unwrap();
        assert_eq!(actual.profile_id, source.profile_id);
        assert_eq!(actual.binding_revision, source.binding_revision);
        assert_eq!(actual.source_state, "ok");
        assert_eq!(actual.activation, "disabled");
    }
    let opens = f.key_opens();
    assert_eq!(opens[..2], [0, 0]);
    assert!(opens[2] > 0, "ordinary status still checks the managed key");

    for source in &f.sources {
        assert_eq!(
            verify_registry_binding(&f.config.data_dir, &managed_binding(source), &usage_only),
            Err("unsupported_command")
        );
        f.assert_no_key_opens();
    }

    let mut legacy = managed_binding(&f.legacy);
    assert_eq!(
        verify_registry_binding(&f.config.data_dir, &legacy, &usage_only),
        Ok(())
    );
    let opens = f.key_opens();
    assert_eq!(opens[..2], [0, 0]);
    assert!(
        opens[2] > 0,
        "managed execution still checks its pinned key"
    );

    legacy.binding_revision = f.sources[0].binding_revision.clone();
    assert_eq!(
        verify_registry_binding(&f.config.data_dir, &legacy, &usage_only),
        Err(GoProfileError::RevisionStale.code())
    );
    f.assert_no_key_opens();
}

#[test]
fn existing_native_catalog_lock_is_per_profile_and_leaves_usage_rotation_free() {
    let f = Fixture::new();
    let [main, pi] = &f.native;
    assert!(profile_root_valid(main));
    assert!(profile_root_valid(pi));
    assert_ne!(main.native_profile_id, pi.native_profile_id);
    assert_ne!(main.native_profile_id, f.sources[0].profile_id);
    assert_ne!(pi.native_profile_id, f.sources[1].profile_id);

    let data = &f.config.data_dir;
    let held = acquire_profile_lease(data, &main.native_profile_id).unwrap();
    assert!(acquire_profile_lease(data, &main.native_profile_id).is_none());
    let sibling = acquire_profile_lease(data, &pi.native_profile_id).unwrap();
    assert!(acquire_profile_lease(data, &pi.native_profile_id).is_none());
    f.assert_no_key_opens();
    f.rotate_main_source();

    let old_root = main.root.with_extension("old");
    fs::rename(&main.root, &old_root).unwrap();
    assert!(!profile_root_valid(main));
    private_dir(&main.root);
    assert!(!profile_root_valid(main));
    assert!(profile_root_valid(pi));
    let fresh = reconcile_profiles(&f.config);
    assert!(fresh.iter().any(|profile| {
        profile.profile_name == main.profile_name
            && profile.native_profile_id != main.native_profile_id
            && profile_root_valid(profile)
    }));
    assert!(fresh.iter().any(|profile| profile == pi));

    drop((held, sibling));
    assert!(acquire_profile_lease(data, &pi.native_profile_id).is_some());
}
