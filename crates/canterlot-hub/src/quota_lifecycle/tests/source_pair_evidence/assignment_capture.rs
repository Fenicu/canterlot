use super::*;
use quota_turns::{TurnAssignmentError, TurnRegistrationOutcome};

impl Fixture {
    async fn assignment_command(
        &self,
        endpoint: &Endpoint,
        billing: TurnBilling,
        named: bool,
    ) -> ValueResult<TurnRegistration> {
        let source = endpoint.source;
        let (conversation_id, turn_id) =
            seed_command(&self.pool, self.owner, source.machine_id, "opencode").await;
        if named {
            sqlx::query("update commands set kind='go_input' where id=$1")
                .bind(turn_id)
                .execute(&self.pool)
                .await?;
            sqlx::query(
                "insert into go_chat_bindings
                   (conversation_id,owner_id,machine_id,harness,account,profile_id,
                    current_binding_revision,last_account_revision,last_catalog_generation)
                 select $1,$2,s.machine_id,'opencode',s.account,s.profile_id,
                        s.binding_revision,s.account_revision,1
                   from go_profile_sources s where s.machine_id=$3 and s.account=$4",
            )
            .bind(conversation_id)
            .bind(self.owner)
            .bind(source.machine_id)
            .bind(endpoint.account)
            .execute(&self.pool)
            .await?;
            sqlx::query(
                "insert into go_command_bindings
                   (command_id,conversation_id,machine_id,harness,account,profile_id,
                    binding_revision,account_revision,catalog_generation,model,pricing,kind,created_at)
                 select $1,h.conversation_id,h.machine_id,h.harness,h.account,h.profile_id,
                        h.current_binding_revision,h.last_account_revision,1,
                        'opencode-go/deepseek-v4.1-flash',$3,'go_input',q.activation_established_at
                   from go_chat_bindings h join quota_pair_lifecycle q
                     on q.owner_id=h.owner_id and q.provider='opencode' and q.account=h.account
                  where h.conversation_id=$2",
            )
            .bind(turn_id)
            .bind(conversation_id)
            .bind(match billing {
                TurnBilling::Paid => "paid",
                TurnBilling::Free => "free",
            })
            .execute(&self.pool)
            .await?;
        }
        Ok(TurnRegistration {
            turn_id,
            owner_id: self.owner,
            conversation_id,
            harness: "opencode".into(),
            pair: QuotaPair::new(GO_SUBSCRIPTION, endpoint.account)?,
            billing,
        })
    }

    async fn register(
        &self,
        turn: &TurnRegistration,
        commit: bool,
    ) -> Result<TurnRegistrationOutcome, TurnAssignmentError> {
        let mut tx = crate::db::begin(&self.pool).await?;
        sqlx::query("set transaction isolation level read committed")
            .execute(&mut *tx)
            .await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let result = quota_turns::register_turn_assignment_in_tx(&mut tx, turn, at(11)).await?;
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(result)
    }

    async fn saved(&self, turn: &TurnRegistration) -> ValueResult<Option<SavedEvidence>> {
        // Запрос работает и на схеме до 0227, где оба поля отсутствуют.
        Ok(sqlx::query_as(
            "select completion_profile_id,
                    (to_jsonb(a)->>'confirmed_source_pin_id')::bigint,
                    (to_jsonb(a)->>'through_pin_id')::bigint
               from quota_turn_assignments a where owner_id=$1 and turn_id=$2",
        )
        .bind(turn.owner_id)
        .bind(turn.turn_id)
        .fetch_optional(&self.pool)
        .await?)
    }
}

type SavedEvidence = (Option<Uuid>, Option<i64>, Option<i64>);

