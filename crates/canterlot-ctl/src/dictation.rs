//! Диктовка в стеке установщика: `canterlot-speech` остаётся нативной службой на хосте,
//! а хаб контейнера ходит в её unix-сокет через смонтированный каталог. Проверка сокета
//! мягкая: диктовка не останавливает ни установку, ни перенос.

use std::path::Path;

use crate::runner::{Cmd, Runner};

/// Факты о сокете, которые решают, дотянется ли до него процесс контейнера.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SocketStat {
    pub kind: String,
    pub mode: u32,
    pub gid: u32,
    pub uid: u32,
}

/// Разбор `stat -c '%F|%a|%g|%u'`: формат задаёт вызывающий, поля фиксированы.
pub fn parse_stat(line: &str) -> Option<SocketStat> {
    let parts: Vec<&str> = line.trim().split('|').collect();
    let [kind, mode, gid, uid] = parts.as_slice() else {
        return None;
    };
    Some(SocketStat {
        kind: (*kind).to_owned(),
        mode: u32::from_str_radix(mode, 8).ok()?,
        gid: gid.parse().ok()?,
        uid: uid.parse().ok()?,
    })
}

/// Команда `stat` для сокета; путь — отдельный аргумент, не часть формата.
pub fn stat_cmd(socket: &Path) -> Cmd {
    Cmd {
        program: "stat".into(),
        args: vec![
            "-c".into(),
            "%F|%a|%g|%u".into(),
            "--".into(),
            socket.display().to_string(),
        ],
        stdin: None,
        as_user: None,
        env: Vec::new(),
    }
}

/// Причины, по которым хаб контейнера может не подключиться к сокету. Пустой список —
/// всё на месте. `groups` — группы процесса контейнера: его gid и добавленные group_add.
pub fn warnings(path: &Path, stat: Option<&SocketStat>, groups: &[u32]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(stat) = stat else {
        out.push(format!(
            "dictation socket {} is missing or unreadable; the hub starts without dictation",
            path.display()
        ));
        return out;
    };
    if stat.kind != "socket" {
        out.push(format!(
            "dictation path {} is {} and not a socket; the hub starts without dictation",
            path.display(),
            stat.kind
        ));
        return out;
    }
    let group_bits = (stat.mode >> 3) & 0o7;
    if group_bits & 0o6 != 0o6 && stat.mode & 0o6 != 0o6 {
        out.push(format!(
            "dictation socket {} has mode {:o}; the hub needs group or other read and write on it",
            path.display(),
            stat.mode
        ));
    }
    if !groups.contains(&stat.gid) && (stat.mode >> 3) & 0o6 == 0o6 && stat.mode & 0o6 != 0o6 {
        out.push(format!(
            "dictation socket {} belongs to gid {}; the hub process runs with gids {:?} and cannot reach it",
            path.display(),
            stat.gid,
            groups
        ));
    }
    out
}

/// Мягкая проверка перед запуском стека: сокет есть, это сокет, и группа контейнера
/// может его открыть. Подключиться от имени uid контейнера до его создания нельзя,
/// поэтому проверяются ровно те три факта, от которых зависит подключение.
pub async fn preflight(runner: &dyn Runner, socket: &Path, groups: &[u32]) -> Vec<String> {
    let out = runner.run(stat_cmd(socket)).await;
    let stat = match out {
        Ok(out) if out.status == 0 => parse_stat(&String::from_utf8_lossy(&out.stdout)),
        _ => None,
    };
    warnings(socket, stat.as_ref(), groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{FakeRunner, Output};

    fn stat(kind: &str, mode: u32, gid: u32) -> SocketStat {
        SocketStat {
            kind: kind.into(),
            mode,
            gid,
            uid: 0,
        }
    }

    #[test]
    fn parse_stat_reads_mode_and_gid() {
        let got = parse_stat("socket|660|980|0\n").unwrap();
        assert_eq!(got, stat("socket", 0o660, 980));
        assert!(parse_stat("socket|660|980").is_none());
        assert!(parse_stat("socket|zz|980|0").is_none());
    }

    #[test]
    fn warnings_are_soft_and_name_the_socket() {
        let path = Path::new("/run/canterlot-speech/speech.sock");
        assert!(warnings(path, Some(&stat("socket", 0o660, 980)), &[980]).is_empty());
        // Другая группа, но добавлена в процесс — подключение возможно.
        assert!(warnings(path, Some(&stat("socket", 0o660, 44)), &[980, 44]).is_empty());
        let wrong_group = warnings(path, Some(&stat("socket", 0o660, 44)), &[980]);
        assert_eq!(wrong_group.len(), 1);
        assert!(wrong_group[0].contains("gid 44"), "{wrong_group:?}");
        assert!(!wrong_group[0].contains("failed"), "{wrong_group:?}");
        let wrong_mode = warnings(path, Some(&stat("socket", 0o600, 980)), &[980]);
        assert!(wrong_mode[0].contains("mode 600"), "{wrong_mode:?}");
        let regular = warnings(path, Some(&stat("regular file", 0o660, 980)), &[980]);
        assert!(regular[0].contains("regular file"), "{regular:?}");
        let missing = warnings(path, None, &[980]);
        assert!(missing[0].contains("missing"), "{missing:?}");
    }

    #[tokio::test]
    async fn preflight_reads_the_socket_through_the_runner() {
        let runner = FakeRunner::new();
        runner.script(
            "stat",
            &["-c", "%F|%a|%g|%u"],
            Output::ok("socket|660|980|0\n"),
        );
        let path = Path::new("/run/canterlot-speech/speech.sock");
        assert!(preflight(&runner, path, &[980]).await.is_empty());
        assert_eq!(
            runner.calls()[0].args,
            [
                "-c",
                "%F|%a|%g|%u",
                "--",
                "/run/canterlot-speech/speech.sock"
            ]
        );
        // Ошибка stat — тоже мягкая: только предупреждение.
        let broken = FakeRunner::new();
        broken.set_default(Output::failed(1, "No such file"));
        assert_eq!(preflight(&broken, path, &[980]).await.len(), 1);
    }
}
