//! Согласие владельца на подсказки следующего сообщения для Pi, Codex и OpenCode.
//!
//! Старая настройка Claude Code (`prompt_suggestions`) остаётся отдельной: она включена по
//! умолчанию и никакого нового CLI не разрешает. Здесь хранится только явное согласие по
//! харнессу из закрытого списка; строки нет — выключено с ревизией 0.
//!
//! Чтение и изменение идут на соединении вызывающего: изменение — короткая CAS-транзакция по
//! ожидаемой ревизии. Выключение строку не удаляет и ревизию не сбрасывает, поэтому пара
//! «включено + ревизия» однозначна и после выкл → вкл. Отдельного запроса к модели согласие
//! не разрешает: сборка запуска читает ревизию, а выдача ещё раз сверяет её перед отправкой;
//! подтверждает установку только воркер, отдельным полем блока.

use std::str::FromStr;

use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::events::{self, NewEvent, Scope};

/// Единственная версия предупреждения о подсказке в основном ответе, которую принимает хаб.
///
/// Версия 2 заменила версию 1: старая описывала отдельный запрос к модели, а не обычные
/// токены текущего хода, поэтому её согласие не переносится и требует явного повторения.
pub const SUPPORTED_NOTICE_VERSION: i32 = 2;

/// CLI, для которых согласие можно включить. Claude Code сюда не входит.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Pi,
    Codex,
    Opencode,
}

impl Harness {
    pub const ALL: [Harness; 3] = [Harness::Pi, Harness::Codex, Harness::Opencode];

    /// Строгое имя для базы и внешнего разбора: только эти три значения.
    pub fn as_str(self) -> &'static str {
        match self {
            Harness::Pi => "pi",
            Harness::Codex => "codex",
            Harness::Opencode => "opencode",
        }
    }
}

/// Внешнее имя харнесса вне закрытого списка, включая Claude и любые псевдонимы.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown_harness")]
pub struct UnknownHarness;

impl FromStr for Harness {
    type Err = UnknownHarness;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pi" => Ok(Harness::Pi),
            "codex" => Ok(Harness::Codex),
            "opencode" => Ok(Harness::Opencode),
            _ => Err(UnknownHarness),
        }
    }
}

/// Состояние согласия: отсутствие строки — `enabled = false`, `revision = 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Consent {
    pub enabled: bool,
    pub revision: i64,
    /// Подтверждённая версия предупреждения; `None`, пока владелец не включал подсказки.
    pub notice_version: Option<i32>,
}

impl Consent {
    pub const DISABLED: Consent = Consent {
        enabled: false,
        revision: 0,
        notice_version: None,
    };
}

/// Запрос владельца: включить или выключить согласие под ожидаемой ревизией.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PutConsent {
    pub enabled: bool,
    /// Ревизия, которую видел владелец; 0 — строки ещё нет.
    pub expected_revision: i64,
    /// Подтверждение предупреждения: обязательно при включении, при выключении не нужно.
    pub notice_version: Option<i32>,
}