async fn ordering(pool: PgPool, confirmation_first: bool) -> TestResult {
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    for endpoint in [&a, &b] {
        fixture.prepare(endpoint).await?;
    }
    fixture.confirm(&a, false, true).await?;
    let a_pin = fixture
        .capture(&a)
        .await?
        .expect("A has a confirmed v1 pin");
    assert_eq!(a_pin.source.pin_id, a_pin.through_pin_id);

    fixture.confirm(&b, false, confirmation_first).await?;
    if confirmation_first {
        assert!(fixture.capture(&b).await?.is_some());
    } else {
        assert_eq!(
            fixture.pins().await?,
            [(a_pin.source.pin_id, a.account.into())]
        );
        assert_eq!(fixture.named().await?, [a.account.to_owned()]);
    }
    let (other_owner, _) = seed_machine(&fixture.pool, "opencode", "owner").await;
    let other = Fixture {
        pool: fixture.pool.clone(),
        owner: other_owner,
        restore: fixture.restore,
    };
    let other_a = other.endpoint("go-alpha").await?;
    other.prepare(&other_a).await?;
    other.confirm(&other_a, false, true).await?;
    let foreign = other
        .capture(&other_a)
        .await?
        .expect("another owner's confirmed v1 pin");
    let at_registration = fixture.capture(&a).await?.expect("A remains confirmed");
    assert!(at_registration.through_pin_id < foreign.source.pin_id);
    assert!(!fixture.separated(at_registration, foreign.source).await?);

    let turn = fixture
        .assignment_command(&a, TurnBilling::Paid, true)
        .await?;
    assert!(matches!(
        fixture.register(&turn, false).await?,
        TurnRegistrationOutcome::Created(_)
    ));
    assert_eq!(fixture.saved(&turn).await?, None);
    assert!(matches!(
        fixture.register(&turn, true).await?,
        TurnRegistrationOutcome::Created(_)
    ));

    if !confirmation_first {
        fixture.confirm(&b, false, true).await?;
    }
    let b_pin = fixture
        .capture(&b)
        .await?
        .expect("B has a confirmed v1 pin");
    assert_eq!(
        fixture.edges().await?,
        [("go-alpha".into(), "go-beta".into())]
    );
    assert_eq!(
        fixture.separated(at_registration, b_pin.source).await?,
        confirmation_first
    );
    assert!(matches!(
        fixture.register(&turn, true).await?,
        TurnRegistrationOutcome::Replayed(_)
    ));

    let expected = Some((
        Some(a.source.profile_id),
        Some(a_pin.source.pin_id),
        Some(at_registration.through_pin_id),
    ));
    assert_eq!(
        fixture.saved(&turn).await?.unwrap().0,
        Some(a.source.profile_id)
    );
    assert_eq!(
        fixture.saved(&turn).await?,
        expected,
        "save the original assignment cutoff"
    );

    let mut conflicting = turn.clone();
    conflicting.billing = TurnBilling::Free;
    assert!(matches!(
        fixture.register(&conflicting, true).await,
        Err(TurnAssignmentError::Conflict)
    ));

    let mut tx = crate::db::begin(&fixture.pool).await?;
    quota_turns::mark_turn_transmission_started_in_tx(&mut tx, fixture.owner, turn.turn_id, at(12))
        .await?;
    assert!(
        quota_turns::complete_turn_in_tx(&mut tx, fixture.owner, turn.turn_id, at(13))
            .await?
            .advanced_completion()
    );
    assert!(matches!(
        quota_turns::complete_turn_in_tx(&mut tx, fixture.owner, turn.turn_id, at(14)).await?,
        quota_turns::TurnCompletion::Replayed { .. }
    ));
    tx.commit().await?;
    assert_eq!(fixture.saved(&turn).await?, expected);
    Ok(())
}

#[tokio::test]
async fn assignment_capture_paid_before_peer_confirmation() -> TestResult {
    let pool = crate::testkit::db().await;
    ordering(pool, false).await
}

#[tokio::test]
async fn assignment_capture_peer_confirmation_before_paid() -> TestResult {
    let pool = crate::testkit::db().await;
    ordering(pool, true).await
}

