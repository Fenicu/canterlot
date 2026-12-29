//! Обработка одного входящего кадра Control. Очереди и таймеры остаются
//! у цикла соединения, обработчик заимствует их только на время приёма.
use super::*;
use control_down::Msg as Down;

pub(super) struct Inbound<'a, 'session> {
    pub(super) ignored_frames: &'a mut u64,
    pub(super) config: &'a WorkerConfig,
    pub(super) store: &'a StoreThread,
    pub(super) limits_cache: &'a LimitsCache,
    pub(super) catalogs: &'a catalog::Catalogs,
    pub(super) manager: &'session ExecutionManager,
    #[cfg(feature = "fault-injection")]
    pub(super) probe: &'a crate::fault_injection::SessionProbe,
    #[cfg(feature = "fault-injection")]
    pub(super) tx: &'a mpsc::Sender<ControlUp>,
    #[cfg(all(test, feature = "test-seams"))]
    pub(super) storing: bool,
    #[cfg(all(test, feature = "test-seams"))]
    pub(super) executing: bool,
    pub(super) readiness_tx: &'a Option<mpsc::Sender<ControlUp>>,
    pub(super) native_hub_link: &'a crate::exec::NativeHubLink,
    pub(super) native_probe_enabled: bool,
    pub(super) pilot: bool,
    pub(super) polls: &'a mut VecDeque<(String, PollKind)>,
    pub(super) go_poll_lane: &'a mut go_poll::NamedGoPollLane,
    pub(super) legacy_go_gate: &'a crate::machine::limits::LegacyOpencodeGate,
    pub(super) legacy_go_uncertain: Option<&'a LegacyGoUncertain>,
    pub(super) legacy_blocks_account: &'a (dyn Fn(&str) -> bool + Sync),
    pub(super) legacy_opencode_account: &'a Option<String>,
    #[cfg(feature = "test-seams")]
    pub(super) legacy_go_status_watch: &'a Option<watch::Sender<Option<bool>>>,
    pub(super) connection_id: &'a str,
    pub(super) go_drain_enabled: bool,
    pub(super) go_suppression_enabled: bool,
    pub(super) shutdown_enabled: bool,
    pub(super) shutdown_requested: &'a mut bool,
    pub(super) inspected: &'a mut Option<String>,
    pub(super) shutdown_fence: &'a mut Option<String>,
    pub(super) pending_go_drain: &'a mut Option<GoLegacyDrain>,
    pub(super) suggest_enabled: bool,
    pub(super) histories_enabled: bool,
    pub(super) owner_enabled: bool,
    pub(super) write_enabled: bool,
    pub(super) mcp_enabled: bool,
    pub(super) opencode_catalog_enabled: bool,
    pub(super) opencode_login_enabled: bool,
    pub(super) mcp_config_enabled: bool,
    pub(super) probe_enabled: bool,
    pub(super) precheck_enabled: bool,
    pub(super) secret_enabled: bool,
    pub(super) suggest_next: &'a mut Option<SuggestWorkdirs>,
    pub(super) histories_next: &'a mut Option<ListClaudeHistories>,
    pub(super) owner_next: &'a mut Option<ReadOwnerInstructions>,
    pub(super) mcp_next: &'a mut Option<RequestMcpServers>,
    pub(super) precheck_next: &'a mut Option<SchedulePrecheck>,
    pub(super) owner_write_next: &'a mut VecDeque<WriteOwnerInstructions>,
    pub(super) project_next: &'a mut VecDeque<ProjectInstructionsRequest>,
    pub(super) mcp_config_queue: &'a mut VecDeque<McpConfigRequest>,
    pub(super) mcp_config_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) login: &'a std::sync::Arc<crate::adapter::opencode::login::Login>,
    pub(super) probe_queue: &'a mut crate::machine::probe::PendingProbes,
    pub(super) precheck_running: bool,
    pub(super) owner_write_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) project_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) opencode_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) login_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) probe_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) precheck_outbound: &'a mut VecDeque<ControlUp>,
    pub(super) commands: &'a mut VecDeque<Command>,
    pub(super) runners_bridge: Option<&'a crate::carrier::bridge::ControlBridge>,
    pub(super) dirty: &'a mut bool,
    pub(super) journal_id: &'a str,
    pub(super) store_ack: &'a mut Option<u64>,
    pub(super) next_seq: &'a mut u64,
    pub(super) pending_batches: &'a mut VecDeque<Pending>,
    pub(super) received_ack: &'a mut u64,
    pub(super) range_outbound: &'a mut Option<ControlUp>,
    pub(super) ready_batch: &'a mut Option<(ControlUp, u64)>,
    pub(super) pending_heartbeat: &'a mut Option<Pending>,
    pub(super) heartbeat_outbound: &'a mut Option<ControlUp>,
    pub(super) native_retry_due: &'a mut bool,
    pub(super) native_go_enabled: bool,
    pub(super) session_catalog_enabled: bool,
    pub(super) session_catalog_pi_enabled: bool,
    pub(super) session_catalog_opencode_enabled: bool,
    pub(super) reconciled: bool,
    pub(super) catalog_operations: &'a mut Vec<SessionCatalogFuture<'session>>,
    pub(super) catalog_outbound: &'a mut VecDeque<CatalogOutbound>,
    pub(super) catalog_busy: &'a mut VecDeque<CatalogOutbound>,
}