/// Отказ изменения. Тексты без данных: ни ревизий, ни значений владельца.
#[derive(Debug, thiserror::Error)]
pub enum ConsentError {
    /// Ожидаемая ревизия не совпала с сохранённой: записывать нечего.
    #[error("stale_revision")]
    Stale,
    /// Отрицательной ожидаемой ревизии не бывает, даже когда значение не меняется.
    #[error("invalid_expected_revision")]
    InvalidExpectedRevision,
    /// Включение без подтверждения действующего предупреждения.
    #[error("notice_required")]
    NoticeRequired,
    /// Подтверждена неизвестная версия предупреждения.
    #[error("unknown_notice_version")]
    UnknownNoticeVersion,
    /// Ревизия достигла предела bigint: следующая запись не должна её переполнить.
    #[error("revision_overflow")]
    RevisionOverflow,
    #[error("db_error")]
    Db(#[from] sqlx::Error),
}

/// Текущее согласие; строки нет — [`Consent::DISABLED`].
pub async fn read(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: Harness,
) -> Result<Consent, sqlx::Error> {
    let row: Option<(bool, i64, Option<i32>)> = sqlx::query_as(
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2",
    )
    .bind(owner_id)
    .bind(harness.as_str())
    .fetch_optional(conn)
    .await?;
    Ok(
        row.map_or(Consent::DISABLED, |(enabled, revision, notice_version)| {
            Consent {
                enabled,
                revision,
                notice_version,
            }
        }),
    )
}

/// Ревизия согласия для нового запуска обычной сессии владельца: `None` у делегата,
/// чужого харнесса, выключенного согласия и принятой не той версии предупреждения.
///
/// Согласие действует со следующего исполнения, поэтому ревизия читается при сборке
/// запуска и ещё раз перед отправкой; сама по себе она не доказывает установку.
pub async fn start_revision(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: &str,
    delegated: bool,
) -> Result<Option<i64>, sqlx::Error> {
    if delegated {
        return Ok(None);
    }
    let Ok(harness) = harness.parse::<Harness>() else {
        return Ok(None);
    };
    let consent = read(conn, owner_id, harness).await?;
    Ok((consent.enabled
        && consent.revision > 0
        && consent.notice_version == Some(SUPPORTED_NOTICE_VERSION))
    .then_some(consent.revision))
}

/// Действует ли ещё ровно это разрешение для ожидающего запуска разговора.
///
/// Проверяются и вид разговора, и текущая строка согласия: согласие, выключенное и снова
/// включённое, получает новую ревизию и старую не оживляет. Защищённая копия, боковой
/// чат, делегат и осиротевший потомок разрешения не получают.
pub async fn revision_still_allowed(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    revision: i64,
) -> Result<bool, sqlx::Error> {
    let row: Option<(Uuid, String, bool, bool, bool)> = sqlx::query_as(
        "select c.owner_id, c.harness, c.side_of is not null,
                c.parent_conversation_id is not null or c.spawn_depth > 0,
                exists(select 1 from guarded_copy_bindings g
                        where g.child_conversation_id = c.id)
           from conversations c where c.id = $1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, harness, side, delegated, guarded)) = row else {
        return Ok(false);
    };
    if side || delegated || guarded || revision <= 0 {
        return Ok(false);
    }
    let Ok(harness) = harness.parse::<Harness>() else {
        return Ok(false);
    };
    let consent = read(conn, owner_id, harness).await?;
    Ok(consent.enabled
        && consent.revision == revision
        && consent.notice_version == Some(SUPPORTED_NOTICE_VERSION))
}

