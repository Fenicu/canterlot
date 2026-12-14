//! Публикация поздней точки разреза Pi/OpenCode через манифест #250.
//!
//! Путь один: адаптер отдаёт ровно одно разовое доказательство устоявшегося
//! хода, сопровождение сверяет его со своими фактами завершающегося хода,
//! долговечно публикует манифест чекпоинта и только потом кладёт его токен
//! `c2:<hex>` в единственное поле #107 `RunFinished.resolved_fork_cut` перед
//! записью финала в SJ. Любой отказ на любом шаге — отсутствие точки, а не
//! повод сочинить её: обычный финал со всей статистикой при этом не теряется,
//! а публикация ограничена сроком контекста и не держит насос бесконечно.
//!
//! Факты, которых у адаптера нет (машина, создатель родной сессии, приватный
//! каталог манифестов), приходят только из явного доверенного контекста
//! запуска: ни из путей, ни из клиента, ни из env или строки конфигурации они
//! не выводятся. Боевая привязка этого контекста — предпосылка будущей
//! продуктивной интеграции: слой exec обязан передать машину из собственной
//! записи исполнения, создателя — из записи хаба о родной сессии, а каталог
//! манифестов — приватный каталог воркера вне проектных деревьев. Пока
//! контекста нет (`None`), путь полностью инертен и ничего не потребляет.

use std::{path::PathBuf, time::Duration};

use canterlot_proto::worker::v1::{ForkCut, ResolvedForkCut};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::adapter::LateSettledEvidence;
use crate::native_checkpoint::{
    CheckpointBinding, NativeCheckpointHarness, NativeCheckpointStore, PrefixBoundary,
    TransmittedRepresentation,
};

/// Доверенный контекст запуска для недостающих фактов публикации. Строит его
/// только владелец запуска (тестовый стенд здесь); клиент или конфиг сюда
/// строкой не подставляется: поля типизированы, каталог обязан быть уже
/// существующим приватным каталогом вызывающего (проверяет само хранилище).
#[derive(Clone)]
pub(super) struct LateForkContext {
    pub(super) machine_id: Uuid,
    /// Исполнение, создавшее родную сессию. Для Pi свежее создание означает
    /// «это же исполнение»; для OpenCode это факт из записи запуска.
    pub(super) creator_execution_id: Uuid,
    /// Приватный каталог манифестов: вне проектных деревьев, 0700, текущий uid.
    pub(super) checkpoint_dir: PathBuf,
    /// Предел срока публикации: вышедший срок — отсутствие точки, не задержка
    /// финала. Нулевой срок — уже истёкший дедлайн.
    pub(super) publish_timeout: Duration,
}

/// Снимок именно переданного представления одного ввода: фиксируется в момент
/// передачи, когда текст ещё известен сопровождению целиком. Дальше исходный
/// текст из `Input` вынимается, и без снимка обычность ввода уже не доказать.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TransmittedFacts {
    pub(super) text_sha256: [u8; 32],
    pub(super) text_len: u64,
    pub(super) has_files: bool,
    pub(super) has_settings: bool,
    /// Текст изменён перед передачей (служебная приписка): представление уже
    /// не является исходным обычным текстом владельца. Влитый ввод снимка не
    /// получает вовсе: он помечает родительский ход испорченным.
    pub(super) transformed: bool,
}

impl TransmittedFacts {
    pub(super) fn capture(
        text: &str,
        has_files: bool,
        has_settings: bool,
        transformed: bool,
    ) -> Self {
        Self {
            text_sha256: Sha256::digest(text.as_bytes()).into(),
            text_len: text.len() as u64,
            has_files,
            has_settings,
            transformed,
        }
    }
}

