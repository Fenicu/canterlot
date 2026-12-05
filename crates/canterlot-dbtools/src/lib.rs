//! Порядок снятия проверенного дампа базы хаба, общий для установщика (`canterlot update`)
//! и для `canterlot-hub bootstrap` в compose: дамп в `.partial`, проверка оглавления и
//! полное чтение архива, переименование. Чем запускать `pg_dump` и `pg_restore`, решает
//! вызывающий.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use async_trait::async_trait;

#[async_trait]
pub trait DumpTools: Sync {
    type Error: From<io::Error> + Send;

    /// `pg_dump -Fc` живой базы в `archive`.
    async fn dump(&self, archive: &Path) -> Result<(), Self::Error>;

    /// Оглавление архива: stdout `pg_restore --list`.
    async fn list(&self, archive: &Path) -> Result<Vec<u8>, Self::Error>;

    /// Полное чтение архива: `pg_restore -f /dev/null`.
    async fn read(&self, archive: &Path) -> Result<(), Self::Error>;

    /// Архив читается, но это не дамп базы хаба.
    fn without_migrations(&self) -> Self::Error;
}

/// Файл рядом с дампом, в который он пишется до проверки.
pub fn partial_path(dump: &Path) -> PathBuf {
    let mut name = dump.file_name().unwrap_or_default().to_os_string();
    name.push(".partial");
    dump.with_file_name(name)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Дамп читается целиком, и в его оглавлении есть таблица миграций. Одного оглавления мало:
/// обрезанный архив оно проходит.
pub async fn verify<T: DumpTools + ?Sized>(tools: &T, archive: &Path) -> Result<(), T::Error> {
    let contents = tools.list(archive).await?;
    if !String::from_utf8_lossy(&contents).contains("_sqlx_migrations") {
        return Err(tools.without_migrations());
    }
    tools.read(archive).await
}

/// Снимает дамп в `dump`: сначала в `.partial`, после проверки — переименование. Неудача
/// удаляет недописанный файл, чтобы не держать занятое место.
pub async fn dump_verified<T: DumpTools + ?Sized>(tools: &T, dump: &Path) -> Result<(), T::Error> {
    let partial = partial_path(dump);
    remove_if_exists(&partial)?;
    let result = async {
        tools.dump(&partial).await?;
        verify(tools, &partial).await
    }
    .await;
    if let Err(error) = result {
        remove_if_exists(&partial)?;
        return Err(error);
    }
    fs::File::open(&partial)?.sync_all()?;
    fs::rename(&partial, dump)?;
    if let Some(parent) = dump.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Fake {
        contents: &'static str,
        unreadable: bool,
        calls: Mutex<Vec<&'static str>>,
    }

    #[async_trait]
    impl DumpTools for Fake {
        type Error = io::Error;

        async fn dump(&self, archive: &Path) -> io::Result<()> {
            self.calls.lock().unwrap().push("dump");
            fs::write(archive, "archive")
        }

        async fn list(&self, _archive: &Path) -> io::Result<Vec<u8>> {
            self.calls.lock().unwrap().push("list");
            Ok(self.contents.into())
        }

        async fn read(&self, _archive: &Path) -> io::Result<()> {
            self.calls.lock().unwrap().push("read");
            match self.unreadable {
                true => Err(io::Error::other("unreadable")),
                false => Ok(()),
            }
        }

        fn without_migrations(&self) -> io::Error {
            io::Error::other("no migrations")
        }
    }

    #[tokio::test]
    async fn keeps_only_a_verified_dump() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.dump");
        let fake = Fake {
            contents: "TABLE DATA public _sqlx_migrations",
            ..Fake::default()
        };
        dump_verified(&fake, &path).await.unwrap();
        assert_eq!(*fake.calls.lock().unwrap(), ["dump", "list", "read"]);
        assert!(path.exists());
        assert!(!partial_path(&path).exists());

        for (contents, unreadable) in [("TABLE other", false), ("_sqlx_migrations", true)] {
            let path = dir.path().join("b.dump");
            let fake = Fake {
                contents,
                unreadable,
                ..Fake::default()
            };
            dump_verified(&fake, &path).await.unwrap_err();
            assert!(!path.exists());
            assert!(!partial_path(&path).exists());
        }
    }
}