/// Изменение согласия под ожидаемой ревизией в транзакции вызывающего.
///
/// Строка берётся под `for update`, поэтому одновременные записи с одной ревизией
/// выстраиваются в очередь: запись проходит ровно у одного, остальные получают
/// [`ConsentError::Stale`]. Включение требует подтверждения действующего предупреждения;
/// выключение строку не удаляет, прежнюю подтверждённую версию сохраняет, а новую не
/// записывает. Каждое успешное изменение, даже с тем же значением, увеличивает ревизию —
/// будущая выдача разрешения сравнивает именно её и не может опереться на устаревшее
/// согласие.
pub async fn put_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: Harness,
    put: PutConsent,
) -> Result<Consent, ConsentError> {
    if put.expected_revision < 0 {
        return Err(ConsentError::InvalidExpectedRevision);
    }
    // Выключение подтверждение не записывает: `None` и в `coalesce` ниже сохраняет
    // прежнюю версию, если она была, а у никогда не включённой строки её не появляется.
    let acknowledged = match (put.enabled, put.notice_version) {
        (true, None) => return Err(ConsentError::NoticeRequired),
        (true, Some(version)) | (false, Some(version)) if version != SUPPORTED_NOTICE_VERSION => {
            return Err(ConsentError::UnknownNoticeVersion);
        }
        (true, Some(_)) => Some(SUPPORTED_NOTICE_VERSION),
        (false, _) => None,
    };
    let revision: Option<i64> = sqlx::query_scalar(
        "select revision from suggestion_consent
          where owner_id = $1 and harness = $2 for update",
    )
    .bind(owner_id)
    .bind(harness.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(revision) = revision else {
        if put.expected_revision != 0 {
            return Err(ConsentError::Stale);
        }
        let row: Option<(bool, i64, Option<i32>)> = sqlx::query_as(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, $2, $3, 1, $4)
             on conflict (owner_id, harness) do nothing
             returning enabled, revision, notice_version",
        )
        .bind(owner_id)
        .bind(harness.as_str())
        .bind(put.enabled)
        .bind(acknowledged)
        .fetch_optional(&mut *conn)
        .await?;
        // Проигравший одновременную вставку не трогает чужую строку.
        return row
            .map(|(enabled, revision, notice_version)| Consent {
                enabled,
                revision,
                notice_version,
            })
            .ok_or(ConsentError::Stale);
    };
    if revision != put.expected_revision {
        return Err(ConsentError::Stale);
    }
    if revision == i64::MAX {
        return Err(ConsentError::RevisionOverflow);
    }
    let row: Option<(bool, i64, Option<i32>)> = sqlx::query_as(
        "update suggestion_consent
            set enabled = $3,
                notice_version = coalesce($4, notice_version),
                revision = revision + 1,
                updated_at = clock_timestamp()
          where owner_id = $1 and harness = $2 and revision = $5
          returning enabled, revision, notice_version",
    )
    .bind(owner_id)
    .bind(harness.as_str())
    .bind(put.enabled)
    .bind(acknowledged)
    .bind(put.expected_revision)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|(enabled, revision, notice_version)| Consent {
        enabled,
        revision,
        notice_version,
    })
    .ok_or(ConsentError::Stale)
}