/// Факты сопровождения о завершающемся ходе в момент `RunFinished`. Всё, что
/// адаптер о ходе сообщить не может, сверяется здесь с состоянием супервизора,
/// а не с кадрами CLI.
#[derive(Clone)]
pub(super) struct LateFinishFacts {
    pub(super) harness: String,
    pub(super) execution_id: Uuid,
    pub(super) generation: u64,
    pub(super) conversation_id: Uuid,
    pub(super) command_id: Uuid,
    /// Единственная попытка этого ввода, по которой есть снимок передачи.
    pub(super) attempt: Option<u32>,
    pub(super) transmitted: Option<TransmittedFacts>,
    /// Ход завершился успешно (не неудачей и не прерыванием).
    pub(super) completed: bool,
    /// Запуск приписан этому вводу извне, а не открыт им самим.
    pub(super) adopted: bool,
    /// Прерывание ещё не закрыто или ход прерывается сейчас.
    pub(super) interrupted: bool,
    /// Завершающийся ход — именно текущий активный ход супервизора: финал
    /// чужой или давно кончившейся команды доказательством не является.
    pub(super) active: bool,
    /// В ход уже вливали другой ввод: смешанный ход доказательством не является.
    pub(super) spoiled: bool,
    /// Приём обычным путём доказан именно этой передачей, ещё не закрытой
    /// концом хода; влитый и неподтверждённый приём сюда не попадают.
    pub(super) accepted: bool,
    /// Ввод числится вливаемым с недоказанным исходом.
    pub(super) steered_pending: bool,
    /// Приём уже назван неподтверждённым в журнале.
    pub(super) unconfirmed: bool,
    /// Родная сессия и процесс из собственного запуска CLI, а не из кадра.
    pub(super) native_session_id: String,
    pub(super) pid: u32,
    pub(super) start_ticks: u64,
}

/// Полная сверка доказательства с фактами хода. Возвращается только привязка
/// манифеста #250, готовая к долговечной публикации; любой промах — `None`.
/// Единицы сверяются строго: отпечаток переданного — байты обычного текста,
/// границы — нативные записи префикса, счётчики манифеста ими не подменяются.
pub(super) fn verified_binding(
    ctx: &LateForkContext,
    facts: &LateFinishFacts,
    evidence: &LateSettledEvidence,
) -> Option<CheckpointBinding> {
    let harness = match (facts.harness.as_str(), evidence.harness) {
        ("pi", NativeCheckpointHarness::Pi) => NativeCheckpointHarness::Pi,
        ("opencode", NativeCheckpointHarness::OpenCode) => NativeCheckpointHarness::OpenCode,
        _ => return None,
    };
    if !facts.completed
        || facts.adopted
        || facts.interrupted
        || !facts.active
        || facts.spoiled
        || !facts.accepted
        || facts.steered_pending
        || facts.unconfirmed
    {
        return None;
    }
    let transmitted = facts.transmitted?;
    if transmitted.has_files
        || transmitted.has_settings
        || transmitted.transformed
        || transmitted.text_len == 0
        || transmitted.text_sha256 != evidence.transmitted_sha256
    {
        return None;
    }
    if evidence.execution_id != facts.execution_id
        || evidence.generation != facts.generation
        || evidence.command_id != facts.command_id
        || Some(evidence.attempt) != facts.attempt
        || evidence.native_session_id.is_empty()
        || evidence.native_session_id != facts.native_session_id
        || evidence.pid == 0
        || evidence.start_ticks == 0
        || evidence.pid != facts.pid
        || evidence.start_ticks != facts.start_ticks
    {
        return None;
    }
    // Pi — только свежее создание: создатель тогда это же исполнение, а
    // доказательство продолжения или форка адаптер и сам не собирает.
    if harness == NativeCheckpointHarness::Pi
        && (!evidence.fresh || ctx.creator_execution_id != facts.execution_id)
    {
        return None;
    }
    let binding = CheckpointBinding {
        machine: ctx.machine_id,
        conversation: facts.conversation_id,
        harness,
        native_store_sha256: evidence.store_sha256,
        cwd_sha256: evidence.cwd_sha256,
        // Отпечаток именно wire-идентичности: у OpenCode это идентификатор
        // сессии, у Pi — строка закреплённого файла из привязки запуска (та
        // же, что в `Started`); UUID заголовка Pi сюда не входит.
        native_session_sha256: Sha256::digest(evidence.native_session_id.as_bytes()).into(),
        creator_execution: ctx.creator_execution_id,
        accepting_execution: facts.execution_id,
        generation: facts.generation,
        command: facts.command_id,
        dispatch_attempt: u64::from(evidence.attempt),
        transmitted: TransmittedRepresentation::PlainText {
            sha256: evidence.transmitted_sha256,
            byte_len: transmitted.text_len,
        },
        user_anchor_sha256: evidence.anchor_sha256,
        prefix_before: PrefixBoundary {
            sha256: evidence.before_sha256,
            count: evidence.before_count,
        },
        prefix_through: PrefixBoundary {
            sha256: evidence.through_sha256,
            count: evidence.through_count,
        },
    };
    // Правила манифеста (ненулевые отпечатки, счётчики, непустой текст) —
    // последний рубеж: негодная привязка не публикуется и точки не даёт.
    binding.token().ok()?;
    Some(binding)
}

