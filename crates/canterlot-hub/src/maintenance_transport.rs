//! Локальный транспорт обслуживания установщика (заглушка до реализации).

use std::{
    fmt,
    path::{Path, PathBuf},
};

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{DeploymentKind, HubConfig},
    installation::Installation,
    maintenance_coordinator::{CoordinatorError, MaintenanceCoordinator},
    session::Registry,
};

pub const TRANSPORT_DIR: &str = ".maintenance-rpc";
pub const TRANSPORT_SOCKET: &str = "rpc.sock";
pub const TRANSPORT_LOCK: &str = "lifetime.lock";
pub const MAX_REQUEST_BYTES: usize = 128 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    UnsupportedDeployment,
    LayoutInvalid,
    StoreUnsafe,
    DirUnsafe,
    LockUnsafe,
    SocketUnsafe,
    Busy,
    Unavailable,
    PeerRejected,
    ProtocolInvalid,
    ProtocolTooLarge,
    Shutdown,
    Io,
    TaskFailed,
    Coordinator(CoordinatorError),
}

impl TransportError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnsupportedDeployment => "transport_unsupported_deployment",
            Self::LayoutInvalid => "transport_layout_invalid",
            Self::StoreUnsafe => "transport_store_unsafe",
            Self::DirUnsafe => "transport_dir_unsafe",
            Self::LockUnsafe => "transport_lock_unsafe",
            Self::SocketUnsafe => "transport_socket_unsafe",
            Self::Busy => "transport_busy",
            Self::Unavailable => "transport_unavailable",
            Self::PeerRejected => "transport_peer_rejected",
            Self::ProtocolInvalid => "transport_protocol_invalid",
            Self::ProtocolTooLarge => "transport_protocol_too_large",
            Self::Shutdown => "transport_shutting_down",
            Self::Io => "transport_io",
            Self::TaskFailed => "transport_task_failed",
            Self::Coordinator(error) => error.code(),
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for TransportError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportLayout {
    store_dir: PathBuf,
}

impl TransportLayout {
    pub fn from_hub_config(config: &HubConfig) -> Result<Option<Self>, TransportError> {
        let _ = config;
        Err(TransportError::Unavailable)
    }

    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    pub fn dir(&self) -> PathBuf {
        self.store_dir.join(TRANSPORT_DIR)
    }

    pub fn socket(&self) -> PathBuf {
        self.dir().join(TRANSPORT_SOCKET)
    }

    pub fn lock(&self) -> PathBuf {
        self.dir().join(TRANSPORT_LOCK)
    }

    pub async fn bind_server(
        self,
        pool: PgPool,
        registry: Registry,
        installation: Installation,
    ) -> Result<MaintenanceTransportServer, TransportError> {
        let _ = (pool, registry, installation);
        Err(TransportError::Unavailable)
    }
}

pub struct MaintenanceTransportServer {
    _private: (),
}

impl MaintenanceTransportServer {
    pub async fn bind(
        coordinator: MaintenanceCoordinator,
        registry: Registry,
        layout: TransportLayout,
    ) -> Result<Self, TransportError> {
        let _ = (coordinator, registry, layout);
        Err(TransportError::Unavailable)
    }

    pub async fn serve(self, shutdown: CancellationToken) -> Result<(), TransportError> {
        let _ = shutdown;
        Err(TransportError::Unavailable)
    }
}

pub fn peer_uid_matches(peer_uid: Option<u32>, expected_uid: u32) -> bool {
    let _ = (peer_uid, expected_uid);
    false
}

pub async fn run_client(config: &Path) -> u8 {
    let _ = config;
    2
}
