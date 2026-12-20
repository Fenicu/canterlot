//! HTTP/1.1 JSON на unix-сокете `/run/updater/updater.sock`. Аутентификация — права
//! файла: 0660 root:980, каталог 0750. Других входов у обновления нет.

use std::{
    convert::Infallible,
    fs,
    os::unix::fs::{PermissionsExt, chown},
    path::Path,
    sync::Arc,
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::UnixListener;

use crate::{
    error::CtlError,
    updater::{HUB_GID, preflight::Refusal, serve::Serve},
};

/// Предел тела запроса: версия и версия хаба — десятки байт.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyRequest {
    version: String,
    hub_version: String,
    request_id: String,
    #[serde(default)]
    run_id: Option<String>,
}

pub fn bind_socket(path: &Path) -> Result<UnixListener, CtlError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Сокет от прошлого запуска мог остаться: bind не заменяет файл.
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    // Группа хаба читает сокет; в тестах процесс не root — смена группы недоступна.
    let _ = chown(path, None, Some(HUB_GID));
    Ok(listener)
}

/// Права сокета — единственная аутентификация хаба: проверяются при старте и ошибка
/// останавливает процесс, иначе хаб молча не подключится.
pub fn verify_socket(path: &Path, expected_gid: u32) -> Result<(), CtlError> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(CtlError::Other(format!(
            "socket_not_socket: {}",
            path.display()
        )));
    }
    let mode = meta.mode() & 0o777;
    if mode != 0o660 || meta.gid() != expected_gid {
        return Err(CtlError::Other(format!(
            "socket_permissions: mode {mode:o}, gid {} (expected 0660, gid {expected_gid})",
            meta.gid()
        )));
    }
    Ok(())
}

pub async fn serve(listener: UnixListener, serve: Arc<Serve>) -> Result<(), CtlError> {
    loop {
        let (stream, _) = listener.accept().await?;
        let serve = serve.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(serve.clone(), request));
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn handle(
    serve: Arc<Serve>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    match (request.method().as_str(), request.uri().path()) {
        ("GET", "/status") => Ok(json(StatusCode::OK, &serve.status())),
        ("POST", "/apply") => {
            let body = match Limited::new(request.into_body(), MAX_REQUEST_BYTES)
                .collect()
                .await
            {
                Ok(body) => body.to_bytes(),
                Err(_) => {
                    eprintln!("updater: apply refused: bad_request: body too large");
                    return Ok(code(StatusCode::BAD_REQUEST, "bad_request"));
                }
            };
            let Ok(request) = serde_json::from_slice::<ApplyRequest>(&body) else {
                eprintln!("updater: apply refused: bad_request: body is not the frozen schema");
                return Ok(code(StatusCode::BAD_REQUEST, "bad_request"));
            };
            if !crate::updater::serve::valid_request_id(&request.request_id)
                || request
                    .run_id
                    .as_deref()
                    .is_some_and(|run_id| !crate::updater::serve::valid_request_id(run_id))
            {
                eprintln!("updater: apply refused: bad_request: request_id or run_id");
                return Ok(code(StatusCode::BAD_REQUEST, "bad_request"));
            }
            match serve
                .apply_reserved(
                    &request.version,
                    &request.hub_version,
                    &request.request_id,
                    request.run_id.as_deref(),
                )
                .await
            {
                Ok(accepted) => Ok(json(StatusCode::ACCEPTED, &accepted)),
                Err(refusal) if refusal.code == crate::updater::preflight::codes::BAD_REQUEST => {
                    // Код и подробность отказа видны в журнале контейнера: хаб передаёт
                    // их владельцу, но журнал остаётся, даже если ответ потерялся.
                    eprintln!("updater: apply refused: {}", refusal.summary());
                    Ok(code(StatusCode::BAD_REQUEST, "bad_request"))
                }
                Err(refusal) => {
                    eprintln!("updater: apply refused: {}", refusal.summary());
                    Ok(refusal_response(&refusal))
                }
            }
        }
        _ => Ok(code(StatusCode::NOT_FOUND, "not_found")),
    }
}

fn json<T: serde::Serialize>(status: StatusCode, value: &T) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .expect("response")
}

fn code(status: StatusCode, code: &str) -> Response<Full<Bytes>> {
    json(status, &serde_json::json!({ "code": code }))
}

fn refusal_response(refusal: &Refusal) -> Response<Full<Bytes>> {
    json(
        StatusCode::CONFLICT,
        &serde_json::json!({ "code": refusal.code, "detail": refusal.detail }),
    )
}
