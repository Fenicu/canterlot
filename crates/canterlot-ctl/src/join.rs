//! `canterlot join`: привязка машины к хабу по одноразовому коду.
//!
//! Код уходит хабу только после двух проверок. Сначала УЦ, полученный без доверия
//! (`GetCa` через проверку, которая лишь запоминает цепочку), сверяется с `--pin`. Затем
//! открывается новое соединение, проверяющее цепочку этим УЦ и имя `--hub` в SAN; код
//! читается и отправляется только по нему. Соединение без доверия больше ни для чего не служит.

use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_proto::enroll::v1::{
    GetCaRequest, JoinRequest, worker_enroll_client::WorkerEnrollClient,
};
use hyper_util::rt::TokioIo;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tonic::transport::{Channel, Endpoint, Uri};
use uuid::Uuid;

use crate::{
    cli::{JoinArgs, Version},
    error::CtlError,
    layout::Layout,
    ops::{self, OpKind, OpRecord, OpResult},
    release::{self, ReleaseSource},
    render,
    runner::Runner,
    stack::{cmd, run_ok},
    state::{self, WorkerClass},
    tls::pin_of,
    worker::{self, MachineIds, WorkerHost},
    worker_floor::{self, PreFloorSwitch},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct JoinReport {
    pub machine_id: Uuid,
    pub version: Version,
    pub hub_url: String,
    pub notes: Vec<String>,
}

impl fmt::Display for JoinReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "canterlot worker {} is connected to {} as machine {}.",
            self.version, self.hub_url, self.machine_id
        )?;
        for note in &self.notes {
            writeln!(f, "Note: {note}")?;
        }
        Ok(())
    }
}

/// Адрес хаба `host:port`; IPv6 — в квадратных скобках.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HubAddr {
    pub host: String,
    pub port: u16,
}