/// Опубликовать манифест и собрать поле #107. Манифест обязан лежать на диске
/// долговечно до того, как токен станет виден вызывающему, — включая все
/// идемпотентные пути хранилища (#250): успех публикации сюда приходит уже
/// после fsync файла и каталога. Срок ограничивает ожидание: по истечении
/// точка не выдаётся (сама фоновая публикация может позже завершиться, но её
/// токен в журнал не попадёт — дублирования и второй выдачи не будет).
pub(super) async fn late_fork_cut(
    ctx: &LateForkContext,
    facts: &LateFinishFacts,
    evidence: LateSettledEvidence,
) -> Option<ResolvedForkCut> {
    let binding = verified_binding(ctx, facts, &evidence)?;
    if ctx.publish_timeout.is_zero() {
        return None;
    }
    let dir = ctx.checkpoint_dir.clone();
    let published = tokio::time::timeout(
        ctx.publish_timeout,
        tokio::task::spawn_blocking(move || NativeCheckpointStore::publish(&dir, &binding)),
    )
    .await;
    let manifest = match published {
        Ok(Ok(Ok(manifest))) => manifest,
        Ok(Ok(Err(error))) => {
            tracing::warn!(kind = "late_fork_cut_publish_failed", error = %error, "checkpoint manifest publication failed");
            return None;
        }
        Ok(Err(error)) => {
            tracing::warn!(kind = "late_fork_cut_publish_panicked", error = %error, "checkpoint manifest publication task failed");
            return None;
        }
        Err(_) => {
            tracing::warn!(
                kind = "late_fork_cut_publish_timeout",
                "checkpoint manifest publication timed out"
            );
            return None;
        }
    };
    Some(ResolvedForkCut {
        cut: Some(ForkCut {
            harness: facts.harness.clone(),
            execution_id: facts.execution_id.to_string(),
            native_session_id: evidence.native_session_id,
            cut: manifest.token().as_str().to_owned(),
        }),
        dispatch_attempt: evidence.attempt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn ctx() -> LateForkContext {
        LateForkContext {
            machine_id: id(1),
            creator_execution_id: id(4),
            checkpoint_dir: PathBuf::from("/srv/checkpoints-test"),
            publish_timeout: Duration::from_secs(5),
        }
    }

    fn transmitted() -> TransmittedFacts {
        TransmittedFacts {
            text_sha256: Sha256::digest(b"hello").into(),
            text_len: 5,
            has_files: false,
            has_settings: false,
            transformed: false,
        }
    }

    fn facts() -> LateFinishFacts {
        LateFinishFacts {
            harness: "pi".into(),
            execution_id: id(4),
            generation: 7,
            conversation_id: id(2),
            command_id: id(5),
            attempt: Some(3),
            transmitted: Some(transmitted()),
            completed: true,
            adopted: false,
            interrupted: false,
            active: true,
            spoiled: false,
            accepted: true,
            steered_pending: false,
            unconfirmed: false,
            native_session_id: "native-session".into(),
            pid: 4242,
            start_ticks: 777,
        }
    }

    fn evidence() -> LateSettledEvidence {
        LateSettledEvidence {
            harness: NativeCheckpointHarness::Pi,
            execution_id: id(4),
            generation: 7,
            command_id: id(5),
            attempt: 3,
            native_session_id: "native-session".into(),
            pid: 4242,
            start_ticks: 777,
            store_sha256: [1; 32],
            cwd_sha256: [2; 32],
            transmitted_sha256: Sha256::digest(b"hello").into(),
            anchor_sha256: [5; 32],
            before_sha256: [6; 32],
            before_count: 2,
            through_sha256: [7; 32],
            through_count: 5,
            fresh: true,
        }
    }

    fn trusted_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("checkpoints");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        (root, dir)
    }

    #[test]
    fn matching_facts_produce_the_bound_manifest_binding() {
        let binding = verified_binding(&ctx(), &facts(), &evidence()).expect("all facts match");
        assert_eq!(binding.machine, id(1));
        assert_eq!(binding.conversation, id(2));
        assert_eq!(binding.creator_execution, id(4));
        assert_eq!(binding.accepting_execution, id(4));
        assert_eq!(binding.generation, 7);
        assert_eq!(binding.command, id(5));
        assert_eq!(binding.dispatch_attempt, 3);
        let native_digest: [u8; 32] = Sha256::digest(b"native-session").into();
        assert_eq!(binding.native_session_sha256, native_digest);
        let TransmittedRepresentation::PlainText { sha256, byte_len } = binding.transmitted;
        let hello_digest: [u8; 32] = Sha256::digest(b"hello").into();
        assert_eq!(sha256, hello_digest);
        assert_eq!(byte_len, 5);
        assert_eq!(binding.prefix_before.count, 2);
        assert_eq!(binding.prefix_through.count, 5);
        assert!(binding.token().unwrap().as_str().starts_with("c2:"));
    }

    #[test]
    fn every_mismatched_fact_denies_the_cut() {
        let base_facts = facts();
        let mut cases: Vec<(&str, LateFinishFacts, LateSettledEvidence)> = Vec::new();
        let mut case =
            |label: &'static str,
             mutate: &dyn Fn(&mut LateFinishFacts, &mut LateSettledEvidence)| {
                let (mut f, mut e) = (base_facts.clone(), evidence());
                mutate(&mut f, &mut e);
                cases.push((label, f, e));
            };
        case("adopted", &|f, _| f.adopted = true);
        case("not the active turn", &|f, _| f.active = false);
        case("spoiled by a steer", &|f, _| f.spoiled = true);
        case("interrupted", &|f, _| f.interrupted = true);
        case("not completed", &|f, _| f.completed = false);
        case("not accepted", &|f, _| f.accepted = false);
        case("steer pending", &|f, _| f.steered_pending = true);
        case("unconfirmed", &|f, _| f.unconfirmed = true);
        case("no attempt snapshot", &|f, _| f.attempt = None);
        case("attempt drift", &|f, _| f.attempt = Some(4));
        case("no transmitted snapshot", &|f, _| f.transmitted = None);
        case("foreign native session", &|f, _| {
            f.native_session_id = "other-session".into();
        });
        case("empty native session", &|f, e| {
            f.native_session_id.clear();
            e.native_session_id.clear();
        });
        case("process drift", &|f, _| f.pid = 4243);
        case("process ticks drift", &|f, _| f.start_ticks = 778);
        case("generation drift", &|f, _| f.generation = 8);
        case("execution drift", &|f, _| f.execution_id = id(9));
        case("command drift", &|f, _| f.command_id = id(9));
        case("files attached", &|f, _| {
            f.transmitted.as_mut().unwrap().has_files = true
        });
        case("settings change", &|f, _| {
            f.transmitted.as_mut().unwrap().has_settings = true;
        });
        case("transformed text", &|f, _| {
            f.transmitted.as_mut().unwrap().transformed = true;
        });
        case("text digest drift", &|f, _| {
            f.transmitted.as_mut().unwrap().text_sha256 = Sha256::digest(b"other").into();
        });
        case("empty text", &|f, _| {
            let t = f.transmitted.as_mut().unwrap();
            t.text_len = 0;
            t.text_sha256 = Sha256::digest(b"").into();
        });
        case("evidence text differs", &|_, e| {
            e.transmitted_sha256 = Sha256::digest(b"other").into();
        });
        case("evidence attempt is late", &|_, e| e.attempt = 4);
        case("not fresh pi", &|_, e| e.fresh = false);
        case("harness drift", &|f, _| f.harness = "opencode".into());
        case("through not beyond before", &|_, e| e.through_count = 3);
        for (label, f, e) in cases {
            assert!(
                verified_binding(&ctx(), &f, &e).is_none(),
                "{label} must deny the cut"
            );
        }
        // Создатель не это исполнение: свежее создание Pi этим не доказывается.
        let mut foreign = ctx();
        foreign.creator_execution_id = id(9);
        assert!(verified_binding(&foreign, &facts(), &evidence()).is_none());
        let mut no_machine = ctx();
        no_machine.machine_id = Uuid::nil();
        assert!(verified_binding(&no_machine, &facts(), &evidence()).is_none());
    }

    #[tokio::test]
    async fn durable_manifest_precedes_the_exposed_cut_and_reopens() {
        let (_root, dir) = trusted_dir();
        let mut context = ctx();
        context.checkpoint_dir = dir.clone();
        let binding = verified_binding(&context, &facts(), &evidence()).unwrap();
        let cut = late_fork_cut(&context, &facts(), evidence())
            .await
            .expect("publication succeeds");
        let inner = cut.cut.expect("cut present");
        assert_eq!(inner.harness, "pi");
        assert_eq!(inner.execution_id, id(4).to_string());
        assert_eq!(inner.native_session_id, "native-session");
        assert_eq!(cut.dispatch_attempt, 3);
        assert_eq!(inner.cut, binding.token().unwrap().as_str());
        // Токен уже durable: переоткрытие по той же привязке проходит.
        let reopened = NativeCheckpointStore::open(&dir, &binding).unwrap();
        assert_eq!(reopened.binding(), &binding);
        // Повторная публикация той же привязки идемпотентна: тот же токен.
        let again = late_fork_cut(&context, &facts(), evidence())
            .await
            .expect("idempotent republication");
        assert_eq!(again.cut.unwrap().cut, inner.cut);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn publication_failure_and_expired_deadline_yield_no_cut() {
        let (_root, dir) = trusted_dir();
        // Каталог с чужим режимом: хранилище отказывает — точки нет, файла нет.
        let loose_root = tempfile::tempdir().unwrap();
        let loose = loose_root.path().join("checkpoints");
        std::fs::create_dir(&loose).unwrap();
        let mut context = ctx();
        context.checkpoint_dir = loose.clone();
        assert!(
            late_fork_cut(&context, &facts(), evidence())
                .await
                .is_none()
        );
        assert_eq!(std::fs::read_dir(&loose).unwrap().count(), 0);
        // Истёкший срок: публикация даже не начинается.
        let mut expired = ctx();
        expired.checkpoint_dir = dir.clone();
        expired.publish_timeout = Duration::ZERO;
        assert!(
            late_fork_cut(&expired, &facts(), evidence())
                .await
                .is_none()
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn opencode_resumed_session_is_not_fresh_bound_but_still_verifiable() {
        let mut f = facts();
        f.harness = "opencode".into();
        let mut e = evidence();
        e.harness = NativeCheckpointHarness::OpenCode;
        e.fresh = false;
        let mut context = ctx();
        context.creator_execution_id = id(3);
        let binding = verified_binding(&context, &f, &e).expect("opencode settled prefix binds");
        assert_eq!(binding.creator_execution, id(3));
        assert_eq!(binding.harness, NativeCheckpointHarness::OpenCode);
    }
}
