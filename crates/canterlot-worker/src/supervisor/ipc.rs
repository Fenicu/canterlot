use std::{
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use canterlot_proto::limits::IPC_MAX_MESSAGE_BYTES;
use prost::Message;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("ipc I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("ipc message exceeds the limit")]
    TooLarge,
    #[error("invalid ipc message")]
    Decode,
    #[error("ipc directory must be private and owned by the current user")]
    Directory,
    #[error("ipc_path_too_long")]
    PathTooLong,
}

pub(crate) fn validate_socket_path(socket: &Path) -> Result<(), IpcError> {
    if socket.as_os_str().as_bytes().len() > 107 {
        return Err(IpcError::PathTooLong);
    }
    Ok(())
}

pub async fn read_message<M: Message + Default, R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<M, IpcError> {
    let mut length = [0_u8; 4];
    reader.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > IPC_MAX_MESSAGE_BYTES {
        return Err(IpcError::TooLarge);
    }
    let mut buffer = vec![0_u8; length];
    reader.read_exact(&mut buffer).await?;
    M::decode(buffer.as_slice()).map_err(|_| IpcError::Decode)
}

pub async fn write_message<M: Message, W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &M,
) -> Result<(), IpcError> {
    let length = message.encoded_len();
    if length > IPC_MAX_MESSAGE_BYTES {
        return Err(IpcError::TooLarge);
    }
    let mut buffer = Vec::with_capacity(4 + length);
    buffer.extend_from_slice(
        &u32::try_from(length)
            .map_err(|_| IpcError::TooLarge)?
            .to_be_bytes(),
    );
    message
        .encode(&mut buffer)
        .map_err(|_| IpcError::TooLarge)?;
    writer.write_all(&buffer).await?;
    writer.flush().await?;
    Ok(())
}

pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && std::hint::black_box(
            left.iter()
                .zip(right)
                .fold(0_u8, |difference, (a, b)| difference | (a ^ b)),
        ) == 0
}

/// Временное имя рядом с боевым: суффикс `.tmp` короче `.sock`, поэтому путь не растёт
/// и укладывается в `SUN_LEN`. `None` — боевой путь сам кончается на `.tmp`.
fn staging_path(socket: &Path) -> Result<Option<PathBuf>, IpcError> {
    let staged = socket.with_extension("tmp");
    if staged == socket {
        return Ok(None);
    }
    validate_socket_path(&staged)?;
    Ok(Some(staged))
}

fn remove_socket(socket: &Path) -> Result<(), IpcError> {
    match fs::remove_file(socket) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub struct IpcServer {
    listener: UnixListener,
    socket: PathBuf,
    identity: (u64, u64),
    secret: Vec<u8>,
    uid: u32,
}

pub struct IpcConnection {
    stream: UnixStream,
}

impl IpcConnection {
    pub fn into_split(self) -> (OwnedReadHalf, OwnedWriteHalf) {
        self.stream.into_split()
    }
}

impl IpcServer {
    pub async fn bind(exec_dir: &Path, secret: Vec<u8>) -> Result<IpcServer, IpcError> {
        Self::bind_for_uid(exec_dir, secret, rustix::process::getuid().as_raw()).await
    }

    /// Отдельный uid нужен только для проверки отказа чужому пользователю.
    pub async fn bind_for_uid(
        exec_dir: &Path,
        secret: Vec<u8>,
        uid: u32,
    ) -> Result<IpcServer, IpcError> {
        Self::bind_socket(&exec_dir.join("ipc.sock"), secret, uid).await
    }

    pub(crate) async fn bind_socket(
        socket: &Path,
        secret: Vec<u8>,
        uid: u32,
    ) -> Result<IpcServer, IpcError> {
        validate_socket_path(socket)?;
        let parent = socket.parent().ok_or(IpcError::Directory)?;
        let metadata = fs::metadata(parent)?;
        if metadata.permissions().mode() & 0o077 != 0
            || metadata.uid() != rustix::process::getuid().as_raw()
        {
            return Err(IpcError::Directory);
        }
        let staged = staging_path(socket)?;
        remove_socket(socket)?;
        if let Some(staged) = &staged {
            remove_socket(staged)?;
        }
        let listener = match staged {
            Some(staged) => {
                // `bind` создаёт файл раньше `listen`: соединение в этом окне получает
                // `ECONNREFUSED`. Слушаем под временным именем и публикуем переименованием,
                // когда сокет уже принимает.
                let listener = UnixListener::bind(&staged)?;
                if let Err(error) = fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))
                {
                    let _ = fs::remove_file(&staged);
                    return Err(error.into());
                }
                #[cfg(feature = "fault-injection")]
                crate::fault_injection::hold_before_socket_publish(socket).await;
                if let Err(error) = fs::rename(&staged, socket) {
                    let _ = fs::remove_file(&staged);
                    return Err(error.into());
                }
                listener
            }
            None => {
                let listener = UnixListener::bind(socket)?;
                fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
                listener
            }
        };
        let metadata = fs::symlink_metadata(socket)?;
        Ok(IpcServer {
            listener,
            socket: socket.to_path_buf(),
            identity: (metadata.dev(), metadata.ino()),
            secret,
            uid,
        })
    }

    pub(crate) async fn restore_socket(&mut self) -> Result<(), IpcError> {
        if fs::symlink_metadata(&self.socket)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.identity)
        {
            return Ok(());
        }
        let parent = self.socket.parent().ok_or(IpcError::Directory)?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        if !fs::symlink_metadata(parent)?.is_dir() {
            return Err(IpcError::Directory);
        }
        *self = Self::bind_socket(&self.socket, self.secret.clone(), self.uid).await?;
        Ok(())
    }

    pub fn secret_matches(&self, candidate: &[u8]) -> bool {
        constant_time_eq(&self.secret, candidate)
    }

    /// Соединения других пользователей закрываются молча; ожидание продолжается.
    pub async fn accept(&self) -> Result<IpcConnection, IpcError> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            match stream.peer_cred() {
                Ok(credentials) if credentials.uid() == self.uid => {
                    return Ok(IpcConnection { stream });
                }
                _ => drop(stream),
            }
        }
    }
}