impl HubAddr {
    pub fn parse(text: &str) -> Result<Self, CtlError> {
        let bad = || CtlError::BadHubAddress(text.into());
        let text = text.trim();
        let text = text
            .strip_prefix("https://")
            .unwrap_or(text)
            .trim_end_matches('/');
        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (host, rest) = rest.split_once(']').ok_or_else(bad)?;
            (host, rest.strip_prefix(':').ok_or_else(bad)?)
        } else {
            text.rsplit_once(':').ok_or_else(bad)?
        };
        let port: u16 = port.parse().map_err(|_| bad())?;
        if host.is_empty() || host.contains(['/', ' ', '@']) || port == 0 {
            return Err(bad());
        }
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }

    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn server_name(&self) -> Result<ServerName<'static>, CtlError> {
        ServerName::try_from(self.host.clone())
            .map_err(|_| CtlError::BadHubAddress(self.authority()))
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Принимает любую цепочку и запоминает её. Годится только для `GetCa`: ответ затем
/// сверяется с `--pin`, а код по этому соединению не идёт.
#[derive(Debug)]
struct CaptureOnly {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for CaptureOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

type Chain = Vec<CertificateDer<'static>>;

/// Полная проверка webpki; принятая цепочка запоминается, чтобы потом сверить с ней
/// адрес, который вернёт хаб.
#[derive(Debug)]
struct Recording {
    inner: Arc<WebPkiServerVerifier>,
    chain: Mutex<Option<Chain>>,
}

impl ServerCertVerifier for Recording {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified =
            self.inner
                .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)?;
        let mut chain = vec![end_entity.clone().into_owned()];
        chain.extend(intermediates.iter().map(|c| c.clone().into_owned()));
        *self.chain.lock().expect("chain lock") = Some(chain);
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn client_config(verifier: Arc<dyn ServerCertVerifier>) -> Result<ClientConfig, CtlError> {
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| CtlError::Other(format!("tls_error: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

type TlsSlot = Arc<Mutex<Option<rustls::Error>>>;

/// Канал tonic поверх своего TLS: так проверку выбирает утилита, а не `ClientTlsConfig`.
/// Ошибка рукопожатия rustls кладётся в `slot`, чтобы отличить чужое имя от чужого УЦ.
async fn channel(addr: &HubAddr, config: ClientConfig, slot: TlsSlot) -> Result<Channel, CtlError> {
    let config = Arc::new(config);
    let name = addr.server_name()?;
    let target = (addr.host.clone(), addr.port);
    let connector = tower::service_fn(move |_: Uri| {
        let config = config.clone();
        let name = name.clone();
        let target = target.clone();
        let slot = slot.clone();
        async move {
            let tcp = tokio::net::TcpStream::connect((target.0.as_str(), target.1)).await?;
            let tls = tokio_rustls::TlsConnector::from(config)
                .connect(name, tcp)
                .await
                .inspect_err(|err| {
                    if let Some(tls) = err
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                    {
                        *slot.lock().expect("tls slot") = Some(tls.clone());
                    }
                })?;
            Ok::<_, io::Error>(TokioIo::new(tls))
        }
    });
    Endpoint::from_shared(format!("http://{}", addr.authority()))
        .map_err(|_| CtlError::BadHubAddress(addr.authority()))?
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(CALL_TIMEOUT)
        .connect_with_connector(connector)
        .await
        .map_err(|err| CtlError::HubUnreachable(format!("{}: {err}", addr.authority())))
}

/// Шаг 1: УЦ без доверия и сверка с `--pin`.
async fn fetch_pinned_ca(addr: &HubAddr, pin: &str) -> Result<Vec<u8>, CtlError> {
    let capture = Arc::new(CaptureOnly {
        provider: provider(),
    });
    let channel = channel(addr, client_config(capture)?, TlsSlot::default()).await?;
    let ca_der = WorkerEnrollClient::new(channel)
        .get_ca(GetCaRequest {})
        .await
        .map_err(|status| CtlError::JoinRefused(status.message().to_owned()))?
        .into_inner()
        .ca_der;
    let got = pin_of(&ca_der);
    if !got.eq_ignore_ascii_case(pin.trim()) {
        return Err(CtlError::PinMismatch {
            want: pin.trim().to_owned(),
            got,
        });
    }
    Ok(ca_der)
}

struct Verified {
    channel: Channel,
    verifier: Arc<WebPkiServerVerifier>,
    chain: Chain,
}

/// Шаг 2: новое соединение с проверкой цепочки по закреплённому УЦ и имени `--hub`.
async fn verified_channel(addr: &HubAddr, ca_der: &[u8]) -> Result<Verified, CtlError> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(ca_der.to_vec()))
        .map_err(|err| CtlError::TlsUntrusted(format!("unusable CA certificate: {err}")))?;
    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .map_err(|err| CtlError::TlsUntrusted(err.to_string()))?;
    let recording = Arc::new(Recording {
        inner: inner.clone(),
        chain: Mutex::new(None),
    });
    let slot = TlsSlot::default();
    let result = channel(addr, client_config(recording.clone())?, slot.clone()).await;
    let failure = slot.lock().expect("tls slot").take();
    match (result, failure) {
        (Ok(channel), _) => {
            let chain = recording
                .chain
                .lock()
                .expect("chain lock")
                .take()
                .ok_or_else(|| CtlError::TlsUntrusted("no verified chain".into()))?;
            Ok(Verified {
                channel,
                verifier: inner,
                chain,
            })
        }
        (
            Err(_),
            Some(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )),
        ) => Err(CtlError::SanMismatch {
            host: addr.host.clone(),
        }),
        (Err(_), Some(err)) => Err(CtlError::TlsUntrusted(err.to_string())),
        (Err(err), None) => Err(err),
    }
}

/// Покрывает ли проверенная цепочка другой адрес (тот, что хаб вернул в ответе).
fn chain_names(verified: &Verified, addr: &HubAddr) -> bool {
    let Ok(name) = addr.server_name() else {
        return false;
    };
    let Some((end_entity, intermediates)) = verified.chain.split_first() else {
        return false;
    };
    verified
        .verifier
        .verify_server_cert(end_entity, intermediates, &name, &[], UnixTime::now())
        .is_ok()
}

fn read_code(args: &JoinArgs, host: &WorkerHost) -> Result<String, CtlError> {
    let code = match args.code.as_deref() {
        Some("-") => {
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            line
        }
        Some(code) => code.to_owned(),
        None => host.ask("Join code", "--code")?,
    };
    let code = code.trim().to_owned();
    if code.is_empty() {
        return Err(CtlError::BadAnswer("empty join code".into()));
    }
    Ok(code)
}

struct Joined {
    ids: MachineIds,
    token: String,
    ca_pem: String,
    hub: HubAddr,
    notes: Vec<String>,
}

fn parse_uuid(text: &str, field: &str) -> Result<Uuid, CtlError> {
    text.parse()
        .map_err(|_| CtlError::BadOutput(format!("join response {field}")))
}

struct PreparedHub {
    ca_der: Vec<u8>,
    verified: Verified,
}

/// Шаги 1–2 без кода: сверка УЦ с --pin и отдельное проверенное соединение.
async fn prepare_hub(args: &JoinArgs, addr: &HubAddr) -> Result<PreparedHub, CtlError> {
    let ca_der = fetch_pinned_ca(addr, &args.pin).await?;
    let verified = verified_channel(addr, &ca_der).await?;
    Ok(PreparedHub { ca_der, verified })
}

/// Шаг 3: код читается и отправляется только после подготовки выпуска и проверки
/// совместимости хранилища. Ошибки не несут код или токен.
async fn redeem_code(
    args: &JoinArgs,
    addr: &HubAddr,
    host: &WorkerHost,
    version: &Version,
    prepared: PreparedHub,
) -> Result<Joined, CtlError> {
    let code = read_code(args, host)?;
    let reply = WorkerEnrollClient::new(prepared.verified.channel.clone())
        .join(JoinRequest {
            code,
            hostname: host.hostname.clone(),
            worker_version: version.to_string(),
        })
        .await
        .map_err(|status| CtlError::JoinRefused(status.message().to_owned()))?
        .into_inner();
    if reply.ca_der != prepared.ca_der {
        return Err(CtlError::JoinRefused(
            "ca_changed: the hub answered with a different CA than the pinned one".into(),
        ));
    }
    let ids = MachineIds {
        machine_id: parse_uuid(&reply.machine_id, "machine_id")?,
        installation_id: parse_uuid(&reply.installation_id, "installation_id")?,
        restore_generation: parse_uuid(&reply.restore_generation, "restore_generation")?,
    };
    if reply.token.is_empty() {
        return Err(CtlError::BadOutput("join response token".into()));
    }
    // Адрес из ответа берётся, только если его называет уже проверенный сертификат;
    // иначе воркер ходит туда, где имя проверено.
    let mut notes = Vec::new();
    let mut hub = addr.clone();
    if !reply.grpc_endpoint.is_empty()
        && let Ok(advertised) = HubAddr::parse(&reply.grpc_endpoint)
        && advertised != hub
    {
        if chain_names(&prepared.verified, &advertised) {
            hub = advertised;
        } else {
            notes.push(format!(
                "the hub advertises {}, which its certificate does not name; this worker uses {}",
                advertised.authority(),
                hub.authority()
            ));
        }
    }
    Ok(Joined {
        ids,
        token: reply.token,
        ca_pem: pem::encode(&pem::Pem::new("CERTIFICATE", prepared.ca_der)),
        hub,
        notes,
    })
}

fn read_machine_id(layout: &Layout) -> Result<Uuid, CtlError> {
    let text = std::fs::read_to_string(layout.worker_config_dir().join("worker.toml"))?;
    let table: toml::Table = toml::from_str(&text)?;
    table
        .get("machine_id")
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| CtlError::BadOutput("worker.toml machine_id".into()))
}

