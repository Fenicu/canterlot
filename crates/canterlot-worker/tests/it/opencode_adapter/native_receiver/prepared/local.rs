use std::{
    fs,
    mem::MaybeUninit,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use canterlot_proto::worker::v1::{GoNativeExecutionBinding, GoPricing};
use canterlot_worker::{
    config::{NativeGoProfileConfig, WorkerConfig},
    go_profiles::{GoProfiles, PublicProfile},
    machine::go_native::{acquire_profile_lease, reconcile_profiles},
};
use rustix::{
    fd::OwnedFd,
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use uuid::Uuid;

const PROFILES: [&str; 2] = ["prepared-main", "prepared-secondary"];
const ROOTS: [&str; 2] = ["native-main", "native-secondary"];

pub(super) struct Local {
    pub(super) config: Arc<WorkerConfig>,
    pub(super) pins: [GoNativeExecutionBinding; 2],
    pub(super) roots: [PathBuf; 2],
    profiles: GoProfiles,
    sources: [PublicProfile; 2],
    watches: [OwnedFd; 2],
}

impl Local {
    pub(super) fn new(dir: &Path, harness: &str, model: &str) -> Self {
        let data = dir.join("data");
        fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        fs::set_permissions(&data, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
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
            data.display()
        ))
        .unwrap();
        let opencode = harness == "opencode";
        let roots = ROOTS.map(|name| dir.join(name));
        let profiles = GoProfiles::new(data);
        let sources = std::array::from_fn(|i| {
            fs::DirBuilder::new().mode(0o700).create(&roots[i]).unwrap();
            config.go_profiles.insert(
                PROFILES[i].into(),
                NativeGoProfileConfig {
                    opencode_worker_data: false,
                    opencode_home: opencode.then(|| roots[i].clone()),
                    pi_home: (!opencode).then(|| roots[i].clone()),
                    revision: Uuid::new_v4().to_string(),
                    usage_source: PROFILES[1 - i].into(),
                },
            );
            profiles
                .create(
                    PROFILES[1 - i],
                    &[harness.to_owned()],
                    true,
                    true,
                    format!("synthetic-usage-key-{i}").as_bytes(),
                )
                .unwrap()
        });
        let identities = reconcile_profiles(&config);
        let pins = std::array::from_fn(|i| {
            let native = identities
                .iter()
                .find(|profile| profile.profile_name == PROFILES[i])
                .unwrap();
            let source = &sources[i];
            assert!(native.usable);
            assert_ne!(native.profile_name, source.account);
            assert_ne!(native.native_profile_id, source.profile_id);
            GoNativeExecutionBinding {
                profile_name: native.profile_name.clone(),
                harness: harness.into(),
                native_profile_id: native.native_profile_id.clone(),
                native_revision: native.revision.clone(),
                usage_source: source.account.clone(),
                source_profile_id: source.profile_id.clone(),
                source_binding_revision: source.binding_revision.clone(),
                target_machine_id: config.machine_id.to_string(),
                restore_generation: config.restore_generation.to_string(),
                model: model.into(),
                pricing: GoPricing::Paid as i32,
                account_revision: 1,
                pair_generation: 1,
                approval_request_id: Uuid::new_v4().to_string(),
            }
        });
        let watches = sources.each_ref().map(|source| {
            let lease = profiles.acquire(&source.account).unwrap();
            let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
            inotify::add_watch(&fd, lease.key_file().parent().unwrap(), WatchFlags::OPEN).unwrap();
            // Проверяем тот же наблюдатель на открытии настоящего файла стенда.
            drop(fs::File::open(lease.key_file()).unwrap());
            assert!(opens(&fd) > 0);
            fd
        });
        let this = Self {
            config: Arc::new(config),
            pins,
            roots,
            profiles,
            sources,
            watches,
        };
        this.assert_no_key_opens();
        this
    }

    pub(super) fn assert_no_key_opens(&self) {
        assert_eq!(self.watches.each_ref().map(opens), [0, 0]);
    }

    pub(super) fn rotate_source(&self, index: usize) {
        let source = &self.sources[index];
        let rotated = self
            .profiles
            .rotate(
                &source.account,
                &source.binding_revision,
                true,
                true,
                true,
                b"synthetic-rotated-usage-key",
            )
            .expect("idle child must leave the polling source free to rotate");
        assert_ne!(rotated.binding_revision, source.binding_revision);
        // Отдельная операция реестра имеет право открывать свой файл.
        let counts = self.watches.each_ref().map(opens);
        assert_eq!(counts[1 - index], 0);
    }

    pub(super) fn assert_catalog_available(&self, index: usize) {
        let guard =
            acquire_profile_lease(&self.config.data_dir, &self.pins[index].native_profile_id);
        assert!(
            guard.is_some(),
            "idle child holds the exclusive catalog slot"
        );
    }

    pub(super) fn sibling_source_pin(&self, index: usize) -> GoNativeExecutionBinding {
        let mut pin = self.pins[index].clone();
        let decoy = &self.pins[1 - index];
        assert_eq!(pin.profile_name, decoy.usage_source);
        pin.usage_source.clone_from(&decoy.usage_source);
        pin.source_profile_id.clone_from(&decoy.source_profile_id);
        pin.source_binding_revision
            .clone_from(&decoy.source_binding_revision);
        pin
    }
}

fn opens(fd: &OwnedFd) -> usize {
    let mut buffer = [MaybeUninit::uninit(); 1024];
    let mut reader = inotify::Reader::new(fd, &mut buffer);
    let mut count = 0;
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
                    count += 1;
                }
            }
            Err(Errno::AGAIN) => return count,
            Err(error) => panic!("read synthetic key observations: {error}"),
        }
    }
}
