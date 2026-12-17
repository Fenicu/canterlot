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
use tonic::{
    Code,
    transport::{Channel, Endpoint, Uri},
};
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

/// Шаг 3: уже прочитанный и проверенный локально код отправляется хабу.
/// Ошибки не несут код или токен.
async fn redeem_code(
    code: String,
    addr: &HubAddr,
    host: &WorkerHost,
    version: &Version,
    prepared: PreparedHub,
) -> Result<Joined, CtlError> {
    let reply = WorkerEnrollClient::new(prepared.verified.channel.clone())
        .join(JoinRequest {
            code,
            hostname: host.hostname.clone(),
            worker_version: version.to_string(),
        })
        .await
        .map_err(|status| match status.code() {
            Code::Unauthenticated
            | Code::PermissionDenied
            | Code::InvalidArgument
            | Code::FailedPrecondition
            | Code::NotFound
            | Code::AlreadyExists
            | Code::ResourceExhausted => CtlError::JoinRefused(status.message().to_owned()),
            other => CtlError::Other(format!(
                "join_exchange_uncertain: hub join request failed ({other:?}): {}",
                status.message()
            )),
        })?
        .into_inner();
    if reply.ca_der != prepared.ca_der {
        return Err(CtlError::Other(
            "join_exchange_uncertain: ca_changed: the hub accepted the join code but answered with a different CA than the pinned one"
                .into(),
        ));
    }
    let ids = MachineIds {
        machine_id: parse_uuid(&reply.machine_id, "machine_id").map_err(|_| {
            CtlError::Other(
                "join_exchange_uncertain: the hub accepted the join code but returned an invalid machine_id"
                    .into(),
            )
        })?,
        installation_id: parse_uuid(&reply.installation_id, "installation_id").map_err(|_| {
            CtlError::Other(
                "join_exchange_uncertain: the hub accepted the join code but returned an invalid installation_id"
                    .into(),
            )
        })?,
        restore_generation: parse_uuid(&reply.restore_generation, "restore_generation").map_err(
            |_| {
                CtlError::Other(
                    "join_exchange_uncertain: the hub accepted the join code but returned an invalid restore_generation"
                        .into(),
                )
            },
        )?,
    };
    if reply.token.is_empty() {
        return Err(CtlError::Other(
            "join_exchange_uncertain: the hub accepted the join code but returned an empty token"
                .into(),
        ));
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

fn read_installation_id(layout: &Layout) -> Result<Uuid, CtlError> {
    let text = std::fs::read_to_string(layout.worker_config_dir().join("worker.toml"))?;
    let table: toml::Table = toml::from_str(&text)?;
    table
        .get("installation_id")
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| CtlError::BadOutput("worker.toml installation_id".into()))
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

fn join_context(addr: &HubAddr, pin: &str) -> String {
    format!("{}|{}", addr.authority(), pin.trim().to_ascii_lowercase())
}

fn pin_join_identity(rec: &mut OpRecord, ids: &MachineIds, hub_url: &str) {
    rec.details.join_machine_id = Some(ids.machine_id);
    rec.details.join_installation_id = Some(ids.installation_id);
    rec.details.join_hub_endpoint = Some(hub_url.to_owned());
}

fn identity_checkpoint_complete(rec: &OpRecord) -> bool {
    rec.details.join_resume == Some(true)
        && rec.details.join_machine_id.is_some()
        && rec.details.join_installation_id.is_some()
        && rec.details.join_hub_endpoint.is_some()
}

fn completed_exchange_identity(rec: &OpRecord) -> bool {
    identity_checkpoint_complete(rec) && rec.history.iter().any(|(_, phase)| phase == "exchange")
}

fn exchange_unresolved(rec: &OpRecord) -> bool {
    if identity_checkpoint_complete(rec) {
        return false;
    }
    rec.details.join_exchange_uncertain
        || rec.phase == "exchange"
        || (rec.result.is_none() && rec.history.iter().any(|(_, phase)| phase == "exchange"))
}

fn join_marker_dir(layout: &Layout) -> PathBuf {
    worker_floor::configured_data_dir(layout).unwrap_or_else(|_| layout.worker_data_dir())
}

fn exchange_uncertain_steps(rec: &OpRecord, layout: &Layout) -> Vec<String> {
    let data_dir = join_marker_dir(layout);
    let record_path = layout.worker_ops_dir().join(format!("{}.json", rec.id));
    vec![
        "join_exchange_uncertain: the hub may have accepted the one-time code, but no completed worker identity checkpoint was saved; a repeated join will not send the code again".into(),
        format!(
            "inspect the worker identity files in {}, the current link, the unit, running processes and the rollback marker in {}; do not overwrite or delete evidence blindly",
            layout.worker_config_dir().display(),
            data_dir.display()
        ),
        format!(
            "operation record {} preserves this uncertain exchange; to deliberately enroll again, confirm no worker switch or process from this operation is pending, archive that record, remove only a rollback marker whose operation id is {}, then run join --replace with a fresh code",
            record_path.display(),
            rec.id
        ),
    ]
}

fn exchange_uncertain_error(rec: &OpRecord, layout: &Layout) -> CtlError {
    let steps = exchange_uncertain_steps(rec, layout);
    CtlError::Other(format!(
        "join_exchange_uncertain: {}; {}; {}",
        steps[0], steps[1], steps[2]
    ))
}

fn identity_mismatch_steps(rec: &OpRecord, layout: &Layout, detail: &str) -> Vec<String> {
    let data_dir = join_marker_dir(layout);
    let record_path = layout.worker_ops_dir().join(format!("{}.json", rec.id));
    vec![
        format!(
            "join_identity_mismatch: {detail}; no code exchange was sent and the rollback marker was preserved"
        ),
        format!(
            "inspect {} and the completed operation checkpoint (machine_id, installation_id and effective hub endpoint) in {}; the worker identity was not overwritten",
            layout.worker_config_dir().display(),
            record_path.display()
        ),
        format!(
            "restore the verified identity files or deliberately enroll again after confirming no switch is pending, archiving {}, removing only the marker for operation {} from {}, and running join --replace with a fresh code",
            record_path.display(),
            rec.id,
            data_dir.display()
        ),
    ]
}

fn identity_mismatch_error(rec: &OpRecord, layout: &Layout, detail: &str) -> CtlError {
    let steps = identity_mismatch_steps(rec, layout, detail);
    CtlError::Other(format!(
        "join_identity_mismatch: {}; {}; {}",
        steps[0].trim_start_matches("join_identity_mismatch: "),
        steps[1],
        steps[2]
    ))
}

fn validate_pinned_identity(layout: &Layout, rec: &OpRecord) -> Result<(Uuid, String), CtlError> {
    let (Some(expected_machine), Some(expected_installation), Some(expected_hub)) = (
        rec.details.join_machine_id,
        rec.details.join_installation_id,
        rec.details.join_hub_endpoint.as_deref(),
    ) else {
        return Err(identity_mismatch_error(
            rec,
            layout,
            "completed join checkpoint has no pinned machine_id, installation_id or hub endpoint",
        ));
    };
    let actual_machine = read_machine_id(layout).map_err(|_| {
        identity_mismatch_error(rec, layout, "worker.toml machine_id cannot be read")
    })?;
    let actual_installation = read_installation_id(layout).map_err(|_| {
        identity_mismatch_error(rec, layout, "worker.toml installation_id cannot be read")
    })?;
    let actual_hub = read_hub_url(layout)
        .map_err(|_| identity_mismatch_error(rec, layout, "worker.toml hub_url cannot be read"))?;
    if actual_machine != expected_machine
        || actual_installation != expected_installation
        || actual_hub != expected_hub
    {
        return Err(identity_mismatch_error(
            rec,
            layout,
            "worker identity files differ from the pinned nonsecret checkpoint",
        ));
    }
    Ok((actual_machine, actual_hub))
}

fn worker_files_installed(layout: &Layout) -> bool {
    layout.worker_config_dir().join("worker.toml").is_file()
        && layout.worker_config_dir().join("token").is_file()
        && layout.worker_unit().is_file()
}

pub async fn join(
    args: &JoinArgs,
    layout: &Layout,
    runner: &dyn Runner,
    src: &ReleaseSource,
    host: &WorkerHost,
) -> Result<JoinReport, CtlError> {
    let addr = HubAddr::parse(&args.hub)?;
    let version = resolve_join_version(args)?;
    let ops_dir = layout.worker_ops_dir();
    let _guard = ops::lock_operation(&ops_dir)?;
    let context = join_context(&addr, &args.pin);
    let mut rec = match ops::unfinished(&ops_dir)? {
        Some(mut stale) => {
            // Прерванное обновление не переквалифицируется join в отказ до изменений:
            // его свидетельство и возможное намерение остаются для разбора вперёд.
            if stale.kind == OpKind::Update {
                if worker_files_installed(layout) && !args.replace {
                    return Err(CtlError::AlreadyJoined);
                }
                return Err(CtlError::Unfinished(stale));
            }
            if stale.kind != OpKind::Install {
                return Err(CtlError::Unfinished(stale));
            }
            if stale.target.as_ref() != Some(&version)
                || stale.details.join_context.as_deref() != Some(context.as_str())
            {
                return Err(CtlError::Unfinished(stale));
            }
            if exchange_unresolved(&stale) {
                let steps = exchange_uncertain_steps(&stale, layout);
                let error = exchange_uncertain_error(&stale, layout);
                ops::finish(&ops_dir, &mut stale, OpResult::NeedsOwner { steps })?;
                return Err(error);
            }
            stale
        }
        None => {
            if let Some(outstanding) = ops::all(&ops_dir)?
                .into_iter()
                .rev()
                .find(|rec| rec.kind == OpKind::Install && exchange_unresolved(rec))
            {
                return Err(exchange_uncertain_error(&outstanding, layout));
            }
            let class = state::classify_worker(layout)?;
            if class == WorkerClass::Installed && !args.replace {
                return Err(CtlError::AlreadyJoined);
            }
            let mut rec = OpRecord::new(OpKind::Install, Some(version.clone()));
            let resume_identity =
                class != WorkerClass::Installed && identity_present(layout) && !args.replace;
            rec.details.join_context = Some(context);
            rec.details.join_replace = Some(args.replace);
            rec.details.join_resume = Some(resume_identity);
            if resume_identity {
                // Историческая политика сохранённого тождества: фиксируем
                // неконфиденциальные поля из уже существующего конфига.
                rec.details.join_machine_id = read_machine_id(layout).ok();
                rec.details.join_installation_id = read_installation_id(layout).ok();
                rec.details.join_hub_endpoint = read_hub_url(layout).ok();
            }
            ops::begin(&ops_dir, rec)?
        }
    };
    let mut local_input_failed = false;
    let outcome = run(
        args,
        &addr,
        layout,
        runner,
        src,
        host,
        &version,
        &ops_dir,
        &mut rec,
        &mut local_input_failed,
    )
    .await;
    match outcome {
        Ok(report) => {
            ops::finish(&ops_dir, &mut rec, OpResult::Done)?;
            Ok(report)
        }
        Err(err) => {
            if local_input_failed {
                return Err(err);
            }
            let text = err.to_string();
            let switched = rec.history.iter().any(|(_, phase)| phase == "switch");
            let exchange_uncertain =
                rec.details.join_exchange_uncertain || text.contains("join_exchange_uncertain");
            let identity_mismatch = text.contains("join_identity_mismatch");
            let barrier_preserved = text.contains("join_barrier_preserved");
            let marker_cleanup = text.contains("join_marker_cleanup_failed")
                || text.contains("join_marker_unresolved");
            let link_uncertain = text.contains("join_current_link_sync_failed");
            if exchange_uncertain {
                let steps = exchange_uncertain_steps(&rec, layout);
                let _ = ops::finish(&ops_dir, &mut rec, OpResult::NeedsOwner { steps });
            } else if identity_mismatch {
                let steps = identity_mismatch_steps(
                    &rec,
                    layout,
                    "worker identity does not match the completed checkpoint",
                );
                let _ = ops::finish(&ops_dir, &mut rec, OpResult::NeedsOwner { steps });
            } else if marker_cleanup || link_uncertain || barrier_preserved {
                let result = OpResult::NeedsOwner {
                    steps: vec![
                        text,
                        "join changed or preserved the worker link or marker state before failing; inspect the current link, unit, running process, rollback marker and worker operation record, then recover forward instead of deleting evidence".into(),
                    ],
                };
                let _ = ops::finish(&ops_dir, &mut rec, result);
            } else if completed_exchange_identity(&rec) {
                // Завершённое тождество и собственный маркер сохраняются: повтор
                // продолжит ту же запись и ту же операцию без нового обмена.
            } else if switched {
                let result = OpResult::NeedsOwner {
                    steps: vec![
                        text,
                        "join changed the worker link before failing; inspect the current link, unit, running process, and rollback marker, then recover forward instead of deleting evidence".into(),
                    ],
                };
                let _ = ops::finish(&ops_dir, &mut rec, result);
            } else {
                let _ = ops::finish(
                    &ops_dir,
                    &mut rec,
                    OpResult::FailedBeforeChange { reason: text },
                );
            }
            Err(err)
        }
    }
}

fn join_floor_data_dirs(
    layout: &Layout,
    resume: bool,
    prior: &[PathBuf],
) -> Result<Vec<PathBuf>, CtlError> {
    let mut data_dirs = prior.to_vec();
    if resume || layout.worker_config_dir().join("worker.toml").is_file() {
        let existing = worker_floor::configured_data_dir(layout).map_err(|detail| {
            CtlError::Other(format!(
                "worker_reader_floor_data_dir: {detail}; refusing join on retained or replace state"
            ))
        })?;
        if !data_dirs.contains(&existing) {
            data_dirs.push(existing);
        }
    }
    if !resume {
        let effective = layout.worker_data_dir();
        if !data_dirs.contains(&effective) {
            data_dirs.push(effective);
        }
    }
    Ok(data_dirs)
}

fn workdir_owned_marker_preexisting(data_dir: &Path, operation: &str) -> bool {
    matches!(
        worker_floor::inspect_rollback_intent(data_dir),
        worker_floor::RollbackIntent::Known {
            operation: Some(existing)
        } if existing == operation
    )
}

fn cleanup_owned_join_gates(gates: &[PreFloorSwitch], operation: &str) -> Result<(), String> {
    let mut errors = Vec::new();
    for gate in gates {
        if !gate.owned {
            continue;
        }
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

fn cleanup_join_gates_on_failure(
    gates: &[PreFloorSwitch],
    operation: &str,
    preserve_all: bool,
    extra_preserved: bool,
    detail: String,
) -> CtlError {
    let mut errors = Vec::new();
    let mut preserved = preserve_all || extra_preserved;
    for gate in gates {
        if gate.preexisting || preserve_all || !gate.owned {
            preserved = true;
            continue;
        }
        if let Err(error) = worker_floor::remove_owned_intent(&gate.data_dir, operation) {
            errors.push(error);
        }
    }
    let mut text = detail;
    if !errors.is_empty() {
        text = format!("join_marker_cleanup_failed: {text}; {}", errors.join("; "));
    }
    if preserved {
        CtlError::Other(format!("join_barrier_preserved: {text}"))
    } else {
        CtlError::Other(text)
    }
}

fn open_join_floor_gates(
    data_dirs: &[PathBuf],
    operation: &str,
    preserve_all: bool,
    target: &str,
) -> Result<Vec<PreFloorSwitch>, CtlError> {
    let mut gates = Vec::new();
    for data_dir in data_dirs {
        let preexisting = workdir_owned_marker_preexisting(data_dir, operation);
        let opened = if worker_floor::v3_capable(target) {
            worker_floor::check_target_floor_under_lock(data_dir, target).map(|()| None)
        } else if worker_floor::floor_aware(target) {
            worker_floor::open_pre_v3_switch(data_dir, operation, target).map(Some)
        } else {
            worker_floor::open_pre_floor_switch(data_dir, operation).map(Some)
        };
        match opened {
            Ok(Some(mut gate)) => {
                gate.preexisting = preexisting;
                gates.push(gate);
            }
            Ok(None) => {}
            Err(detail) => {
                return Err(cleanup_join_gates_on_failure(
                    &gates,
                    operation,
                    preserve_all,
                    preexisting,
                    detail,
                ));
            }
        }
    }
    Ok(gates)
}

/// Снимает только новые намерения до первой смены ссылки; уже принадлежавшие
/// возобновлённой операции ворота и барьер после записанного `switch` сохраняются.
fn fail_prechange(
    gates: &[PreFloorSwitch],
    operation: &str,
    preserve_all: bool,
    error: CtlError,
) -> CtlError {
    if gates.is_empty() {
        return error;
    }
    let mut errors = Vec::new();
    let mut preserved = preserve_all;
    for gate in gates {
        if gate.preexisting || preserve_all || !gate.owned {
            preserved = true;
            continue;
        }
        if let Err(detail) = worker_floor::remove_owned_intent(&gate.data_dir, operation) {
            errors.push(detail);
        }
    }
    if !errors.is_empty() {
        return CtlError::Other(format!(
            "join_marker_cleanup_failed: {error}; {}",
            errors.join("; ")
        ));
    }
    if preserved {
        return CtlError::Other(format!("join_barrier_preserved: {error}"));
    }
    error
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
    ops_dir: &Path,
    rec: &mut OpRecord,
    local_input_failed: &mut bool,
) -> Result<JoinReport, CtlError> {
    let home = worker::home_of(layout)?;
    let mut notes = Vec::new();
    let prior_switch = rec.history.iter().any(|(_, phase)| phase == "switch");
    if rec.details.join_resume != Some(true) && exchange_unresolved(rec) {
        return Err(exchange_uncertain_error(rec, layout));
    }
    let identity_owned = rec.details.join_resume == Some(true);
    let resumed = if identity_owned {
        Some(validate_pinned_identity(layout, rec)?)
    } else {
        None
    };
    let prepared_hub = if identity_owned {
        None
    } else {
        Some(prepare_hub(args, addr).await?)
    };

    let gate_dirs = join_floor_data_dirs(layout, identity_owned, &rec.details.join_gate_dirs)?;
    rec.details.join_gate_dirs = gate_dirs.clone();
    if rec.history.iter().any(|(_, phase)| phase == "release") {
        ops::checkpoint(ops_dir, rec)?;
    } else {
        ops::advance(ops_dir, rec, "release")?;
    }
    let gates = open_join_floor_gates(&gate_dirs, &rec.id.0, prior_switch, version.as_str())?;

    let assets = release::asset_names(version);
    let release_bin = layout.worker_release(version).join("bin/canterlot-worker");
    if !release_bin.exists() {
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
            Err(error) => {
                return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
            }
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
            return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
        }
        let Some(archive) = staged.files.get(&assets.worker) else {
            let error = CtlError::AssetMissing(assets.worker.clone());
            if fetched {
                let _ = std::fs::remove_dir_all(&staged.dir);
            }
            return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
        };
        let installed = worker::install_release(layout, archive, version);
        if fetched {
            let _ = std::fs::remove_dir_all(&staged.dir);
        }
        if let Err(error) = installed {
            return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
        }
    }

    let (machine_id, hub_url) = if let Some(resumed) = resumed {
        resumed
    } else {
        // Агенты ищутся до обмена кода: код одноразовый, а запись тождества
        // должна случиться сразу после успешного обмена.
        let agents = worker::detect_agents(runner, None).await;
        let code = match read_code(args, host) {
            Ok(code) => code,
            Err(error) => {
                if prior_switch || gates.iter().any(|gate| gate.preexisting) {
                    *local_input_failed = true;
                    return Err(error);
                }
                return Err(fail_prechange(&gates, &rec.id.0, false, error));
            }
        };
        let before_exchange = rec.clone();
        rec.details.join_exchange_uncertain = true;
        if let Err(error) = ops::advance(ops_dir, rec, "exchange") {
            *rec = before_exchange;
            return Err(CtlError::Other(format!(
                "join_exchange_uncertain: exchange phase could not be recorded: {error}"
            )));
        }
        let prepared = prepared_hub.expect("prepared hub is created before exchange");
        let joined = match redeem_code(code, addr, host, version, prepared).await {
            Ok(joined) => joined,
            Err(error) => {
                if matches!(error, CtlError::JoinRefused(_)) {
                    rec.details.join_exchange_uncertain = false;
                    return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
                }
                let message = error.to_string();
                return Err(CtlError::Other(
                    if message.starts_with("join_exchange_uncertain:") {
                        message
                    } else {
                        format!("join_exchange_uncertain: {message}")
                    },
                ));
            }
        };
        let hub_url = format!("https://{}", joined.hub.authority());
        if let Err(error) = worker::write_identity(
            layout,
            &joined.ids,
            &joined.ca_pem,
            &joined.token,
            &hub_url,
            &agents,
        ) {
            return Err(CtlError::Other(format!(
                "join_exchange_uncertain: the hub accepted the join code but the worker identity could not be written durably: {error}"
            )));
        }
        let before_identity = rec.clone();
        pin_join_identity(rec, &joined.ids, &hub_url);
        rec.details.join_resume = Some(true);
        rec.details.join_exchange_uncertain = false;
        if let Err(error) = ops::advance(ops_dir, rec, "identity") {
            *rec = before_identity;
            return Err(CtlError::Other(format!(
                "join_exchange_uncertain: identity checkpoint could not be recorded after the code exchange: {error}"
            )));
        }
        notes.extend(joined.notes);
        (joined.ids.machine_id, hub_url)
    };

    let preserve_barrier = completed_exchange_identity(rec) || prior_switch;
    if let Some(exe) = &host.self_exe {
        let own = Version::parse(env!("CARGO_PKG_VERSION"))?;
        if let Err(error) = worker::install_ctl(layout, exe, &own) {
            if preserve_barrier {
                return Err(error);
            }
            return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
        }
    }
    if let Err(error) = ops::advance(ops_dir, rec, "switch") {
        if preserve_barrier {
            return Err(error);
        }
        return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
    }
    match crate::fsx::replace_symlink_synced(
        &Path::new("releases").join(version.as_str()),
        &layout.worker_current(),
    ) {
        Ok(()) => {}
        Err(crate::fsx::LinkSwitchError::BeforeRename(error)) => {
            if preserve_barrier {
                return Err(error);
            }
            return Err(fail_prechange(&gates, &rec.id.0, prior_switch, error));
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
    if needs_restart(rec, args) {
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

fn needs_restart(rec: &OpRecord, args: &JoinArgs) -> bool {
    rec.details.join_replace == Some(true) || args.replace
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