fn read_hub_url(layout: &Layout) -> Result<String, CtlError> {
    let text = std::fs::read_to_string(layout.worker_config_dir().join("worker.toml"))?;
    let table: toml::Table = toml::from_str(&text)?;
    table
        .get("hub_url")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| CtlError::BadOutput("worker.toml hub_url".into()))
}

fn identity_present(layout: &Layout) -> bool {
    let dir = layout.worker_config_dir();
    dir.join("worker.toml").is_file() && dir.join("token").is_file()
}

/// `show-user` своего пользователя доступен без прав: `sudo -n` здесь только мешает.
async fn linger_is_on(runner: &dyn Runner, user: &str) -> bool {
    let shown = runner
        .run(cmd("loginctl", &["show-user", user, "-p", "Linger"]))
        .await;
    matches!(&shown, Ok(out) if out.status == 0
        && String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.trim() == "Linger=yes"))
}

/// Включение своего пользователя обычно разрешено polkit без sudo; sudo — запасной путь.
/// Код `enable-linger` сам по себе ничего не говорит о состоянии, поэтому его читаем заново.
async fn enable_linger(runner: &dyn Runner, host: &WorkerHost, notes: &mut Vec<String>) {
    if linger_is_on(runner, &host.user).await {
        return;
    }
    let _ = runner
        .run(cmd("loginctl", &["enable-linger", &host.user]))
        .await;
    if !linger_is_on(runner, &host.user).await {
        let _ = runner
            .run(cmd(
                "sudo",
                &["-n", "loginctl", "enable-linger", &host.user],
            ))
            .await;
    }
    if !linger_is_on(runner, &host.user).await {
        notes.push(format!(
            "the worker stops when you log out until lingering is on: run `sudo loginctl enable-linger {}`",
            host.user
        ));
    }
}