impl Inbound<'_, '_> {
    fn ignored(&mut self, site: &'static str) {
        *self.ignored_frames = self.ignored_frames.saturating_add(1);
        tracing::debug!(kind = "control_ignored", site, count = *self.ignored_frames,
            connection_id = %self.connection_id, "control frame ignored");
    }

    pub(super) async fn handle(
        mut self,
        message: ControlDown,
        #[cfg(feature = "test-seams")] audit: &mut input_audit::Lane<'_>,
    ) -> Result<(), WorkerError> {
        match message.msg {
            Some(Down::GoNativeInputReconcileRequest(_request)) => {
                #[cfg(feature = "test-seams")]
                audit.submit(_request);
                #[cfg(not(feature = "test-seams"))]
                self.ignored("native_reconcile_disabled");
                #[cfg(all(test, feature = "test-seams"))]
                audit.received(self.commands.len(), self.storing, self.executing);
            }
            Some(Down::GoNativeInputProbe(probe)) => {
                if let Some(reply_to) = self.readiness_tx {
                    #[cfg(feature = "fault-injection")]
                    self.probe
                        .native_probe_received(&probe.request_id, self.tx)
                        .await;
                    #[cfg(feature = "test-seams")]
                    audit.probe(probe, reply_to);
                    #[cfg(not(feature = "test-seams"))]
                    self.native_hub_link.try_probe(probe, reply_to);
                } else {
                    self.ignored("native_probe_disabled");
                }
            }
            Some(Down::GoNativeInputDelivery(delivery)) => {
                if self.native_probe_enabled {
                    self.native_hub_link
                        .try_input_delivery(delivery, self.pilot);
                } else {
                    self.ignored("native_delivery_disabled");
                }
            }
            // Корректная просьба старого формата не по адресу этой машины
            // отбрасывается без вызова источника и без разрыва связи.
            Some(Down::PollLimits(request)) if self.pilot => {
                if (matches!(
                    request.provider.as_str(),
                    "opencode" | "codex" | "claude" | "pi"
                ) || request.provider == crate::machine::limits::KIMI_PROVIDER)
                    && legacy_address_matches(self.config, &request.provider, &request.account)
                        .is_some()
                {
                    if self.legacy_go_gate.allows_legacy(&request.provider) {
                        let kind = if request.owner_refresh {
                            PollKind::OwnerRefresh
                        } else {
                            PollKind::Hub
                        };
                        queue_limits_poll(self.polls, request.provider, kind);
                    } else {
                        self.ignored("poll_suppressed");
                    }
                } else {
                    self.ignored("poll_address");
                }
            }
            Some(Down::GoUsagePoll(request)) => {
                let blocked = if *self.shutdown_requested {
                    !self.inspected.as_deref().is_some_and(|fence| {
                        LegacyGoUncertain::intact(
                            &self.config.data_dir,
                            self.legacy_go_uncertain,
                            fence,
                        )
                    })
                } else {
                    (self.legacy_blocks_account)(&request.account)
                };
                let outcome = if blocked {
                    self.go_poll_lane.reject_legacy_conflict(request)
                } else {
                    self.go_poll_lane.submit(request)
                };
                match outcome {
                    go_poll::SubmitOutcome::Started => {}
                    go_poll::SubmitOutcome::Ignored => self.ignored("go_poll_scope"),
                    go_poll::SubmitOutcome::DuplicateDropped => self.ignored("go_poll_duplicate"),
                    go_poll::SubmitOutcome::BusyDropped => self.ignored("go_poll_full"),
                }
            }
            Some(Down::GoLegacyDrain(request)) if self.go_drain_enabled => {
                if valid_go_legacy_drain(&request)
                    && request.connection_id == self.connection_id
                    && (if request.machine_shutdown {
                        self.shutdown_enabled
                            && self.legacy_opencode_account.as_deref().unwrap_or_default()
                                == request.account
                    } else {
                        !*self.shutdown_requested
                            && self.legacy_opencode_account.as_deref()
                                == Some(request.account.as_str())
                    })
                {
                    self.legacy_go_gate.apply_status(true, true);
                    self.limits_cache.clear("opencode");
                    if request.machine_shutdown {
                        *self.shutdown_requested = true;
                        *self.inspected = None;
                        let dir = self.config.data_dir.clone();
                        let expected = self.legacy_go_uncertain.cloned();
                        *self.shutdown_fence = tokio::task::spawn_blocking(move || {
                            LegacyGoUncertain::fence(&dir, expected.as_ref())
                        })
                        .await
                        .ok()
                        .and_then(Result::ok);
                        if self.shutdown_fence.is_none() {
                            tracing::error!(
                                kind = "legacy_shutdown_failed",
                                "cannot persist legacy polling shutdown"
                            );
                        }
                    }
                    *self.pending_go_drain = Some(request);
                    #[cfg(feature = "test-seams")]
                    if let Some(watch) = self.legacy_go_status_watch {
                        watch.send_replace(Some(true));
                    }
                } else {
                    self.ignored("drain_scope");
                }
            }
            Some(Down::GoLegacySuppression(status)) => {
                if self.go_suppression_enabled {
                    let valid = canterlot_proto::limits::valid_go_legacy_suppression(&status)
                        && self.legacy_opencode_account.as_deref() == Some(status.account.as_str());
                    self.legacy_go_gate
                        .apply_status(valid, valid && status.suppressed);
                    if valid && status.suppressed {
                        // Окончательное подавление новой версии: прежняя
                        // запись вместе с окнами, резервом и временем больше
                        // не действует на этом соединении.
                        self.limits_cache.clear("opencode");
                    }
                    #[cfg(feature = "test-seams")]
                    if let Some(watch) = self.legacy_go_status_watch {
                        watch.send_replace(if valid { Some(status.suppressed) } else { None });
                    }
                    if !valid {
                        self.ignored("suppression_scope");
                    }
                } else {
                    self.ignored("suppression_disabled");
                }
            }
            Some(Down::LimitsSnapshot(snapshot)) if self.pilot => {
                if !legacy_snapshot_matches(self.config, &snapshot) {
                    self.ignored("snapshot_address");
                } else if !self.legacy_go_gate.allows_legacy(&snapshot.provider) {
                    self.ignored("snapshot_suppressed");
                } else {
                    self.limits_cache.update(snapshot);
                }
            }
            Some(Down::SuggestWorkdirs(request)) if self.suggest_enabled => {
                *self.suggest_next = Some(request);
            }
            Some(Down::ListClaudeHistories(request)) if self.histories_enabled => {
                *self.histories_next = Some(request);
            }
            Some(Down::ReadOwner(request)) if self.owner_enabled => {
                *self.owner_next = Some(request);
            }
            Some(Down::WriteOwner(request)) if self.write_enabled => {
                let request_id = request.request_id.clone();
                let kind = request.kind.clone();
                if !push_bounded(self.owner_write_next, request, MAX_PENDING_INSTRUCTIONS) {
                    if self.owner_write_outbound.len() >= MAX_PENDING_INSTRUCTIONS {
                        self.ignored("owner_write_full");
                        return Ok(());
                    }
                    self.owner_write_outbound.push_back(ControlUp {
                        msg: Some(control_up::Msg::OwnerWrite(
                            canterlot_proto::worker::v1::OwnerWriteResult {
                                request_id,
                                kind,
                                code: "busy".into(),
                                ..Default::default()
                            },
                        )),
                    });
                }
            }
            Some(Down::ProjectInstructions(request)) if self.write_enabled => {
                let request_id = request.request_id.clone();
                let op = request.op;
                if !push_bounded(self.project_next, request, MAX_PENDING_INSTRUCTIONS) {
                    if self.project_outbound.len() >= MAX_PENDING_INSTRUCTIONS {
                        self.ignored("project_full");
                        return Ok(());
                    }
                    self.project_outbound.push_back(ControlUp {
                        msg: Some(control_up::Msg::ProjectInstructions(
                            canterlot_proto::worker::v1::ProjectInstructionsReply {
                                request_id,
                                op,
                                code: "busy".into(),
                                ..Default::default()
                            },
                        )),
                    });
                }
            }
            Some(Down::RequestMcpServers(request)) if self.mcp_enabled => {
                *self.mcp_next = Some(request);
            }
            Some(Down::OpencodeCatalogSetting(setting)) if self.opencode_catalog_enabled => {
                self.catalogs.set_opencode_filter(
                    self.config,
                    setting.filter.map(catalog::filter_from_message),
                );
            }
            Some(Down::RequestOpencodeCatalog(request)) if self.opencode_catalog_enabled => {
                // Ещё одно окно только под короткие отказы. Сверх него
                // нехватку ответа обработает штатный таймер хаба.
                let reply = if self.opencode_outbound.len() < MAX_PENDING_INSTRUCTIONS {
                    self.catalogs.opencode_overview(self.config, &request)
                } else if self.opencode_outbound.len() < 2 * MAX_PENDING_INSTRUCTIONS {
                    OpenCodeCatalogOverview {
                        request_id: request.request_id,
                        error: "catalog_unavailable".into(),
                        ..Default::default()
                    }
                } else {
                    self.ignored("opencode_catalog_full");
                    return Ok(());
                };
                self.opencode_outbound.push_back(ControlUp {
                    msg: Some(control_up::Msg::OpencodeCatalog(reply)),
                });
            }
            Some(Down::RequestOpencodeLogin(request)) if self.opencode_login_enabled => {
                if self.login_outbound.len() >= MAX_PENDING_INSTRUCTIONS {
                    self.ignored("login_full");
                    return Ok(());
                }
                match self.config.opencode.clone() {
                    Some(opencode) => {
                        let started = self.login.request(
                            &request.request_id,
                            opencode,
                            self.config.data_dir.clone(),
                        );
                        // Повторный старт того же запроса отдаёт идущую попытку
                        // с её последним состоянием.
                        if let crate::adapter::opencode::login::Started::Running(Some(state)) =
                            started
                        {
                            self.login_outbound
                                .push_back(opencode_login_message(&request.request_id, &state));
                        }
                    }
                    None => self.login_outbound.push_back(opencode_login_message(
                        &request.request_id,
                        &crate::adapter::opencode::login::LoginState {
                            state: "failed",
                            url: String::new(),
                            user_code: String::new(),
                            expires_at_ms: 0,
                            account_label: String::new(),
                            reason: "server_error",
                        },
                    )),
                }
            }
            Some(Down::CancelOpencodeLogin(request)) if self.opencode_login_enabled => {
                // Отменить можно только идущую попытку с тем же запросом; её
                // исход задача сообщит сама.
                if !self.login.cancel(&request.request_id)
                    && self.login_outbound.len() < MAX_PENDING_INSTRUCTIONS
                {
                    self.login_outbound.push_back(opencode_login_message(
                        &request.request_id,
                        &crate::adapter::opencode::login::LoginState {
                            state: "cancelled",
                            url: String::new(),
                            user_code: String::new(),
                            expires_at_ms: 0,
                            account_label: String::new(),
                            reason: "cancelled",
                        },
                    ));
                }
            }
            Some(Down::McpConfig(request)) if self.mcp_config_enabled => {
                if self.mcp_config_queue.len() < MAX_PENDING_INSTRUCTIONS {
                    self.mcp_config_queue.push_back(request);
                } else {
                    if self.mcp_config_outbound.len() >= MAX_PENDING_INSTRUCTIONS {
                        self.ignored("mcp_config_full");
                        return Ok(());
                    }
                    self.mcp_config_outbound.push_back(ControlUp {
                        msg: Some(control_up::Msg::McpConfigResult(McpConfigResult {
                            request_id: request.request_id,
                            harness: request.harness,
                            code: "busy".into(),
                            detail: String::new(),
                        })),
                    });
                }
            }
            Some(Down::ProbePath(request)) if self.probe_enabled => {
                if let Err(request) = self.probe_queue.submit(request) {
                    let request_id = request.request_id;
                    if self.probe_outbound.len() >= MAX_PENDING_INSTRUCTIONS {
                        self.ignored("probe_full");
                        return Ok(());
                    }
                    self.probe_outbound.push_back(ControlUp {
                        msg: Some(control_up::Msg::PathProbe(crate::machine::probe::reply(
                            request_id,
                            crate::machine::probe::Outcome::Error("busy"),
                        ))),
                    });
                }
            }
            Some(Down::SchedulePrecheck(request)) if self.precheck_enabled => {
                if self.precheck_next.is_some()
                    || self.precheck_running
                    || !self.precheck_outbound.is_empty()
                {
                    // Слот ответа зарезервирован: новая просьба получает
                    // `busy` в очередь (ограниченную), готовый ответ не затирается.
                    queue_precheck_busy(self.precheck_outbound, request.attempt_id);
                } else {
                    *self.precheck_next = Some(request);
                }
            }
            Some(Down::Command(command)) => {
                #[cfg(feature = "test-seams")]
                audit.command();
                self.commands.push_back(command);
            }
            Some(Down::RunnersAssigned(list)) if self.runners_bridge.is_some() => {
                self.runners_bridge.unwrap().on_assigned(list);
            }
            Some(Down::RunnerToken(token)) if self.runners_bridge.is_some() => {
                self.runners_bridge.unwrap().on_token(token);
            }
            Some(Down::OwnerJobAccepted(accepted)) if self.runners_bridge.is_some() => {
                self.runners_bridge.unwrap().on_owner_accepted(accepted);
            }
            Some(Down::OwnerJobRefused(refused)) if self.runners_bridge.is_some() => {
                self.runners_bridge.unwrap().on_owner_refused(refused);
            }
            Some(Down::RunnerTokenRefused(refused)) if self.runners_bridge.is_some() => {
                self.runners_bridge.unwrap().on_refused(refused);
            }
            Some(Down::SecretDeliver(request)) if self.secret_enabled => {
                // Запись файла коротка и не держит пульс: значение живёт
                // только в этом сообщении и в файле.
                let config = self.config.secrets.clone();
                let live: std::collections::HashSet<Uuid> = self
                    .manager
                    .shared()
                    .infos
                    .lock()
                    .ok()
                    .map(|infos| crate::secret::live_conversations(&infos))
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let body = match crate::secret::deliver(&config, &request, &live) {
                    Ok(written) => canterlot_proto::worker::v1::record_body::Body::SecretDelivered(
                        crate::secret::delivered_fact(&request, &written),
                    ),
                    Err(failure) => {
                        tracing::warn!(
                            kind = "secret_file_failed",
                            reason = failure.code(),
                            "secret file was not written"
                        );
                        canterlot_proto::worker::v1::record_body::Body::SecretFailed(
                            crate::secret::failed_fact(&request, failure),
                        )
                    }
                };
                self.store
                    .call(move |slot| {
                        store_mut(slot)?.append_cj_fact(body)?;
                        Ok(())
                    })
                    .await?;
                *self.dirty = true;
            }
            Some(Down::CjAck(ack)) => {
                if ack.journal_id != self.journal_id {
                    return Err(WorkerError::Protocol);
                }
                if ack.up_to_seq <= *self.received_ack {
                    self.ignored("cj_ack_stale");
                    return Ok(());
                }
                // Накопительная квитанция после переподключения может
                // опередить отправку на новом потоке. Уже выданный диапазон
                // заведомо записан, иначе нужен свежий конец именно этого CJ.
                if ack.up_to_seq >= *self.next_seq {
                    let cursor = self
                        .store
                        .call(|slot| Ok(store_mut(slot)?.cj_cursor()?))
                        .await?;
                    if cursor.journal_id != self.journal_id || ack.up_to_seq > cursor.last_seq {
                        return Err(WorkerError::Protocol);
                    }
                }
                let after = ack.up_to_seq.checked_add(1).ok_or(WorkerError::Protocol)?;
                *self.store_ack = Some(ack.up_to_seq);
                *self.next_seq = (*self.next_seq).max(after);
                while self
                    .pending_batches
                    .front()
                    .is_some_and(|p| ack.up_to_seq >= p.seq)
                {
                    self.pending_batches.pop_front();
                }
                *self.received_ack = ack.up_to_seq;
                for pending in self.pending_batches.iter_mut() {
                    pending.deadline = None;
                    pending.retried = false;
                }
                if let Some(head) = self.pending_batches.front_mut() {
                    head.reset(self.config.timers.range_ack);
                }
                *self.range_outbound = None;
                if self
                    .ready_batch
                    .as_ref()
                    .is_some_and(|(m, _)| batch_first(m) < *self.next_seq)
                {
                    *self.ready_batch = None;
                }
                *self.dirty = true;
                tracing::debug!(up_to_seq = ack.up_to_seq, "journal acknowledged");
            }
            Some(Down::HeartbeatAck(ack)) => {
                if self
                    .pending_heartbeat
                    .as_ref()
                    .is_some_and(|p| ack.seq == p.seq)
                {
                    #[cfg(feature = "fault-injection")]
                    self.probe.ack(ack.seq);
                    *self.pending_heartbeat = None;
                    *self.heartbeat_outbound = None;
                    // Повтор ждёт следующего подтверждённого пульса, чтобы
                    // занятый профиль не задерживал остановку и другие команды.
                    *self.native_retry_due |= self.native_go_enabled;
                    tracing::debug!(seq = ack.seq, "heartbeat acknowledged");
                } else {
                    self.ignored("heartbeat_stale");
                }
            }
            // Каталог исполнения: только на согласованном соединении
            // после сверки, в точной форме и через актор живого
            // исполнения. Срок отсчитывается от приёма запроса.
            Some(Down::RequestSessionCatalog(request)) => {
                let catalog_enabled = match request.harness.as_str() {
                    "codex" => self.session_catalog_enabled,
                    "pi" => self.session_catalog_pi_enabled,
                    "opencode" => self.session_catalog_opencode_enabled,
                    _ => false,
                };
                if !catalog_enabled || !self.reconciled {
                    self.ignored("session_catalog_disabled");
                } else if !valid_session_catalog_request(&request) {
                    tracing::debug!(
                        kind = "session_catalog_dropped",
                        "malformed session catalog request dropped"
                    );
                } else if self.catalog_operations.len() + self.catalog_outbound.len()
                    >= MAX_SESSION_CATALOGS_PER_MACHINE
                {
                    // Предел машины покрывает и ожидания, и готовые,
                    // ещё не отправленные ответы: лишнее получает
                    // отказ, не занимая успешный слот.
                    let deadline = crate::exec::session_catalog_deadline(SESSION_CATALOG_WAIT);
                    push_catalog_outbound(
                        self.catalog_busy,
                        None,
                        deadline,
                        crate::adapter::session_catalog_refusal(
                            request,
                            SessionCatalogStatus::Busy,
                        ),
                    );
                } else {
                    let deadline = crate::exec::session_catalog_deadline(SESSION_CATALOG_WAIT);
                    // Привязка снимается синхронно здесь, до любого
                    // ленивого будущего: замена соединения после
                    // приёма не должна достать запрос новому.
                    let manager = self.manager;
                    if let Some(binding) = manager.session_catalog_binding(&request) {
                        let future = {
                            let request = request.clone();
                            async move {
                                let reply = manager
                                    .request_session_catalog(request, binding, deadline)
                                    .await;
                                (binding, deadline, reply)
                            }
                        };
                        if !push_session_catalog(self.catalog_operations, Box::pin(future)) {
                            tracing::debug!(
                                kind = "session_catalog_dropped",
                                "session catalog operation limit reached"
                            );
                        }
                    } else if Instant::now() < deadline {
                        push_catalog_outbound(
                            self.catalog_outbound,
                            None,
                            deadline,
                            crate::adapter::session_catalog_refusal(
                                request,
                                SessionCatalogStatus::Unavailable,
                            ),
                        );
                    }
                }
            }
            Some(Down::PollLimits(_)) => self.ignored("poll_limits_disabled"),
            Some(Down::GoLegacyDrain(_)) => self.ignored("go_legacy_drain_disabled"),
            Some(Down::LimitsSnapshot(_)) => self.ignored("limits_snapshot_disabled"),
            Some(Down::SuggestWorkdirs(_)) => self.ignored("suggest_workdirs_disabled"),
            Some(Down::ListClaudeHistories(_)) => self.ignored("list_claude_histories_disabled"),
            Some(Down::ReadOwner(_)) => self.ignored("read_owner_disabled"),
            Some(Down::WriteOwner(_)) => self.ignored("write_owner_disabled"),
            Some(Down::ProjectInstructions(_)) => self.ignored("project_instructions_disabled"),
            Some(Down::RequestMcpServers(_)) => self.ignored("request_mcp_servers_disabled"),
            Some(Down::OpencodeCatalogSetting(_)) => {
                self.ignored("opencode_catalog_setting_disabled")
            }
            Some(Down::RequestOpencodeCatalog(_)) => {
                self.ignored("request_opencode_catalog_disabled")
            }
            Some(Down::RequestOpencodeLogin(_)) => self.ignored("request_opencode_login_disabled"),
            Some(Down::CancelOpencodeLogin(_)) => self.ignored("cancel_opencode_login_disabled"),
            Some(Down::McpConfig(_)) => self.ignored("mcp_config_disabled"),
            Some(Down::ProbePath(_)) => self.ignored("probe_path_disabled"),
            Some(Down::SchedulePrecheck(_)) => self.ignored("schedule_precheck_disabled"),
            Some(Down::RunnersAssigned(_)) => self.ignored("runners_assigned_disabled"),
            Some(Down::RunnerToken(_)) => self.ignored("runner_token_disabled"),
            Some(Down::OwnerJobAccepted(_)) => self.ignored("owner_job_accepted_disabled"),
            Some(Down::OwnerJobRefused(_)) => self.ignored("owner_job_refused_disabled"),
            Some(Down::RunnerTokenRefused(_)) => self.ignored("runner_token_refused_disabled"),
            Some(Down::SecretDeliver(_)) => self.ignored("secret_deliver_disabled"),
            Some(Down::HelloReply(_)) | None => return Err(WorkerError::Protocol),
        }
        Ok(())
    }
}
