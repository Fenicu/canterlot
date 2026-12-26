use super::*;

struct Fixture {
    pool: PgPool,
    owner: Uuid,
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
        Ok(Self { pool, owner })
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
            MACHINE_RESTORE,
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
        let started = publish_poll_snapshot(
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
    fixture.confirm(&b, !converted_first, false).await?;
    assert_eq!(fixture.named().await?, [a.account]);
    assert!(fixture.edges().await?.is_empty());
    fixture.confirm(&b, !converted_first, true).await?;
    assert_eq!(fixture.named().await?, [a.account, b.account]);
    assert_eq!(
        fixture.confirm(&b, !converted_first, true).await?,
        ConversionOutcome::Replayed
    );

    fixture.report(&a, false).await?;
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    assert_eq!(fixture.named().await?, [a.account, b.account, c.account]);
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
    mark_named_pair(&fixture.pool, fixture.owner, a.account, at(4)).await?;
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