fn active_marker_path(ops_dir: &Path, id: &ops::OpId) -> PathBuf {
    ops_dir.join(format!(".active-{}.pid", id.0))
}

fn mark_join_active(ops_dir: &Path, id: &ops::OpId) -> Result<(), CtlError> {
    let pid = std::process::id().to_string();
    crate::fsx::write_atomic_mode(&active_marker_path(ops_dir, id), pid.as_bytes(), 0o600)
}

fn active_join_is_alive(ops_dir: &Path, id: &ops::OpId) -> bool {
    let Ok(text) = std::fs::read_to_string(active_marker_path(ops_dir, id)) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return false;
    };
    Path::new("/proc").join(pid.to_string()).exists()
}

fn clear_active_marker(ops_dir: &Path, id: &ops::OpId) {
    let _ = std::fs::remove_file(active_marker_path(ops_dir, id));
}

fn resolve_join_version(args: &JoinArgs) -> Result<Version, CtlError> {
    match &args.from_dir {
        Some(dir) => {
            let found = release::dir_version(dir)?;
            if let Some(want) = &args.version
                && want != &found
            {
                return Err(CtlError::Other(format!(
                    "version_mismatch: --version {want} but {} holds {found}",
                    dir.display()
                )));
            }
            Ok(found)
        }
        None => match &args.version {
            Some(v) => Ok(v.clone()),
            None => Version::parse(env!("CARGO_PKG_VERSION")),
        },
    }
}