#[tokio::test]
async fn assignment_capture_controls_leave_unknown_sources_unattested() -> TestResult {
    let pool = crate::testkit::db().await;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    fixture.prepare(&a).await?;
    fixture.confirm(&a, false, true).await?;
    assert!(fixture.capture(&a).await?.is_some());

    let free = fixture
        .assignment_command(&a, TurnBilling::Free, true)
        .await?;
    let ordinary = fixture
        .assignment_command(&a, TurnBilling::Paid, false)
        .await?;
    let stale = fixture
        .assignment_command(&a, TurnBilling::Paid, true)
        .await?;
    let native = fixture
        .assignment_command(&a, TurnBilling::Paid, false)
        .await?;
    sqlx::query(
        "update commands set kind='go_native_compact', delivery_state='native_reserved',
                             dispatch_attempt=1 where id=$1",
    )
    .bind(native.turn_id)
    .execute(&fixture.pool)
    .await?;
    for turn in [&free, &ordinary, &native] {
        fixture.register(turn, true).await?;
        assert_eq!(fixture.saved(turn).await?, Some((None, None, None)));
    }
    fixture.report(&a, false).await?;
    fixture.register(&stale, true).await?;
    assert_eq!(fixture.saved(&stale).await?, Some((None, None, None)));
    fixture.report(&a, true).await?;
    assert!(fixture.capture(&a).await?.is_none());
    let reappeared = fixture
        .assignment_command(&a, TurnBilling::Paid, true)
        .await?;
    fixture.register(&reappeared, true).await?;
    assert_eq!(
        fixture.saved(&reappeared).await?,
        Some((Some(a.source.profile_id), None, None))
    );
    assert!(matches!(
        fixture.register(&stale, true).await?,
        TurnRegistrationOutcome::Replayed(_)
    ));
    assert_eq!(fixture.saved(&stale).await?, Some((None, None, None)));
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn assignment_capture_upgrade_preserves_unknown_and_rejects_downgrade(
    pool: PgPool,
) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|m| m.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    let old = through(226);
    let prior = old.iter().map(|m| m.version).max().unwrap();
    old.run(&pool).await?;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    fixture.prepare(&a).await?;
    fixture.confirm(&a, false, true).await?;
    assert!(fixture.capture(&a).await?.is_some());

    let turn = fixture
        .assignment_command(&a, TurnBilling::Paid, true)
        .await?;
    // Строка создана писателем до появления столбцов 0227.
    sqlx::query(
        "insert into quota_turn_assignments
           (turn_id,owner_id,conversation_id,harness,subscription,account,billing,state,
            registered_at,updated_at,completion_machine_id,completion_profile_id,
            completion_binding_revision,completion_account_revision,completion_activation_epoch,
            completion_restore_generation)
         select $1,h.owner_id,h.conversation_id,h.harness,'opencode',h.account,'paid','assigned',
                $3,$3,h.machine_id,h.profile_id,h.current_binding_revision,
                h.last_account_revision,q.activation_epoch,$4
           from go_chat_bindings h join quota_pair_lifecycle q
             on q.owner_id=h.owner_id and q.provider='opencode' and q.account=h.account
          where h.conversation_id=$2",
    )
    .bind(turn.turn_id)
    .bind(turn.conversation_id)
    .bind(at(11))
    .bind(fixture.restore)
    .execute(&fixture.pool)
    .await?;

    through(227).run(&fixture.pool).await?;
    assert_eq!(
        crate::db::schema_newer_than(&fixture.pool, &old).await?,
        Some(crate::db::SchemaNewer {
            from: 227,
            to: prior
        })
    );
    assert!(matches!(
        old.run(&fixture.pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(227))
    ));
    assert!(matches!(
        fixture.register(&turn, true).await?,
        TurnRegistrationOutcome::Replayed(_)
    ));
    let pin = fixture
        .capture(&a)
        .await?
        .expect("A remains confirmed")
        .source
        .pin_id;
    for (source_pin, through_pin) in [
        (Some(pin), None),
        (None, Some(pin)),
        (Some(0), Some(pin)),
        (Some(pin), Some(pin - 1)),
    ] {
        let error = sqlx::query(
            "update quota_turn_assignments set confirmed_source_pin_id=$2, through_pin_id=$3
              where turn_id=$1",
        )
        .bind(turn.turn_id)
        .bind(source_pin)
        .bind(through_pin)
        .execute(&fixture.pool)
        .await
        .expect_err("incomplete or inverted pin pair");
        assert!(matches!(
            error,
            sqlx::Error::Database(error)
                if error.is_check_violation()
                    && error.constraint() == Some("quota_turn_confirmed_source_complete")
        ));
    }
    assert_eq!(
        fixture.saved(&turn).await?,
        Some((Some(a.source.profile_id), None, None))
    );
    Ok(())
}

mod workload;