/// Смена согласия видна всем устройствам сразу: другого канала для отзыва активной
/// подсказки нет. Текста в событии нет, только харнесс, признак и ревизия.
pub async fn publish_changed_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: Harness,
    consent: Consent,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversations { owner_id },
            kind: "suggestion_consent_changed",
            conversation_id: None,
            execution_id: None,
            payload: json!({
                "harness": harness.as_str(),
                "enabled": consent.enabled,
                "revision": consent.revision,
            }),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlx::PgPool;
    use tokio::sync::Barrier;

    use super::*;

    async fn owner(pool: &PgPool) -> Uuid {
        let owner_id = Uuid::now_v7();
        sqlx::query("insert into owners (id) values ($1)")
            .bind(owner_id)
            .execute(pool)
            .await
            .unwrap();
        owner_id
    }

    async fn put(
        pool: &PgPool,
        owner_id: Uuid,
        harness: Harness,
        put: PutConsent,
    ) -> Result<Consent, ConsentError> {
        crate::db::in_tx(pool, move |conn| {
            Box::pin(put_in_tx(conn, owner_id, harness, put))
        })
        .await
    }

    fn enable() -> PutConsent {
        PutConsent {
            enabled: true,
            expected_revision: 0,
            notice_version: Some(SUPPORTED_NOTICE_VERSION),
        }
    }

    /// Две транзакции встречаются на барьере и пишут с одной ожидаемой ревизией.
    async fn racing_puts(
        pool: &PgPool,
        owner_id: Uuid,
        harness: Harness,
        expected_revision: i64,
    ) -> Vec<Result<Consent, ConsentError>> {
        let barrier = Arc::new(Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                let mut tx = crate::db::begin(&pool).await.unwrap();
                barrier.wait().await;
                let put = PutConsent {
                    enabled: true,
                    expected_revision,
                    notice_version: Some(SUPPORTED_NOTICE_VERSION),
                };
                match put_in_tx(&mut tx, owner_id, harness, put).await {
                    Ok(consent) => {
                        tx.commit().await.unwrap();
                        Ok(consent)
                    }
                    Err(error) => {
                        tx.rollback().await.unwrap();
                        Err(error)
                    }
                }
            }));
        }
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.unwrap());
        }
        results
    }

    #[tokio::test]
    async fn absent_read_is_disabled_at_revision_zero() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        for harness in Harness::ALL {
            assert_eq!(
                read(&mut conn, owner_id, harness).await.unwrap(),
                Consent::DISABLED,
                "a missing row means disabled at revision 0 for {}",
                harness.as_str()
            );
        }
    }

    #[tokio::test]
    async fn first_disable_persists_disabled_revision_one() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let consent = put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 0,
                notice_version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            consent,
            Consent {
                enabled: false,
                revision: 1,
                notice_version: None,
            }
        );
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            read(&mut conn, owner_id, Harness::Pi).await.unwrap(),
            consent
        );
    }

    #[tokio::test]
    async fn enable_needs_current_notice_and_rejects_unknown_version() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Codex,
                PutConsent {
                    enabled: true,
                    expected_revision: 0,
                    notice_version: None,
                },
            )
            .await,
            Err(ConsentError::NoticeRequired)
        ));
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Codex,
                PutConsent {
                    enabled: true,
                    expected_revision: 0,
                    notice_version: Some(SUPPORTED_NOTICE_VERSION + 1),
                },
            )
            .await,
            Err(ConsentError::UnknownNoticeVersion)
        ));
        let enabled = put(&pool, owner_id, Harness::Codex, enable())
            .await
            .unwrap();
        assert_eq!(
            enabled,
            Consent {
                enabled: true,
                revision: 1,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
        // Выключение без нового подтверждения: строка и версия предупреждения остаются.
        let disabled = put(
            &pool,
            owner_id,
            Harness::Codex,
            PutConsent {
                enabled: false,
                expected_revision: 1,
                notice_version: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            disabled,
            Consent {
                enabled: false,
                revision: 2,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
        // Повторное включение снова требует подтверждения.
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Codex,
                PutConsent {
                    enabled: true,
                    expected_revision: 2,
                    notice_version: None,
                },
            )
            .await,
            Err(ConsentError::NoticeRequired)
        ));
        assert_eq!(
            put(
                &pool,
                owner_id,
                Harness::Codex,
                PutConsent {
                    enabled: true,
                    expected_revision: 2,
                    notice_version: Some(SUPPORTED_NOTICE_VERSION),
                },
            )
            .await
            .unwrap(),
            Consent {
                enabled: true,
                revision: 3,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
    }

    #[tokio::test]
    async fn revision_grows_on_every_put_and_disable_keeps_row() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let mut revision = 0;
        for (enabled, notice_version) in [
            (true, Some(SUPPORTED_NOTICE_VERSION)),
            (true, Some(SUPPORTED_NOTICE_VERSION)),
            (false, None),
            (true, Some(SUPPORTED_NOTICE_VERSION)),
        ] {
            revision += 1;
            let consent = put(
                &pool,
                owner_id,
                Harness::Opencode,
                PutConsent {
                    enabled,
                    expected_revision: revision - 1,
                    notice_version,
                },
            )
            .await
            .unwrap();
            assert_eq!(consent.revision, revision);
            assert_eq!(consent.enabled, enabled);
            assert_eq!(
                consent.notice_version,
                Some(SUPPORTED_NOTICE_VERSION),
                "the acknowledged notice version survives disable"
            );
        }
        let rows: i64 =
            sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
                .bind(owner_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 1, "disable must not delete the consent row");
    }

    #[tokio::test]
    async fn stale_expected_revision_writes_nothing() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        put(&pool, owner_id, Harness::Pi, enable()).await.unwrap();
        for expected_revision in [0, 5] {
            assert!(matches!(
                put(
                    &pool,
                    owner_id,
                    Harness::Pi,
                    PutConsent {
                        enabled: false,
                        expected_revision,
                        notice_version: None,
                    },
                )
                .await,
                Err(ConsentError::Stale)
            ));
        }
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            read(&mut conn, owner_id, Harness::Pi).await.unwrap(),
            Consent {
                enabled: true,
                revision: 1,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
    }

    #[tokio::test]
    async fn negative_expected_revision_is_invalid_even_for_noop() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 0,
                notice_version: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Pi,
                PutConsent {
                    enabled: false,
                    expected_revision: -1,
                    notice_version: None,
                },
            )
            .await,
            Err(ConsentError::InvalidExpectedRevision)
        ));
        let other = owner(&pool).await;
        assert!(matches!(
            put(
                &pool,
                other,
                Harness::Pi,
                PutConsent {
                    enabled: true,
                    expected_revision: -1,
                    notice_version: Some(SUPPORTED_NOTICE_VERSION),
                },
            )
            .await,
            Err(ConsentError::InvalidExpectedRevision)
        ));
    }

    #[tokio::test]
    async fn concurrent_first_puts_have_one_winner() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let results = racing_puts(&pool, owner_id, Harness::Codex, 0).await;
        let winners = results.iter().filter(|result| result.is_ok()).count();
        let stale = results
            .iter()
            .filter(|result| matches!(result, Err(ConsentError::Stale)))
            .count();
        assert_eq!(
            (winners, stale),
            (1, 1),
            "a simultaneous first insert has exactly one winner: {results:?}"
        );
        let rows: i64 =
            sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
                .bind(owner_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn racing_puts_on_existing_row_have_one_winner() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        put(&pool, owner_id, Harness::Opencode, enable())
            .await
            .unwrap();
        let results = racing_puts(&pool, owner_id, Harness::Opencode, 1).await;
        let winners = results.iter().filter(|result| result.is_ok()).count();
        let stale = results
            .iter()
            .filter(|result| matches!(result, Err(ConsentError::Stale)))
            .count();
        assert_eq!(
            (winners, stale),
            (1, 1),
            "two writers with the same expected revision: one stale: {results:?}"
        );
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            read(&mut conn, owner_id, Harness::Opencode)
                .await
                .unwrap()
                .revision,
            2
        );
    }

    #[tokio::test]
    async fn revision_overflow_does_not_wrap() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'pi', true, $2, $3)",
        )
        .bind(owner_id)
        .bind(i64::MAX)
        .bind(SUPPORTED_NOTICE_VERSION)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Pi,
                PutConsent {
                    enabled: false,
                    expected_revision: i64::MAX,
                    notice_version: None,
                },
            )
            .await,
            Err(ConsentError::RevisionOverflow)
        ));
        let revision: i64 =
            sqlx::query_scalar("select revision from suggestion_consent where owner_id = $1")
                .bind(owner_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(revision, i64::MAX, "overflow must not wrap the revision");
    }

    #[tokio::test]
    async fn harnesses_and_owners_are_isolated() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let other = owner(&pool).await;
        put(&pool, owner_id, Harness::Pi, enable()).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        for harness in [Harness::Codex, Harness::Opencode] {
            assert_eq!(
                read(&mut conn, owner_id, harness).await.unwrap(),
                Consent::DISABLED
            );
        }
        for harness in Harness::ALL {
            assert_eq!(
                read(&mut conn, other, harness).await.unwrap(),
                Consent::DISABLED
            );
        }
    }

    /// Проверка ограничения: именно SQLSTATE 23514, а не любая ошибка базы.
    fn check_violation(error: &sqlx::Error) -> bool {
        matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23514"))
    }

    #[tokio::test]
    async fn direct_insert_enabled_without_notice_is_rejected() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        let error = sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'pi', true, 1, null)",
        )
        .bind(owner_id)
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(
            check_violation(&error),
            "enabled with a NULL notice must violate a check: {error:?}"
        );
        let rows: i64 =
            sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
                .bind(owner_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "the rejected insert must leave no row");
    }

    #[tokio::test]
    async fn direct_update_to_enabled_without_notice_is_rejected() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'pi', false, 1, null)",
        )
        .bind(owner_id)
        .execute(&pool)
        .await
        .unwrap();
        let error = sqlx::query(
            "update suggestion_consent set enabled = true
              where owner_id = $1 and harness = 'pi'",
        )
        .bind(owner_id)
        .execute(&pool)
        .await
        .unwrap_err();
        assert!(
            check_violation(&error),
            "enabling without a notice must violate a check: {error:?}"
        );
        let row: (bool, i64, Option<i32>) = sqlx::query_as(
            "select enabled, revision, notice_version from suggestion_consent
              where owner_id = $1 and harness = 'pi'",
        )
        .bind(owner_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (false, 1, None), "the rejected update must not stick");
    }

    #[tokio::test]
    async fn direct_disabled_null_and_enabled_notice_inserts_are_allowed() {
        let pool = crate::testkit::db().await;
        let disabled_owner = owner(&pool).await;
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'codex', false, 1, null)",
        )
        .bind(disabled_owner)
        .execute(&pool)
        .await
        .unwrap();
        let enabled_owner = owner(&pool).await;
        sqlx::query(
            "insert into suggestion_consent
                 (owner_id, harness, enabled, revision, notice_version)
             values ($1, 'opencode', true, 1, $2)",
        )
        .bind(enabled_owner)
        .bind(SUPPORTED_NOTICE_VERSION)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            read(
                &mut pool.acquire().await.unwrap(),
                disabled_owner,
                Harness::Codex
            )
            .await
            .unwrap(),
            Consent {
                enabled: false,
                revision: 1,
                notice_version: None,
            }
        );
        assert_eq!(
            read(
                &mut pool.acquire().await.unwrap(),
                enabled_owner,
                Harness::Opencode
            )
            .await
            .unwrap(),
            Consent {
                enabled: true,
                revision: 1,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
    }

    #[tokio::test]
    async fn disabling_never_enabled_row_does_not_manufacture_acknowledgement() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        // Неизвестная версия отклоняется и при выключении, строка не появляется.
        assert!(matches!(
            put(
                &pool,
                owner_id,
                Harness::Pi,
                PutConsent {
                    enabled: false,
                    expected_revision: 0,
                    notice_version: Some(SUPPORTED_NOTICE_VERSION + 1),
                },
            )
            .await,
            Err(ConsentError::UnknownNoticeVersion)
        ));
        let disabled = put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 0,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            disabled,
            Consent {
                enabled: false,
                revision: 1,
                notice_version: None,
            },
            "a disable must not record an acknowledgement"
        );
        let again = put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 1,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            again,
            Consent {
                enabled: false,
                revision: 2,
                notice_version: None,
            }
        );
        let enabled = put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: true,
                expected_revision: 2,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            enabled,
            Consent {
                enabled: true,
                revision: 3,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
        // Подтверждение, полученное при включении, выключение сохраняет.
        let disabled = put(
            &pool,
            owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 3,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            disabled,
            Consent {
                enabled: false,
                revision: 4,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            }
        );
    }

    #[tokio::test]
    async fn a_pending_start_needs_the_exactly_current_consent_and_an_ordinary_room() {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        sqlx::query("update conversations set harness='pi' where id=$1")
            .bind(seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        put(
            &pool,
            seed.owner_id,
            Harness::Pi,
            PutConsent {
                enabled: true,
                expected_revision: 0,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(
            start_revision(&mut conn, seed.owner_id, "pi", false)
                .await
                .unwrap(),
            Some(1)
        );
        // Чужой харнесс и делегат разрешения не получают даже при включённой строке.
        assert_eq!(
            start_revision(&mut conn, seed.owner_id, "claude_code", false)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            start_revision(&mut conn, seed.owner_id, "pi", true)
                .await
                .unwrap(),
            None
        );
        assert!(
            revision_still_allowed(&mut conn, seed.conversation_id, 1)
                .await
                .unwrap()
        );
        drop(conn);

        // Выключение и повторное включение: старая ревизия не оживает.
        put(
            &pool,
            seed.owner_id,
            Harness::Pi,
            PutConsent {
                enabled: false,
                expected_revision: 1,
                notice_version: None,
            },
        )
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert!(
            !revision_still_allowed(&mut conn, seed.conversation_id, 1)
                .await
                .unwrap()
        );
        drop(conn);
        put(
            &pool,
            seed.owner_id,
            Harness::Pi,
            PutConsent {
                enabled: true,
                expected_revision: 2,
                notice_version: Some(SUPPORTED_NOTICE_VERSION),
            },
        )
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert!(
            !revision_still_allowed(&mut conn, seed.conversation_id, 1)
                .await
                .unwrap(),
            "an old revision stays stale after re-enable"
        );
        assert!(
            revision_still_allowed(&mut conn, seed.conversation_id, 3)
                .await
                .unwrap()
        );
    }

    #[test]
    fn strict_external_parse_accepts_only_the_allowlist() {
        for (value, harness) in [
            ("pi", Harness::Pi),
            ("codex", Harness::Codex),
            ("opencode", Harness::Opencode),
        ] {
            assert_eq!(value.parse::<Harness>().unwrap(), harness);
            assert_eq!(harness.as_str(), value);
        }
        for value in [
            "claude_code",
            "claude",
            "Claude Code",
            "PI",
            "codex ",
            "",
            "pi-codex",
        ] {
            assert_eq!(
                value.parse::<Harness>(),
                Err(UnknownHarness),
                "{value:?} is not an allowlisted harness"
            );
        }
    }

    #[tokio::test]
    async fn legacy_claude_setting_stays_separate() {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        assert!(
            crate::prompt_suggestions::settings(&mut conn, seed.owner_id)
                .await
                .unwrap()
                .enabled,
            "the legacy Claude flag still defaults to enabled"
        );
        crate::db::in_tx(&pool, move |conn| {
            Box::pin(crate::prompt_suggestions::replace_settings_in_tx(
                conn,
                seed.owner_id,
                crate::prompt_suggestions::PromptSuggestionSettings { enabled: false },
                Uuid::now_v7(),
            ))
        })
        .await
        .unwrap();
        assert!(
            !crate::prompt_suggestions::enabled_for_start(
                &mut conn,
                seed.owner_id,
                "claude_code",
                false
            )
            .await
            .unwrap()
        );
        crate::db::in_tx(&pool, move |conn| {
            Box::pin(crate::prompt_suggestions::replace_settings_in_tx(
                conn,
                seed.owner_id,
                crate::prompt_suggestions::PromptSuggestionSettings { enabled: true },
                Uuid::now_v7(),
            ))
        })
        .await
        .unwrap();
        for harness in Harness::ALL {
            assert!(
                !crate::prompt_suggestions::enabled_for_start(
                    &mut conn,
                    seed.owner_id,
                    harness.as_str(),
                    false
                )
                .await
                .unwrap(),
                "the legacy flag must not authorize {}",
                harness.as_str()
            );
            assert_eq!(
                read(&mut conn, seed.owner_id, harness).await.unwrap(),
                Consent::DISABLED
            );
        }
        let rows: i64 =
            sqlx::query_scalar("select count(*) from suggestion_consent where owner_id = $1")
                .bind(seed.owner_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0, "the legacy setting must not create consent rows");
    }
}