pub async fn join(
    args: &JoinArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
) -> Result<JoinReport, CtlError> {
    let addr = HubAddr::parse(&args.hub)?;
    let ops_dir = layout.worker_ops_dir();
    let (version, class, mut rec) = {
        let _lock = ops::lock(&ops_dir)?;
        // Прерванное обновление не переквалифицируется join в отказ до изменений:
        // его свидетельство и возможное намерение остаются для разбора вперёд.
        if let Some(stale) = ops::unfinished(&ops_dir)? {
            if stale.kind == OpKind::Update {
                if worker_files_installed(layout) && !args.replace {
                    return Err(CtlError::AlreadyJoined);
                }
                return Err(CtlError::Unfinished(stale));
            }
            if active_join_is_alive(&ops_dir, &stale.id) {
                return Err(CtlError::Unfinished(stale));
            }
            let id = stale.id.clone();
            let mut stale = stale;
            ops::finish(
                &ops_dir,
                &mut stale,
                OpResult::FailedBeforeChange {
                    reason: "interrupted; superseded by a new join".into(),
                },
            )?;
            clear_active_marker(&ops_dir, &id);
        }
        let class = state::classify_worker(layout)?;
        if class == WorkerClass::Installed && !args.replace {
            return Err(CtlError::AlreadyJoined);
        }
        let version = resolve_join_version(args)?;
        let mut rec = ops::begin(
            &ops_dir,
            OpRecord::new(OpKind::Install, Some(version.clone())),
        )?;
        if let Err(error) = mark_join_active(&ops_dir, &rec.id) {
            let _ = ops::finish(
                &ops_dir,
                &mut rec,
                OpResult::FailedBeforeChange {
                    reason: error.to_string(),
                },
            );
            clear_active_marker(&ops_dir, &rec.id);
            return Err(error);
        }
        (version, class, rec)
    };
    // Замок каталога операций отпущен на время сети: активная запись с pid не даёт
    // другому join принять её за упавшую, а update/install видят незавершённую запись.
    let outcome = run(
        args, &addr, layout, runner, src, host, &version, class, &ops_dir, &mut rec,
    )
    .await;
    {
        let _lock = ops::lock(&ops_dir)?;
        match outcome {
            Ok(report) => {
                let finish = ops::finish(&ops_dir, &mut rec, OpResult::Done);
                clear_active_marker(&ops_dir, &rec.id);
                finish.map(|()| report)
            }
            Err(err) => {
                let switched = rec.history.iter().any(|(_, phase)| phase == "switch");
                let marker_cleanup = err.to_string().contains("join_marker_cleanup_failed")
                    || err.to_string().contains("join_marker_unresolved");
                let result = if switched || marker_cleanup {
                    OpResult::NeedsOwner {
                        steps: vec![
                            err.to_string(),
                            "join changed the worker link or marker state before failing; inspect the current link, unit, running process, and rollback marker, then recover forward instead of deleting evidence".into(),
                        ],
                    }
                } else {
                    OpResult::FailedBeforeChange {
                        reason: err.to_string(),
                    }
                };
                let _ = ops::finish(&ops_dir, &mut rec, result);
                clear_active_marker(&ops_dir, &rec.id);
                Err(err)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_files_installed(layout: &Layout) -> bool {
    layout.worker_config_dir().join("worker.toml").is_file()
        && layout.worker_config_dir().join("token").is_file()
        && layout.worker_unit().is_file()
}

fn open_join_floor_gates(
    layout: &Layout,
    version: &Version,
    resume: bool,
    operation: &str,
) -> Result<Vec<PreFloorSwitch>, CtlError> {
    if worker_floor::floor_aware(version.as_str()) {
        return Ok(Vec::new());
    }
    let mut data_dirs = Vec::new();
    if resume || layout.worker_config_dir().join("worker.toml").is_file() {
        let existing = worker_floor::configured_data_dir(layout).map_err(|detail| {
            CtlError::Other(format!(
                "worker_reader_floor_data_dir: {detail}; refusing pre-floor join on retained or replace state"
            ))
        })?;
        data_dirs.push(existing);
    }
    if !resume {
        let effective = layout.worker_data_dir();
        if !data_dirs.contains(&effective) {
            data_dirs.push(effective);
        }
    }
    let mut gates = Vec::new();
    for data_dir in data_dirs {
        match worker_floor::open_pre_floor_switch(&data_dir, operation) {
            Ok(gate) => gates.push(gate),
            Err(detail) => {
                let _ = cleanup_owned_join_gates(&gates, operation);
                return Err(CtlError::Other(detail));
            }
        }
    }
    Ok(gates)
}

fn cleanup_owned_join_gates(gates: &[PreFloorSwitch], operation: &str) -> Result<(), String> {
    let mut errors = Vec::new();
    for gate in gates {
        if let Err(detail) = worker_floor::remove_owned_intent(&gate.data_dir, operation) {
            errors.push(detail);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("join_marker_cleanup_failed: {}", errors.join("; ")))
    }
}

#[allow(clippy::too_many_arguments)]
fn fail_prechange(gates: &[PreFloorSwitch], operation: &str, error: CtlError) -> CtlError {
    match cleanup_owned_join_gates(gates, operation) {
        Ok(()) => error,
        Err(detail) => CtlError::Other(format!("{error}; {detail}")),
    }
}

fn settle_join_marker_after_success(layout: &Layout) -> Result<(), String> {
    let data_dir = worker_floor::configured_data_dir(layout)
        .map_err(|detail| format!("worker data_dir is unavailable after join: {detail}"))?;
    let Some(_lock) = worker_floor::lock_existing_private_data_dir(&data_dir)? else {
        return Ok(());
    };
    worker_floor::settle_marker_under_lock(&data_dir, &layout.worker_ops_dir(), None)
}

#[allow(clippy::too_many_arguments)]
async fn run(
    args: &JoinArgs,
    addr: &HubAddr,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
    version: &Version,
    class: WorkerClass,
    ops_dir: &Path,
    rec: &mut OpRecord,
) -> Result<JoinReport, CtlError> {
    let home = worker::home_of(layout)?;
    // Тождество без юнита — прошлый join упал после обмена: код второй раз не нужен.
    let resume = class != WorkerClass::Installed && identity_present(layout);
    let mut notes = Vec::new();
    let prepared_hub = if resume {
        None
    } else {
        Some(prepare_hub(args, addr).await?)
    };
    let resumed = if resume {
        Some((read_machine_id(layout)?, read_hub_url(layout)?))
    } else {
        None
    };

    ops::advance(ops_dir, rec, "release")?;
    let gates = open_join_floor_gates(layout, version, resume, &rec.id.0)?;

    let assets = release::asset_names(version);
    let names = [assets.worker.as_str(), "SHA256SUMS"];
    let staged_result = match &args.from_dir {
        Some(dir) => release::from_dir(dir, &names),
        None => {
            let staging = layout.worker_staging();
            match crate::fsx::ensure_dir(home, &staging, 0o700) {
                Ok(_) => release::fetch(src, version, &names, &staging).await,
                Err(err) => Err(err),
            }
        }
    };
    let (staged, fetched) = match staged_result {
        Ok(staged) => (staged, args.from_dir.is_none()),
        Err(error) => return Err(fail_prechange(&gates, &rec.id.0, error)),
    };
    if staged.version != *version {
        let error = CtlError::Other(format!(
            "version_mismatch: {} holds {}, the operation targets {version}",
            staged.dir.display(),
            staged.version
        ));
        if fetched {
            let _ = std::fs::remove_dir_all(&staged.dir);
        }
        return Err(fail_prechange(&gates, &rec.id.0, error));
    }
    let Some(archive) = staged.files.get(&assets.worker) else {
        let error = CtlError::AssetMissing(assets.worker.clone());
        if fetched {
            let _ = std::fs::remove_dir_all(&staged.dir);
        }
        return Err(fail_prechange(&gates, &rec.id.0, error));
    };
    let installed = worker::install_release(layout, archive, version);
    if fetched {
        let _ = std::fs::remove_dir_all(&staged.dir);
    }
    if let Err(error) = installed {
        return Err(fail_prechange(&gates, &rec.id.0, error));
    }

    let (machine_id, hub_url) = if let Some(prepared) = prepared_hub {
        if let Err(error) = ops::advance(ops_dir, rec, "exchange") {
            return Err(fail_prechange(&gates, &rec.id.0, error));
        }
        let joined = match redeem_code(args, addr, host, version, prepared).await {
            Ok(joined) => joined,
            Err(error) => return Err(fail_prechange(&gates, &rec.id.0, error)),
        };
        let hub_url = format!("https://{}", joined.hub.authority());
        let agents = worker::detect_agents(runner, None).await;
        if let Err(error) = worker::write_identity(
            layout,
            &joined.ids,
            &joined.ca_pem,
            &joined.token,
            &hub_url,
            &agents,
        ) {
            return Err(fail_prechange(&gates, &rec.id.0, error));
        }
        notes.extend(joined.notes);
        (joined.ids.machine_id, hub_url)
    } else {
        resumed.expect("resume identity is read before gates")
    };

    if let Some(exe) = &host.self_exe {
        let own = Version::parse(env!("CARGO_PKG_VERSION"))?;
        if let Err(error) = worker::install_ctl(layout, exe, &own) {
            return Err(fail_prechange(&gates, &rec.id.0, error));
        }
    }
    if let Err(error) = ops::advance(ops_dir, rec, "switch") {
        return Err(fail_prechange(&gates, &rec.id.0, error));
    }
    match crate::fsx::replace_symlink_synced(
        &Path::new("releases").join(version.as_str()),
        &layout.worker_current(),
    ) {
        Ok(()) => {}
        Err(crate::fsx::LinkSwitchError::BeforeRename(error)) => {
            return Err(fail_prechange(&gates, &rec.id.0, error));
        }
        Err(crate::fsx::LinkSwitchError::AfterRenameSync(error)) => {
            let mut message = format!(
                "join_current_link_sync_failed: current was replaced to {version}, but its parent directory sync failed: {error}"
            );
            if !gates.is_empty() {
                message.push_str("; the rollback marker remains in the worker data directory");
            }
            message.push_str(
                "; the worker unit was NOT enabled or restarted and reboot may revert current; recover forward with a compatible floor-aware release and do not start an older release manually",
            );
            return Err(CtlError::Other(message));
        }
    }

    ops::advance(ops_dir, rec, "unit")?;
    let unit = layout.worker_unit();
    if let Some(dir) = unit.parent() {
        crate::fsx::ensure_dir(home, dir, 0o755)?;
    }
    crate::fsx::write_atomic_mode(&unit, render::render_worker_unit().as_bytes(), 0o644)?;
    enable_linger(runner, host, &mut notes).await;
    run_ok(
        runner,
        "systemctl --user daemon-reload",
        worker::systemctl_user(&["daemon-reload"]),
    )
    .await?;
    run_ok(
        runner,
        "systemctl --user enable",
        worker::systemctl_user(&["enable", "--now", "canterlot-worker"]),
    )
    .await?;
    if class == WorkerClass::Installed {
        run_ok(
            runner,
            "systemctl --user restart",
            worker::systemctl_user(&["restart", "canterlot-worker"]),
        )
        .await?;
    }

    ops::advance(ops_dir, rec, "connect")?;
    worker::poll(host, || async {
        let status = worker::worker_status(runner, layout)
            .await
            .map_err(|err| err.to_string())?;
        if status.connected && status.version == version.as_str() {
            Ok(())
        } else {
            Err(format!(
                "worker {} is not connected yet (version {})",
                machine_id, status.version
            ))
        }
    })
    .await
    .map_err(CtlError::NotReady)?;
    if let Err(detail) = cleanup_owned_join_gates(&gates, &rec.id.0) {
        return Err(CtlError::Other(format!(
            "{detail}; the worker {machine_id} connected but the first-use API may stay blocked until the marker is resolved"
        )));
    }
    if let Err(detail) = settle_join_marker_after_success(layout) {
        return Err(CtlError::Other(format!(
            "join_marker_unresolved: {detail}; the worker {machine_id} connected but a rollback marker remains unresolved"
        )));
    }
    Ok(JoinReport {
        machine_id,
        version: version.clone(),
        hub_url,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_address_forms() {
        assert_eq!(
            HubAddr::parse("hub.example.internal:7443").unwrap(),
            HubAddr {
                host: "hub.example.internal".into(),
                port: 7443
            }
        );
        let v6 = HubAddr::parse("[2001:db8::1]:7443").unwrap();
        assert_eq!(v6.host, "2001:db8::1");
        assert_eq!(v6.authority(), "[2001:db8::1]:7443");
        assert_eq!(
            HubAddr::parse("https://192.0.2.10:7443/").unwrap().host,
            "192.0.2.10"
        );
        for bad in ["hub.example.internal", "hub:0", ":7443", "a/b:1", "[::1]"] {
            assert!(HubAddr::parse(bad).is_err(), "{bad}");
        }
    }
}
