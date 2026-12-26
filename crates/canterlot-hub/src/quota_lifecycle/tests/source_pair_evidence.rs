use super::*;
use crate::quota_lifecycle::source_pair_evidence::{
    AssignmentEvidence, AssignmentSource, ConfirmedSource, assignment_evidence_in_tx,
    separated_at_assignment_in_tx,
};

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    restore: Uuid,
}

struct Endpoint {
    account: &'static str,
    source: PollSource,
    confirmation: Uuid,
}

impl Fixture {
    async fn new(pool: PgPool) -> ValueResult<Self> {
        let (owner, _) = seed_machine(&pool, "opencode", "owner").await;
        sqlx::query(
            "insert into installation(installation_id,restore_generation,owner_id)
             values($1,$2,$3)",
        )
        .bind(Uuid::now_v7())
        .bind(MACHINE_RESTORE)
        .bind(owner)
        .execute(&pool)
        .await?;
        Ok(Self {
            pool,
            owner,
            restore: MACHINE_RESTORE,
        })
    }

    async fn endpoint(&self, account: &'static str) -> ValueResult<Endpoint> {
        let machine_id = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,$3)")
            .bind(machine_id)
            .bind(self.owner)
            .bind(account)
            .execute(&self.pool)
            .await?;
        Ok(Endpoint {
            account,
            source: PollSource {
                machine_id,
                profile_id: Uuid::now_v7(),
                binding_revision: Uuid::now_v7(),
            },
            confirmation: Uuid::now_v7(),
        })
    }

    async fn report(&self, endpoint: &Endpoint, present: bool) -> TestResult {
        let source = endpoint.source;
        let declarations = GoDeclarations {
            schema_version: canterlot_proto::go_declarations::SCHEMA_VERSION,
            sources: if present {
                vec![GoSourceDeclaration {
                    account: endpoint.account.into(),
                    profile_id: source.profile_id.to_string(),
                    binding_revision: source.binding_revision.to_string(),
                    source_state: GoSourceState::Ready as i32,
                }]
            } else {
                vec![]
            },
            launches: vec![],
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let outcome = go_declarations::apply_report_declarations_in_tx(
            &mut tx,
            self.owner,
            source.machine_id,
            MACHINE_CONNECTION,
            self.restore,
            true,
            Some(&declarations),
            at(0),
        )
        .await?;
        if present {
            assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
        } else {
            assert!(matches!(outcome, DeclarationOutcome::Cleared));
        }
        go_usage::reconcile_declared_sources_in_tx(
            &mut tx,
            self.owner,
            source.machine_id,
            &[endpoint.account.to_owned()],
            at(0),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn prepare(&self, endpoint: &Endpoint) -> TestResult {
        self.report(endpoint, true).await?;
        let started = publish_poll_snapshot_with_restore(
            &self.pool,
            &PollSnapshotSpec {
                owner: self.owner,
                machine: endpoint.source.machine_id,
                account: endpoint.account,
                set_source: None,
                started_at: at(1),
                deadline: at(60),
                fetched_at: at(2),
                received_at: at(3),
                next_due_at: at(4),
                resets: [at(10_000), at(300_000), at(1_000_000)],
                percents: [30, 40, 20],
                statuses: [WindowStatus::Ok; 3],
            },
            self.restore,
        )
        .await?;
        assert_eq!(started.request.profile_id, endpoint.source.profile_id);
        Ok(())
    }

    async fn confirm(
        &self,
        endpoint: &Endpoint,
        converted: bool,
        commit: bool,
    ) -> ValueResult<ConversionOutcome> {
        let machine = endpoint.source.machine_id;
        if converted {
            sqlx::query(
                "insert into machine_harnesses(machine_id,harness,provider,title,account)
                 values($1,'opencode','opencode','OpenCode',$2) on conflict do nothing",
            )
            .bind(machine)
            .bind(endpoint.account)
            .execute(&self.pool)
            .await?;
        }
        let mut tx = crate::db::begin(&self.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let revision = sqlx::query_scalar(
            "select account_revision from go_profile_sources where machine_id=$1 and account=$2",
        )
        .bind(machine)
        .bind(endpoint.account)
        .fetch_optional(&mut *tx)
        .await?;
        let expected = Some(PairConfirmationExpectation {
            source_profile_id: Some(endpoint.source.profile_id),
            source_binding_revision: Some(endpoint.source.binding_revision),
            source_account_revision: revision,
            ..Default::default()
        });
        let pair = QuotaPair::new(GO_SUBSCRIPTION, endpoint.account)?;
        let outcome = if converted {
            confirm_legacy_pair_conversion_in_tx(
                &mut tx,
                self.owner,
                &pair,
                &ConversionConfirmation {
                    confirmation_id: endpoint.confirmation,
                    polling_machine_id: machine,
                    legacy_scopes: vec![LegacyFreeScope {
                        machine_id: machine,
                        harness: "opencode".into(),
                    }],
                    expected,
                },
                at(5),
            )
            .await?
        } else {
            confirm_fresh_named_pair_in_tx(
                &mut tx,
                self.owner,
                &pair,
                &FreshPairConfirmation {
                    confirmation_id: endpoint.confirmation,
                    polling_machine_id: machine,
                    expected,
                },
                at(5),
            )
            .await?
        };
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(outcome)
    }

    async fn capture(&self, endpoint: &Endpoint) -> ValueResult<Option<AssignmentEvidence>> {
        let mut tx = crate::db::begin(&self.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let (activation_epoch, account_revision) = sqlx::query_as(
            "select q.activation_epoch, s.account_revision from quota_pair_lifecycle q
               join go_profile_sources s on s.machine_id=q.polling_machine_id and s.account=q.account
              where q.owner_id=$1 and q.provider='opencode' and q.account=$2",
        )
        .bind(self.owner)
        .bind(endpoint.account)
        .fetch_one(&mut *tx)
        .await?;
        let evidence = assignment_evidence_in_tx(
            &mut tx,
            &AssignmentSource {
                owner_id: self.owner,
                account: endpoint.account,
                machine_id: endpoint.source.machine_id,
                profile_id: endpoint.source.profile_id,
                binding_revision: endpoint.source.binding_revision,
                account_revision,
                activation_epoch,
                restore_generation: self.restore,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(evidence)
    }

    async fn separated(
        &self,
        assigned: AssignmentEvidence,
        candidate: ConfirmedSource,
    ) -> ValueResult<bool> {
        let mut tx = crate::db::begin(&self.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let separated = separated_at_assignment_in_tx(&mut tx, assigned, candidate).await?;
        tx.commit().await?;
        Ok(separated)
    }

    async fn named(&self) -> ValueResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "select account from quota_pair_lifecycle where owner_id=$1 and mode='named'
             order by account",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn exists(&self, table: &str) -> ValueResult<bool> {
        Ok(sqlx::query_scalar("select to_regclass($1) is not null")
            .bind(table)
            .fetch_one(&self.pool)
            .await?)
    }

    async fn pins(&self) -> ValueResult<Vec<(i64, String)>> {
        if !self.exists("go_confirmed_source_pins").await? {
            return Ok(vec![]);
        }
        Ok(sqlx::query_as(
            "select id, account from go_confirmed_source_pins where owner_id=$1 order by id",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn edges(&self) -> ValueResult<Vec<(String, String)>> {
        if !self.exists("go_confirmed_source_edges").await? {
            return Ok(vec![]);
        }
        Ok(sqlx::query_as(
            "select a.account, b.account from go_confirmed_source_edges e
               join go_confirmed_source_pins a on a.id=e.earlier_pin
               join go_confirmed_source_pins b on b.id=e.later_pin
              where e.owner_id=$1 order by a.account, b.account",
        )
        .bind(self.owner)
        .fetch_all(&self.pool)
        .await?)
    }
}

#[tokio::test]
async fn named_pair_evidence_fresh_then_converted() -> TestResult {
    let pool = crate::testkit::db().await;
    prospective_pair(pool, false).await
}

#[tokio::test]
async fn named_pair_evidence_converted_then_fresh() -> TestResult {
    let pool = crate::testkit::db().await;
    prospective_pair(pool, true).await
}

async fn prospective_pair(pool: PgPool, converted_first: bool) -> TestResult {
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    let c = fixture.endpoint("go-gamma").await?;
    fixture.prepare(&a).await?;
    fixture.prepare(&b).await?;
    fixture.confirm(&a, converted_first, true).await?;
    assert_eq!(fixture.named().await?, [a.account]);
    assert!(fixture.edges().await?.is_empty());
    let before_b = fixture.capture(&a).await?.expect("first confirmed pin");
    fixture.confirm(&b, !converted_first, false).await?;
    assert_eq!(fixture.named().await?, [a.account]);
    assert!(fixture.edges().await?.is_empty());
    assert_eq!(fixture.capture(&a).await?, Some(before_b));
    fixture.confirm(&b, !converted_first, true).await?;
    assert_eq!(fixture.named().await?, [a.account, b.account]);
    let after_b = fixture.capture(&a).await?.expect("A still current");
    let b_at_assignment = fixture.capture(&b).await?.expect("B confirmed");
    assert!(!fixture.separated(before_b, b_at_assignment.source).await?);
    assert!(fixture.separated(after_b, b_at_assignment.source).await?);
    assert!(fixture.separated(b_at_assignment, after_b.source).await?);
    assert_eq!(
        fixture.confirm(&b, !converted_first, true).await?,
        ConversionOutcome::Replayed
    );

    fixture.report(&a, false).await?;
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    assert_eq!(fixture.named().await?, [a.account, b.account, c.account]);
    let c_at_assignment = fixture.capture(&c).await?.expect("C confirmed");
    assert!(fixture.separated(b_at_assignment, after_b.source).await?);
    assert!(
        fixture
            .separated(c_at_assignment, b_at_assignment.source)
            .await?
    );
    assert!(!fixture.separated(c_at_assignment, after_b.source).await?);
    assert_eq!(
        fixture.edges().await?,
        [
            (a.account.into(), b.account.into()),
            (b.account.into(), c.account.into())
        ],
        "owner confirmations must create only the two contemporaneous edges"
    );
    let pins = fixture.pins().await?;
    assert_eq!(
        pins.iter()
            .map(|(_, account)| account.as_str())
            .collect::<Vec<_>>(),
        [a.account, b.account, c.account]
    );
    assert!(pins.windows(2).all(|pair| pair[0].0 < pair[1].0));
    Ok(())
}

#[tokio::test]
async fn named_pair_evidence_keeps_unpinned_upgrade_and_bare_confirmation_valid() -> TestResult {
    let pool = crate::testkit::db().await;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    fixture.prepare(&a).await?;
    seed_preexisting_named(&fixture, &a).await?;
    assert!(fixture.capture(&a).await?.is_none());
    fixture.prepare(&b).await?;
    fixture.confirm(&b, false, true).await?;
    assert_eq!(fixture.named().await?, [a.account, b.account]);
    assert!(fixture.edges().await?.is_empty());
    assert_eq!(
        fixture.confirm(&b, false, true).await?,
        ConversionOutcome::Replayed
    );
    let bare = fixture.endpoint("go-bare").await?;
    setup_fresh_pair(
        &fixture.pool,
        fixture.owner,
        bare.source.machine_id,
        bare.account,
    )
    .await?;
    assert_eq!(fixture.named().await?, [a.account, bare.account, b.account]);
    assert!(fixture.edges().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn named_pair_evidence_preserves_only_continuous_managed_rotation() -> TestResult {
    let pool = crate::testkit::db().await;
    let fixture = Fixture::new(pool).await?;
    let mut a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    let c = fixture.endpoint("go-gamma").await?;
    fixture.prepare(&a).await?;
    fixture.confirm(&a, false, true).await?;
    let original = fixture.capture(&a).await?.expect("original A");
    let old_source = a.source;

    a.source.binding_revision = Uuid::now_v7();
    fixture.report(&a, true).await?;
    let rotated = fixture.capture(&a).await?.expect("rotated A");
    assert_eq!(rotated, original);
    let stale = Endpoint {
        source: old_source,
        ..a
    };
    assert!(fixture.capture(&stale).await?.is_none());
    fixture.prepare(&b).await?;
    fixture.confirm(&b, false, true).await?;
    assert_eq!(
        fixture.edges().await?,
        [(a.account.into(), b.account.into())]
    );
    let witness: (Uuid, i64) = sqlx::query_as(
        "select earlier_binding_revision, earlier_account_revision
           from go_confirmed_source_edges where owner_id=$1",
    )
    .bind(fixture.owner)
    .fetch_one(&fixture.pool)
    .await?;
    assert_eq!(witness, (a.source.binding_revision, 2));

    a.source.profile_id = Uuid::now_v7();
    a.source.binding_revision = Uuid::now_v7();
    fixture.report(&a, true).await?;
    assert!(fixture.capture(&a).await?.is_none());
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    assert_eq!(
        fixture.edges().await?,
        [
            (a.account.into(), b.account.into()),
            (b.account.into(), c.account.into())
        ]
    );
    Ok(())
}

#[tokio::test]
async fn named_pair_evidence_reappearance_and_missing_pin_cannot_attest() -> TestResult {
    let pool = crate::testkit::db().await;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    let c = fixture.endpoint("go-gamma").await?;
    for old in [&a, &b] {
        fixture.prepare(old).await?;
        fixture.confirm(old, false, true).await?;
    }
    fixture.report(&a, false).await?;
    fixture.report(&a, true).await?;
    assert!(fixture.capture(&a).await?.is_none());
    sqlx::query("delete from go_confirmed_source_pins where owner_id=$1 and account=$2")
        .bind(fixture.owner)
        .bind(b.account)
        .execute(&fixture.pool)
        .await?;
    assert_eq!(
        fixture.confirm(&b, false, true).await?,
        ConversionOutcome::Replayed
    );
    assert!(fixture.capture(&b).await?.is_none());
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    assert!(fixture.edges().await?.is_empty());
    assert!(fixture.capture(&c).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn named_pair_evidence_separates_owner_activation_and_restore() -> TestResult {
    let pool = crate::testkit::db().await;
    let mut fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    for source in [&a, &b] {
        fixture.prepare(source).await?;
        fixture.confirm(source, false, true).await?;
    }
    let old_a = fixture.capture(&a).await?.expect("confirmed A");
    let old_b = fixture.capture(&b).await?.expect("confirmed B");
    let (other, _) = seed_machine(&fixture.pool, "opencode", "owner").await;
    let other = Fixture {
        pool: fixture.pool.clone(),
        owner: other,
        restore: fixture.restore,
    };
    let other_a = other.endpoint("go-alpha").await?;
    other.prepare(&other_a).await?;
    other.confirm(&other_a, false, true).await?;
    let other_a = other.capture(&other_a).await?.expect("other owner's A");
    assert!(!fixture.separated(old_b, other_a.source).await?);
    assert!(other.edges().await?.is_empty());

    sqlx::query(
        "update quota_pair_lifecycle set confirmation_id=$3
                 where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(fixture.owner)
    .bind(a.account)
    .bind(Uuid::now_v7())
    .execute(&fixture.pool)
    .await?;
    assert!(fixture.capture(&a).await?.is_none());
    assert!(fixture.separated(old_b, old_a.source).await?);

    fixture.restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(fixture.restore)
        .execute(&fixture.pool)
        .await?;
    fixture.report(&b, true).await?;
    assert!(fixture.capture(&b).await?.is_none());
    assert!(!fixture.separated(old_b, old_a.source).await?);
    let c = fixture.endpoint("go-gamma").await?;
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    let new_c = fixture.capture(&c).await?.expect("new generation C");
    assert!(!fixture.separated(new_c, old_b.source).await?);
    assert_eq!(
        fixture.edges().await?,
        [(a.account.into(), b.account.into())]
    );
    Ok(())
}

async fn seed_preexisting_named(fixture: &Fixture, endpoint: &Endpoint) -> TestResult {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at,
            confirmation_id, polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','fresh',$3,$4,$5,$3)",
    )
    .bind(fixture.owner)
    .bind(endpoint.account)
    .bind(at(4))
    .bind(endpoint.confirmation)
    .bind(endpoint.source.machine_id)
    .execute(&fixture.pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn named_pair_evidence_migration_leaves_existing_named_pair_unattested(
    pool: PgPool,
) -> TestResult {
    let old = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 224)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await?;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    fixture.prepare(&a).await?;
    seed_preexisting_named(&fixture, &a).await?;

    let upgraded = sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= 224)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    upgraded.run(&fixture.pool).await?;
    assert_eq!(
        crate::db::schema_newer_than(&fixture.pool, &old).await?,
        Some(crate::db::SchemaNewer {
            from: 224,
            to: old.iter().map(|migration| migration.version).max().unwrap(),
        })
    );
    assert!(matches!(
        old.run(&fixture.pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(224))
    ));
    assert!(fixture.capture(&a).await?.is_none());
    assert_eq!(
        fixture.confirm(&a, false, true).await?,
        ConversionOutcome::Replayed
    );
    let b = fixture.endpoint("go-beta").await?;
    fixture.prepare(&b).await?;
    fixture.confirm(&b, false, true).await?;
    assert!(fixture.edges().await?.is_empty());
    assert!(fixture.capture(&b).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn named_pair_evidence_stale_confirmation_leaves_no_pin_or_edge() -> TestResult {
    let pool = crate::testkit::db().await;
    let fixture = Fixture::new(pool).await?;
    let a = fixture.endpoint("go-alpha").await?;
    let b = fixture.endpoint("go-beta").await?;
    fixture.prepare(&a).await?;
    fixture.confirm(&a, false, true).await?;
    fixture.prepare(&b).await?;
    let replacement = Endpoint {
        source: PollSource {
            profile_id: Uuid::now_v7(),
            binding_revision: Uuid::now_v7(),
            ..b.source
        },
        ..b
    };
    fixture.report(&replacement, true).await?;
    assert!(matches!(
        fixture.confirm(&b, false, true).await,
        Err(error) if matches!(
            error.downcast_ref::<QuotaLifecycleError>(),
            Some(QuotaLifecycleError::ConfirmationStale("source_revision"))
        )
    ));
    assert_eq!(fixture.named().await?, [a.account]);
    assert_eq!(fixture.pins().await?.len(), 1);
    assert!(fixture.edges().await?.is_empty());
    Ok(())
}

mod assignment_capture;
