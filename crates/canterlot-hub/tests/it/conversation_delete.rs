use crate::support::task9 as support;

use std::collections::{BTreeMap, BTreeSet};

use axum::http::Method;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_hub::{
    delivery::{ContentBlock, SubmitInput, submit_input},
    events::{self, NewEvent, Scope},
    executions,
    ingest::{Ingest, IngestOutcome, JournalKind},
    machines,
    model::ExecutionState,
    session_tools::{self, Caller, ToolContext, settle::SettleConfig},
    testkit::{self, TestResponse},
};
use canterlot_proto::worker::v1::*;
use prost::Message as _;
use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

/// Разговор со строками во всех таблицах, которые на него ссылаются.
struct Seeded {
    conversation: Uuid,
    execution: Uuid,
    journal: Uuid,
    command: Uuid,
    /// Команда ввода на машине: её квитанция может прийти после удаления.
    stored_command: Uuid,
    attachments: Vec<Uuid>,
    media: Uuid,
    /// Задача на месте переживает удалённый разговор; это не id из `scheduled_jobs`.
    in_place_job: Uuid,
    /// Всё, по чему строку можно связать с разговором.
    needles: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WithdrawnStart {
    job: Uuid,
    command: Uuid,
    round: i64,
}

async fn exec(pool: &PgPool, sql: &'static str, ids: &[Uuid]) {
    let mut query = sqlx::query(sql);
    for id in ids {
        query = query.bind(*id);
    }
    query.execute(pool).await.unwrap();
}

fn native_task_brief(conversation: Uuid) -> String {
    format!("Синтетическое задание {conversation}")
}

async fn seed_native_start(
    f: &Fixture,
    conversation: Uuid,
    machine: Uuid,
) -> impl IntoIterator<Item = String> {
    let ids = std::array::from_fn(|_| Uuid::now_v7());
    let [
        execution,
        command,
        operation,
        epoch,
        confirmation,
        profile,
        revision,
        source_profile,
        source_revision,
        approval,
        restore,
        control,
        incarnation,
        issuance,
        ready_request,
        receipt_journal,
    ] = ids;
    let binding = GoNativeExecutionBinding {
        profile_name: "seed-native-profile".into(),
        harness: "opencode".into(),
        native_profile_id: profile.to_string(),
        native_revision: revision.to_string(),
        usage_source: "seed-native-source".into(),
        source_profile_id: source_profile.to_string(),
        source_binding_revision: source_revision.to_string(),
        account_revision: 1,
        pair_generation: 1,
        approval_request_id: approval.to_string(),
        restore_generation: restore.to_string(),
        target_machine_id: machine.to_string(),
        model: "opencode-go/seed-model".into(),
        pricing: GoPricing::Free as i32,
    };
    let start = GoNativeStart {
        start: Some(StartExecution {
            conversation_id: conversation.to_string(),
            harness: binding.harness.clone(),
            model: binding.model.clone(),
            workdir: "/tmp/synthetic".into(),
            ..Default::default()
        }),
        binding: Some(binding.clone()),
    };
    assert!(canterlot_proto::go_native_execution::valid_start(&start));
    let payload = STANDARD.encode(
        Command {
            command_id: command.to_string(),
            execution_id: execution.to_string(),
            execution_generation: 2,
            dispatch_attempt: 1,
            kind: Some(command::Kind::GoNativeStart(start)),
        }
        .encode_to_vec(),
    );

    // Остановленное нативное исполнение предшествует привязке Go v1.
    exec(
        &f.pool,
        "insert into executions(id,conversation_id,generation,state,outcome)
         values($1,$2,2,'stopped','user_stop')",
        &[execution, conversation],
    )
    .await;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,
                              kind,payload,delivery_state,dispatch_attempt)
         values($1,$2,$3,$4,2,'go_native_start',$5,'native_reserved',1)",
    )
    .bind(command)
    .bind(machine)
    .bind(conversation)
    .bind(execution)
    .bind(json!({"native_command": &payload}))
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_native_reservations
           (command_id,owner_id,operation_id,conversation_id,execution_id,execution_generation,
            machine_id,harness,binding,activation_epoch,confirmation_id,provenance,start_anchor)
         values($1,$2,$3,$4,$5,2,$6,'opencode',$7,$8,$9,$10,true)",
    )
    .bind(command)
    .bind(f.owner)
    .bind(operation)
    .bind(conversation)
    .bind(execution)
    .bind(machine)
    .bind(binding.encode_to_vec())
    .bind(epoch)
    .bind(confirmation)
    .bind(json!({
        "control": control, "incarnation": incarnation, "attempt_floor": 0,
        "checked_at": "2026-01-01T00:00:00Z", "measurement": null,
    }))
    .execute(&f.pool)
    .await
    .unwrap();

    exec(
        &f.pool,
        "insert into go_native_transfer_intents
            (command_id,issuance_id,dispatch_attempt,connection_id,control_incarnation,
             report_generation,restore_generation,source_profile_id)
         values($1,$2,1,$3,$4,18446744073709551615,$5,$6)",
        &[
            command,
            issuance,
            control,
            incarnation,
            restore,
            source_profile,
        ],
    )
    .await;

    sqlx::query(
        "insert into go_native_delegate_tasks
                (conversation_id,start_command_id,data_key,deadline,chain_depth,brief)
         values($1,$2,$3,clock_timestamp()+interval '1 minute',1,$4)",
    )
    .bind(conversation)
    .bind(command)
    .bind(Uuid::now_v7())
    .bind(native_task_brief(conversation))
    .execute(&f.pool)
    .await
    .unwrap();

    // Синтетическая связь с исходным запросом Ready нужна только для обхода
    // внешних ключей. В реальной выдаче проба относится к Input, а не к Start.
    exec(
        &f.pool,
        "insert into go_native_input_probes(issuance_id,request_id,format_version,proof_version)
         values($1,$2,1,null)",
        &[issuance, ready_request],
    )
    .await;

    exec(
        &f.pool,
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         values($1,'stored',$2,1)",
        &[command, receipt_journal],
    )
    .await;

    exec(
        &f.pool,
        "insert into go_native_input_facts(command_id,fact,journal_id,seq)
         values($1,'accepted',$2,1)",
        &[command, receipt_journal],
    )
    .await;

    exec(
        &f.pool,
        "insert into go_native_screened_records(command_id,journal_id,seq,class,outcome)
         values($1,$2,2,'stored','ignored'),($1,$2,2,'stored','disputed')",
        &[command, receipt_journal],
    )
    .await;

    let observation = Uuid::now_v7();
    exec(
        &f.pool,
        "insert into go_native_input_observations
           (issuance_id,observation_id,receipt,cj_through,cj_head,sj_head)
         values($1,$2,'absent',1,1,3)",
        &[issuance, observation],
    )
    .await;

    ids.into_iter()
        .chain([observation])
        .map(|id| id.to_string())
        .chain([payload])
}

async fn seed_everything(
    f: &Fixture,
    conversation: Uuid,
    machine: Uuid,
    group: Uuid,
    with_native_start: bool,
) -> Seeded {
    let (pool, owner) = (&f.pool, f.owner);
    let (execution, journal, command, stored_command) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    let (cancel, input, retry, block, child, request, job, media, compaction) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    exec(
        pool,
        "insert into conversation_derived(conversation_id) values($1) on conflict do nothing",
        &[conversation],
    )
    .await;
    // Происхождение обычного корня Codex multiple-choice: строка удаляется вместе с разговором.
    exec(
        pool,
        "insert into codex_multiple_choice_roots(conversation_id,owner_id,machine_id)
         values($1,$2,$3)",
        &[conversation, owner, machine],
    )
    .await;
    exec(
        pool,
        "insert into failure_push_episodes(conversation_id,episode,read_seq)
         values($1,'seed:failed',0)",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into executions(id,conversation_id,generation,state,outcome,native_conversation_id)
         values($1,$2,1,'stopped','user_stop','native-'||$2::text)",
        &[execution, conversation],
    )
    .await;
    // Привязка защищённой копии принадлежит ребёнку: очистка уносит её вместе с ним.
    exec(
        pool,
        "insert into guarded_copy_bindings(child_conversation_id,purpose,owner_id,machine_id,\
           source_conversation_id,harness,expected_execution_id,expected_generation,\
           accepting_execution_id,accepting_generation,boundary_input_id,boundary_command_id,\
           boundary_dispatch_attempt,boundary_input_seq,boundary_feed_seq,worker_cut_key,\
           visible_prefix_input_count,policy_model,policy_effort,policy_permission_mode,\
           policy_instruction_profile,workdir_digest,policy_digest,recipe_digest,policy_settings_rev) \
         values($1,'branch',$2,$3,$4,'pi',$5,1,$5,1,$6,$7,1,1,1,'c2:'||repeat('1',64),1,\
           'm','e','owner','owner',repeat('0',64),repeat('0',64),repeat('0',64),0)",
        &[
            conversation,
            owner,
            machine,
            Uuid::now_v7(),
            execution,
            input,
            command,
        ],
    )
    .await;
    exec(
        pool,
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'deliver_input','{}','completed')",
        &[command, machine, conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,1,'deliver_input','{}','stored_on_machine')",
        &[stored_command, machine, conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,target_command_id)
         values($1,$2,$3,$4,1,'cancel_input','{}','completed',$5)",
        &[cancel, machine, conversation, execution, command],
    )
    .await;
    exec(
        pool,
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at)
         values($1,$2,$3,1,'seed-input','[]','accepted',$4,now())",
        &[input, conversation, owner, command],
    )
    .await;
    exec(
        pool,
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at,retry_of)
         values($1,$2,$3,2,'seed-retry','[]','on_machine',$4,now(),$5)",
        &[retry, conversation, owner, stored_command, input],
    )
    .await;
    exec(
        pool,
        "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut)
         values($1,$2,$3,'claude_code','native','cut')",
        &[input, command, execution],
    )
    .await;
    // Именованная привязка Go и назначение хода: обе цепочки внешних ключей
    // уходят в разговор и должны исчезнуть вместе с ним.
    let go_profile = Uuid::from_u128(0x4571_0000_0000_7000_8000_0000_0000_0001);
    let go_revision = Uuid::from_u128(0x4571_0000_0000_7000_8000_0000_0000_0002);
    exec(
        pool,
        "update conversations set harness='opencode' where id=$1",
        &[conversation],
    )
    .await;
    let mut native_needles = Vec::new();
    if with_native_start {
        native_needles.extend(seed_native_start(f, conversation, machine).await);
    }
    exec(
        pool,
        "insert into go_chat_bindings
           (conversation_id,owner_id,machine_id,harness,account,profile_id,
            current_binding_revision,last_account_revision,last_catalog_generation)
         values($1,$2,$3,'opencode','seed-account',$4,$5,1,1)",
        &[conversation, owner, machine, go_profile, go_revision],
    )
    .await;
    exec(
        pool,
        "insert into go_execution_bindings
           (execution_id,conversation_id,execution_generation,machine_id,harness,account,
            profile_id,binding_revision,account_revision,catalog_generation,model,pricing)
         values($1,$2,1,$3,'opencode','seed-account',$4,$5,1,1,'seed-model','free')",
        &[execution, conversation, machine, go_profile, go_revision],
    )
    .await;
    for bound_command in [command, stored_command] {
        exec(
            pool,
            "insert into go_command_bindings
               (command_id,conversation_id,execution_id,execution_generation,machine_id,
                harness,account,profile_id,binding_revision,account_revision,
                catalog_generation,model,pricing,kind)
             values($1,$2,$3,1,$4,'opencode','seed-account',$5,$6,1,1,'seed-model','free','go_input')",
            &[bound_command, conversation, execution, machine, go_profile, go_revision],
        )
        .await;
    }
    exec(
        pool,
        "insert into quota_turn_assignments
           (turn_id,owner_id,conversation_id,harness,subscription,account,billing,state)
         values($1,$2,$3,'opencode','opencode','seed-account','free','assigned')",
        &[command, owner, conversation],
    )
    .await;
    let go_approval = Uuid::now_v7();
    exec(
        pool,
        "insert into go_explicit_approvals
           (approval_id,owner_id,operation_key,requested_by_conversation_id,
            target_conversation_id,machine_id,harness,account,profile_id,
            binding_revision,account_revision,catalog_generation,model,pricing,
            state,requested_at,decided_at,updated_at)
         values($1,$2,'seed-approval-'||$3::text,$3,$3,$4,'opencode','seed-account',$5,$6,1,1,'seed-model',
                'free','granted',now(),now(),now())",
        &[
            go_approval,
            owner,
            conversation,
            machine,
            go_profile,
            go_revision,
        ],
    )
    .await;
    for bound_command in [command, stored_command] {
        exec(
            pool,
            "insert into go_command_policies
               (command_id,owner_id,conversation_id,actor,origin,intent,approval_id)
             values($1,$2,$3,'owner','continuation','explicit',$4)",
            &[bound_command, owner, conversation, go_approval],
        )
        .await;
    }
    let linked = f
        .ready_in(conversation, "a.txt", "text/plain", &content(64, 1))
        .await;
    let scheduled = f
        .ready_in(conversation, "b.txt", "text/plain", &content(64, 2))
        .await;
    exec(
        pool,
        "insert into input_attachments(input_id,attachment_id,position) values($1,$2,0)",
        &[input, linked],
    )
    .await;
    exec(
        pool,
        "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,input_command_id)
         values($1,$2,$3,'text','final',1,$4)",
        &[block, execution, conversation, command],
    )
    .await;
    exec(
        pool,
        "insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,input_command_id,parent_block_id)
         values($1,$2,$3,'text','final',1,$4,$5)",
        &[child, execution, conversation, command, block],
    )
    .await;
    exec(
        pool,
        "insert into block_chunks(block_id,seq,text) values($1,1,'chunk')",
        &[block],
    )
    .await;
    exec(
        pool,
        "insert into bookmarks(id,owner_id,conversation_id,target_kind,target_id)
         values($1,$2,$3,'block',$4)",
        &[Uuid::now_v7(), owner, conversation, block],
    )
    .await;
    exec(
        pool,
        "insert into block_media(id,execution_id,conversation_id,block_id,mime,size_bytes,sha256)
         values($1,$2,$3,$4,'image/png',1,repeat('a',64))",
        &[media, execution, conversation, block],
    )
    .await;
    exec(
        pool,
        "insert into block_files(id,execution_id,conversation_id,block_id,attachment_id,name,mime,size_bytes,sha256,title,note)
         values($1,$2,$3,$4,$5,'a.txt','text/plain',1,repeat('a',64),'','')",
        &[Uuid::now_v7(), execution, conversation, block, linked],
    )
    .await;
    let path = f.blob_path(media);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"x").unwrap();
    exec(
        pool,
        "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload)
         values($1,$2,$3,1,'permission','native-request','closed_without_decision','{}')",
        &[request, conversation, execution],
    )
    .await;
    // Закрепление постоянных прав явного аккаунта уходит каскадом вместе с запросом.
    exec(
        pool,
        "insert into go_request_permission_pins
           (request_id,owner_id,account,auto_epoch,delegate_epoch)
         values($1,$2,'seed-account',null,0)",
        &[request, owner],
    )
    .await;
    // Доказательства настроек и приватное основание предложения привязаны к разговору,
    // исполнению и запросу; удаление разговора должно унести все три строки.
    let proof_token = format!("seed-proof-{conversation}");
    sqlx::query(
        "insert into settings_read_proofs
           (token,owner_id,conversation_id,execution_id,machine_id,setting_kind,resource_id,
            role_fingerprint,access_fingerprint,projection_hash,visible_revision,basis_hash,
            basis,issued_at,expires_at)
         values($1,$2,$3,$4,$5,'setting:hibernate',$6,$7,$8,$9,1,$10,$11,now(),
                now()+interval '1 day')",
    )
    .bind(&proof_token)
    .bind(owner)
    .bind(conversation)
    .bind(execution)
    .bind(machine)
    .bind(execution)
    .bind(format!("role-{conversation}"))
    .bind(format!("access-{conversation}"))
    .bind(format!("projection-{conversation}"))
    .bind(format!("basis-hash-{conversation}"))
    .bind(sqlx::types::Json(json!({
        "seed": "proof",
        "conversation": conversation,
    })))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into settings_read_states
           (owner_id,conversation_id,execution_id,setting_kind,resource_id,complete)
         values($1,$2,$3,$4,$5,true)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(execution)
    .bind(format!("seed-{conversation}"))
    .bind(execution)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into settings_proposal_bases
           (request_id,proof_token,owner_id,conversation_id,execution_id,machine_id,
            setting_kind,resource_id,role_fingerprint,access_fingerprint,projection_hash,
            visible_revision,basis_hash,basis)
         values($1,$2,$3,$4,$5,$6,'setting:hibernate',$7,$8,$9,$10,1,$11,$12)",
    )
    .bind(request)
    .bind(&proof_token)
    .bind(owner)
    .bind(conversation)
    .bind(execution)
    .bind(machine)
    .bind(execution)
    .bind(format!("role-{conversation}"))
    .bind(format!("access-{conversation}"))
    .bind(format!("projection-{conversation}"))
    .bind(format!("basis-hash-{conversation}"))
    .bind(sqlx::types::Json(json!({
        "seed": "proposal",
        "conversation": conversation,
    })))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into settings_proposal_operations
           (owner_id,conversation_id,operation_key,intent_hash,request_id,setting_kind,
            resource_id,role_fingerprint,access_fingerprint)
         values($1,$2,$3,$4,$5,'setting:hibernate',$6,$7,$8)",
    )
    .bind(owner)
    .bind(conversation)
    .bind(format!("seed-op-{conversation}"))
    .bind(format!("seed-intent-{conversation}"))
    .bind(request)
    .bind(execution)
    .bind(format!("role-{conversation}"))
    .bind(format!("access-{conversation}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into settings_consent_rejections(request_id,reason)
         values($1,'setting_changed')",
    )
    .bind(request)
    .execute(pool)
    .await
    .unwrap();
    exec(
        pool,
        "insert into runs(input_command_id,execution_id,conversation_id) values($1,$2,$3)",
        &[command, execution, conversation],
    )
    .await;
    exec(
        pool,
        "insert into run_model_usage(input_command_id,model,agent,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens)
         values($1,'opus','main',1,1,0,0)",
        &[command],
    )
    .await;
    exec(
        pool,
        "insert into conversation_usage_rollup(parent_id,source_id,turns,models)
         values($1,$2,1,'[{\"model\":\"opus\",\"input_tokens\":1,\"output_tokens\":1,\"cache_read_tokens\":0,\"cache_write_tokens\":0}]')",
        &[conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into agent_todos(conversation_id,generation,source_revision,revision,items,omitted)
         values($1,1,1,1,'[]',0)",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into background_tasks(conversation_id,task_id,execution_id,generation,source_revision,kind,description,state,started_at)
         values($1,'a1',$1,1,1,'agent','','running',now())",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into prompt_suggestions(conversation_id,execution_id,generation,text)
         values($1,$2,1,'next')",
        &[conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into suggestion_attempts
             (id,owner_id,conversation_id,harness,input_command_id,execution_id,
              execution_generation,dispatch_attempt,consent_revision,provider,
              account_binding,model,state,reserved_at,expires_at,granted_at)
         values($1,$2,$3,'pi',$4,$5,1,1,1,'synthetic-provider','synthetic-account',
                'synthetic-model','granted',now(),now()+interval '1 minute',now())",
        &[Uuid::now_v7(), owner, conversation, command, execution],
    )
    .await;
    exec(
        pool,
        "insert into conversation_goals(conversation_id,generation,objective,status)
         values($1,1,'goal-' || $1::text,'active')",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into compactions(id,conversation_id,execution_id,trigger,pre_tokens,ok,created_seq,finished_at)
         values($1,$2,$3,'auto',1,true,1,now())",
        &[compaction, conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into model_changes(id,conversation_id,execution_id,previous,resolved,direction,created_seq,created_at)
         values($1,$2,$3,'claude-opus-5-5','claude-opus-4-8','downgrade',2,now())",
        &[Uuid::now_v7(), conversation, execution],
    )
    .await;
    exec(
        pool,
        "insert into conversation_branches(conversation_id,id,source_title,input_id,base_source,excerpt,created_seq,created_at)
         values($1,$2,'t',$3,'current_head','',3,now())",
        &[conversation, Uuid::now_v7(), Uuid::now_v7()],
    )
    .await;
    exec(
        pool,
        "insert into conversation_rewinds(id,conversation_id,input_id,cut_input_id,from_seq,
           fence_generation,excerpt,restore_text,state,created_seq)
         values($2,$1,$3,$3,1,1,'секретный отрывок','секретный текст','seeded',4)",
        &[conversation, Uuid::now_v7(), Uuid::now_v7()],
    )
    .await;
    exec(
        pool,
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'message',$2,$3,now()+interval '1 day','{}')",
        &[job, owner, conversation],
    )
    .await;
    exec(
        pool,
        "insert into alarms(id,owner_id,conversation_id,created_by,kind,fire_at,call_id)
         values($1,$2,$3,'agent','at',now()+interval '1 hour',$4)",
        &[Uuid::now_v7(), owner, conversation, Uuid::now_v7()],
    )
    .await;
    // Доставленный секрет: при удалении строка исчезает, а обязательство
    // отзыва до её поколения живёт дальше без ссылки на разговор.
    exec(
        pool,
        "insert into secret_requests(id,conversation_id,owner_id,machine_id,name,purpose,state,generation,path,expires_at)
         values($1,$2,$3,$4,'Ключ','проверка','delivered',1,'/run/secret',now()+interval '1 hour')",
        &[Uuid::now_v7(), conversation, owner, machine],
    )
    .await;
    exec(
        pool,
        "insert into machine_event_marks(episode_id,kind,conversation_id) values($1,'disk_low',$2)",
        &[Uuid::now_v7(), conversation],
    )
    .await;
    exec(
        pool,
        "insert into owner_pushes(id,conversation_id,kind,dedupe_key,payload,run_at)
         values($1,$2,'waiting',$1::text,'{}',now())",
        &[Uuid::now_v7(), conversation],
    )
    .await;
    exec(
        pool,
        "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before)
         values($1,$2,$3,$4,'{}','rate',now())",
        &[Uuid::now_v7(), owner, conversation, Uuid::now_v7()],
    )
    .await;
    // Задача на месте переживает заказчика: строка остаётся владельцу без ссылки на разговор.
    let in_place_job = Uuid::now_v7();
    exec(
        pool,
        "insert into jobs(id,owner_id,conversation_id,domain,machine_id,workdir,shell,
                          timeout_seconds,state)
         values($1,$2,$3,'personal',$4,'/tmp/w','true',1800,'succeeded')",
        &[in_place_job, owner, conversation, machine],
    )
    .await;
    exec(
        pool,
        "insert into job_wait_reservations(conversation_id,owner_id,fingerprint,state)
         values($1,$2,'seed:'||$1::text,'drained')",
        &[conversation, owner],
    )
    .await;
    exec(
        pool,
        "insert into nudge_rules(conversation_id,owner_id,set_by,set_by_conversation,notify_conversation_id)
         values($1,$2,'agent',$1,$1)",
        &[conversation, owner],
    )
    .await;
    exec(
        pool,
        "insert into nudge_events(id,conversation_id,owner_id,outcome,input_id,signals)
         values($1,$2,$3,'nudged',$4,'{}')",
        &[Uuid::now_v7(), conversation, owner, input],
    )
    .await;
    exec(
        pool,
        "insert into hung_rescues(conversation_id,execution_id,turn_id)
         values($1,$2,$3)",
        &[conversation, execution, Uuid::now_v7()],
    )
    .await;
    // Карточка рутины в ленте разговора уходит вместе с ним; расписание остаётся.
    let schedule = Uuid::now_v7();
    exec(
        pool,
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,next_fire_at)
         values($1,$2,'Рутина','0 9 * * *','UTC','{\"kind\":\"session_report\"}','подсказка',now())",
        &[schedule, owner],
    )
    .await;
    exec(
        pool,
        "insert into routine_reports(id,owner_id,conversation_id,schedule_id,title,state)
         values($1,$2,$3,$4,'Рутина · 01.01','pending')",
        &[Uuid::now_v7(), owner, conversation, schedule],
    )
    .await;
    // Потомок и подписки в обе стороны: после удаления остаются потомок без родителя и ничего больше.
    let delegate = f.conversation().await;
    exec(
        pool,
        "update conversations set parent_conversation_id=$1, spawn_depth=1 where id=$2",
        &[conversation, delegate],
    )
    .await;
    // Доска плана: удаляемый — оркестратор своей задачи (каскад) и исполнитель задачи
    // потомка (связь обнуляется, строка потомка остаётся без ссылки на удалённого).
    exec(
        pool,
        "insert into plan_boards(orchestrator_conversation_id,owner_id,next_number)
         values($1,$2,2),($3,$2,2)",
        &[conversation, owner, delegate],
    )
    .await;
    exec(
        pool,
        "insert into plan_tasks(id,owner_id,orchestrator_conversation_id,number,title,
           executor_conversation_id,state,attempts)
         values($1,$2,$3,1,'task',$4,'in_progress',1),($5,$2,$4,1,'task',$3,'in_progress',1)",
        &[
            Uuid::now_v7(),
            owner,
            conversation,
            delegate,
            Uuid::now_v7(),
        ],
    )
    .await;
    exec(
        pool,
        "insert into plan_reminders(orchestrator_conversation_id,last_digest_at)
         values($1,clock_timestamp())",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into session_subscriptions(id,owner_id,subscriber_id,target_id)
         values($1,$2,$3,$4),($5,$2,$4,$3)",
        &[
            Uuid::now_v7(),
            owner,
            conversation,
            delegate,
            Uuid::now_v7(),
        ],
    )
    .await;
    exec(
        pool,
        "insert into scheduled_job_attachments(job_id,attachment_id) values($1,$2)",
        &[job, scheduled],
    )
    .await;
    // Основание общей квоты: эпизод, назначение выдачи, разрешение резерва и
    // проверка пробуждения — новые таблицы, доходящие до разговора.
    let quota_episode = Uuid::now_v7();
    exec(
        pool,
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,resets_at,config_generation,state)
         values($1,$2,'codex','seed-'||left(replace($3::text,'-',''),32),'quota','weekly',now()+interval '3 days',0,'active')",
        &[quota_episode, owner, conversation],
    )
    .await;
    exec(
        pool,
        "insert into quota_dispatch_assignments(command_id,dispatch_attempt,owner_id,conversation_id,machine_id,execution_id,execution_generation,harness,group_kind,provider_group,physical_account,sent_model,model_evidence,binding_generation,override_revision,config_generation,target_kind,subscription,account,episode_id)
         values($1,1,$2,$3,$4,$5,1,'synthetic','native','','owner','synthetic-large','confirmed',0,null,0,'outside',null,null,$6)",
        &[command, owner, conversation, machine, execution, quota_episode],
    )
    .await;
    exec(
        pool,
        "insert into quota_reserve_grants(id,owner_id,conversation_id,subscription,account,window_kind,episode_id,binding_machine_id,binding_harness,binding_group_kind,binding_provider_group,binding_physical_account,binding_generation,override_revision,config_generation,granted_at,expires_at)
         values($1,$2,$3,'codex','seed-'||left(replace($3::text,'-',''),32),'weekly',$4,$5,'synthetic','native','','owner',0,null,0,now(),now()+interval '3 days')",
        &[Uuid::now_v7(), owner, conversation, quota_episode, machine],
    )
    .await;
    exec(
        pool,
        "insert into quota_wake_rechecks(job_id,owner_id,conversation_id,subscription,account,episode_kind,window_kind,episode_id,binding_machine_id,binding_harness,binding_group_kind,binding_provider_group,binding_physical_account,binding_generation,override_revision,config_generation)
         values($1,$2,$3,'codex','seed-'||left(replace($3::text,'-',''),32),'quota','weekly',$4,$5,'synthetic','native','','owner',0,null,0)",
        &[job, owner, conversation, quota_episode, machine],
    )
    .await;
    exec(
        pool,
        "insert into quota_conversation_state
           (conversation_id,owner_id,hold_generation,effective_key)
         values($1,$2,1,'seed:'||$1::text)",
        &[conversation, owner],
    )
    .await;
    exec(
        pool,
        "insert into go_pi_manual_pauses(conversation_id,account,window_kind,model)
         values($1,'go-fixture','five_hour','opencode-go/fixture-paid')",
        &[conversation],
    )
    .await;
    exec(
        pool,
        "insert into quota_hold_epochs
           (owner_id,conversation_id,reason_key,generation)
         values($1,$2,'seed:'||$2::text,1)",
        &[owner, conversation],
    )
    .await;
    exec(
        pool,
        "insert into quota_wake_epochs
           (job_id,owner_id,conversation_id,reason_key,conversation_generation,hold_generation)
         values($1,$2,$3,'seed:'||$3::text,1,1)",
        &[job, owner, conversation],
    )
    .await;
    exec(
        pool,
        "insert into conversation_group_members(group_id,conversation_id) values($1,$2)",
        &[group, conversation],
    )
    .await;
    exec(
        pool,
        "insert into conversation_group_pins(conversation_id,group_id) values($1,$2)",
        &[conversation, group],
    )
    .await;
    sqlx::query(
        "insert into composer_drafts(conversation_id,owner_id,text,revision,device_id)
         values($1,$2,$3,1,'seed')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(format!("черновик {conversation}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into idempotency_keys(owner_id,key,operation,request_hash,response,conversation_id)
         values($1,$2,'seed',''::bytea,'{}',$3)",
    )
    .bind(owner)
    .bind(format!("seed-{conversation}"))
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    exec(
        pool,
        "insert into limit_snapshots(provider,window_kind,used_permille,observed_at,source,machine_id,execution_id)
         values('claude','weekly',1,now(),'session',$1,$2)",
        &[machine, execution],
    )
    .await;
    exec(
        pool,
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,execution_id)
         values($1,$2,'sj',2,$3)",
        &[machine, journal, execution],
    )
    .await;
    let preset = Uuid::now_v7();
    sqlx::query(
        "insert into instruction_presets(id,owner_id,title,revision,origin,origin_conversation_id)
         values($1,$2,$3,1,'agent',$4)",
    )
    .bind(preset)
    .bind(owner)
    .bind(format!("preset-{preset}"))
    .bind(conversation)
    .execute(pool)
    .await
    .unwrap();
    exec(
        pool,
        "insert into instruction_preset_revisions(preset_id,revision,text,edited_by,edited_conversation_id)
         values($1,1,'text','agent',$2)",
        &[preset, conversation],
    )
    .await;
    let mut conn = pool.acquire().await.unwrap();
    for (scope, kind, payload) in [
        (
            Scope::Conversation { id: conversation },
            "input_queued",
            json!({"input_id": input}),
        ),
        (
            Scope::Conversations { owner_id: owner },
            "conversation_updated",
            json!({"id": conversation, "title": format!("секретный заголовок {conversation}")}),
        ),
        (
            Scope::Conversations { owner_id: owner },
            "state_divergence",
            json!({"execution_id": execution, "reason": "unknown_execution"}),
        ),
    ] {
        events::append(
            &mut conn,
            NewEvent {
                scope,
                kind,
                conversation_id: matches!(scope, Scope::Conversation { .. })
                    .then_some(conversation),
                execution_id: None,
                payload,
                correlation_id: Uuid::now_v7(),
            },
        )
        .await
        .unwrap();
    }
    let needles = [
        conversation,
        execution,
        command,
        stored_command,
        cancel,
        input,
        retry,
        block,
        child,
        request,
        job,
        media,
        compaction,
        linked,
        scheduled,
    ]
    .iter()
    .map(Uuid::to_string)
    .chain([
        format!("native-{conversation}"),
        format!("goal-{conversation}"),
        format!("секретный заголовок {conversation}"),
    ])
    .chain(native_needles)
    .collect();
    Seeded {
        conversation,
        execution,
        journal,
        command,
        stored_command,
        attachments: vec![linked, scheduled],
        media,
        in_place_job,
        needles,
    }
}

/// Синтетический прежний отозванный старт для уже завершённой задачи на месте:
/// отменённый запрет, состав, захваченная попытка, терминальная команда без разговора
/// и точное свидетельство отзыва.
async fn seed_withdrawn_start(f: &Fixture, job: Uuid, round: i64) -> WithdrawnStart {
    let installation_id = f.state.installation.installation_id;
    let restore_generation = f.state.installation.restore_generation;
    let command = Uuid::now_v7();
    let operation = Uuid::now_v7();
    let coordinator = Uuid::now_v7();
    let coordinator_generation = Uuid::now_v7();
    let payload = json!({
        "job_id": job.to_string(),
        "attempt": 1,
        "workdir": "/tmp/w",
        "shell": "true",
        "env": json!([]),
        "timeout_seconds": 1800,
        "lease": "none",
    });
    sqlx::query(
        "insert into commands
           (id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,
            delivery_state,dispatch_attempt,proven_unsent_through,dispatch_claimed_at,
            stored_at,machine_stored_at_ms,completed_at,last_status,last_status_rank,result)
         values ($1,$2,null,null,null,'start_inplace_job',$3,'completed',0,0,null,null,null,
                 clock_timestamp(),'withdrawn_before_delivery',3,
                 jsonb_build_object('status','withdrawn_before_delivery'))",
    )
    .bind(command)
    .bind(f.machine)
    .bind(payload)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into maintenance_fences
           (installation_id,round,operation_id,coordinator_id,coordinator_generation,
            restore_generation,carrier_id,scope_digest,state,handoff,reason,abort_reason,
            aborted_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,'aborted','none',
                 'seeded prior withdrawal','seeded before handoff',clock_timestamp())",
    )
    .bind(installation_id)
    .bind(round)
    .bind(operation)
    .bind(coordinator)
    .bind(coordinator_generation)
    .bind(restore_generation)
    .bind(f.machine)
    .bind(vec![0u8; 32])
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into maintenance_fence_members
           (installation_id,round,machine_id,role,admission_generation)
         values ($1,$2,$3,'carrier',0)",
    )
    .bind(installation_id)
    .bind(round)
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into maintenance_fence_attempts
           (installation_id,round,job_id,attempt,machine_id,carrier_id,job_state_snapshot,
            issue_kind,command_id,command_dispatch_attempt,command_kind,
            command_delivery_state,command_claimed_at)
         values ($1,$2,$3,1,$4,null,'dispatched','pending_undelivered_start',$5,0,
                 'start_inplace_job','pending',null)",
    )
    .bind(installation_id)
    .bind(round)
    .bind(job)
    .bind(f.machine)
    .bind(command)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into maintenance_fence_withdrawals
           (command_id,installation_id,round,operation_id,coordinator_id,
            coordinator_generation,job_id,attempt,machine_id,command_dispatch_attempt,
            reason,withdrawn_at)
         values ($1,$2,$3,$4,$5,$6,$7,1,$8,0,'proven unsent',clock_timestamp())",
    )
    .bind(command)
    .bind(installation_id)
    .bind(round)
    .bind(operation)
    .bind(coordinator)
    .bind(coordinator_generation)
    .bind(job)
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    WithdrawnStart {
        job,
        command,
        round,
    }
}

async fn withdrawn_start_mentions(pool: &PgPool, command: Uuid) -> BTreeMap<String, Vec<String>> {
    let rows = mentions(pool, &[command.to_string()]).await;
    let keys: Vec<&str> = rows.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "commands",
            "maintenance_fence_attempts",
            "maintenance_fence_withdrawals"
        ],
        "exact withdrawn start rows: {rows:?}"
    );
    for table in [
        "commands",
        "maintenance_fence_attempts",
        "maintenance_fence_withdrawals",
    ] {
        assert_eq!(rows[table].len(), 1, "{table}: {rows:?}");
    }
    rows
}

async fn assert_withdrawn_start_links(
    f: &Fixture,
    withdrawal: &WithdrawnStart,
    expected_conversation: Option<Uuid>,
    expected_job: Uuid,
) {
    assert_eq!(withdrawal.job, expected_job);
    let (conversation_id, state, owner, machine, attempt): (Option<Uuid>, String, Uuid, Uuid, i32) =
        sqlx::query_as(
            "select conversation_id, state, owner_id, machine_id, attempt
           from jobs where id=$1",
        )
        .bind(withdrawal.job)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(conversation_id, expected_conversation);
    assert_eq!(state, "succeeded");
    assert_eq!(owner, f.owner);
    assert_eq!(machine, f.machine);
    assert_eq!(attempt, 1);

    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(withdrawal.command)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        payload,
        json!({
            "job_id": withdrawal.job.to_string(),
            "attempt": 1,
            "workdir": "/tmp/w",
            "shell": "true",
            "env": json!([]),
            "timeout_seconds": 1800,
            "lease": "none",
        })
    );
    let linked: i64 = sqlx::query_scalar(
        "select count(*)
           from maintenance_fence_withdrawals w
           join maintenance_fences f
             on f.installation_id=w.installation_id and f.round=w.round
           join maintenance_fence_members m
             on m.installation_id=w.installation_id and m.round=w.round
            and m.machine_id=w.machine_id
           join maintenance_fence_attempts a
             on a.installation_id=w.installation_id and a.round=w.round
            and a.job_id=w.job_id and a.attempt=w.attempt
           join commands c on c.id=w.command_id
          where w.command_id=$1 and w.job_id=$2 and w.attempt=1
            and w.machine_id=$3 and w.round=$4 and w.command_dispatch_attempt=0
            and f.state='aborted' and f.handoff='none'
            and m.role='carrier' and m.admission_generation=0
            and a.command_id=w.command_id
            and a.issue_kind='pending_undelivered_start'
            and a.job_state_snapshot='dispatched'
            and a.command_dispatch_attempt=0
            and a.command_kind='start_inplace_job'
            and a.command_delivery_state='pending'
            and a.command_claimed_at is null
            and c.machine_id=w.machine_id and c.kind='start_inplace_job'
            and c.delivery_state='completed'
            and c.last_status='withdrawn_before_delivery'
            and c.last_status_rank=3
            and c.result->>'status'='withdrawn_before_delivery'
            and c.payload->>'job_id'=w.job_id::text
            and c.payload->>'attempt'='1'
            and c.conversation_id is null and c.execution_id is null
            and c.execution_generation is null and c.target_command_id is null",
    )
    .bind(withdrawal.command)
    .bind(withdrawal.job)
    .bind(f.machine)
    .bind(withdrawal.round)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(linked, 1, "{withdrawal:?}");
}

async fn tables(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "select tablename::text from pg_tables
         where schemaname='public' and tablename <> '_sqlx_migrations' order by 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Таблицы, из которых цепочка внешних ключей приводит к conversations.
async fn fk_chain(pool: &PgPool) -> BTreeSet<String> {
    sqlx::query_scalar::<_, String>(
        "with recursive refs(tbl) as (
            select 'conversations'::regclass
            union
            select c.conrelid::regclass from pg_constraint c
              join refs r on c.confrelid = r.tbl where c.contype = 'f'
         ) select tbl::text from refs",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

/// Строки таблиц, текст которых содержит любой из идентификаторов.
async fn mentions(pool: &PgPool, needles: &[String]) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::new();
    for table in tables(pool).await {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"select t::text from "{table}" t
               where exists(select 1 from unnest($1::text[]) n where t::text like '%'||n||'%')
               order by 1"#
        )))
        .bind(needles)
        .fetch_all(pool)
        .await
        .unwrap();
        if !rows.is_empty() {
            found.insert(table, rows);
        }
    }
    found
}

async fn group(f: &Fixture) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into conversation_groups(id,owner_id,name) values($1,$2,'группа')")
        .bind(id)
        .bind(f.owner)
        .execute(&f.pool)
        .await
        .unwrap();
    id
}

async fn trash(f: &Fixture, id: Uuid, key: &str) -> TestResponse {
    f.client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{id}"),
            Some(key),
            None,
        )
        .await
}

async fn purge(f: &Fixture, id: Uuid, key: &str) -> TestResponse {
    f.client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{id}/trash"),
            Some(key),
            None,
        )
        .await
}

/// Старое окончательное удаление: HTTP теперь сначала прячет сессию, поэтому тесты
/// прежнего пути проходят через корзину и сразу окончательную уборку.
async fn delete(f: &Fixture, id: Uuid, key: &str) -> TestResponse {
    let response = trash(f, id, key).await;
    if response.status != 204 {
        return response;
    }
    let purged = purge(f, id, &format!("purge-{key}")).await;
    if purged.status != 204 {
        return purged;
    }
    response
}

fn code(response: &TestResponse) -> String {
    response.json::<Value>()["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn live_in(f: &Fixture, conversation: Uuid, state: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into executions(id,conversation_id,generation,state) values($1,$2,9,$3)")
        .bind(id)
        .bind(conversation)
        .bind(state)
        .execute(&f.pool)
        .await
        .unwrap();
    id
}

async fn delete_leaves_no_row_in_any_table_that_references_the_conversation(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let groups = group(&f).await;
    let victim = seed_everything(&f, f.conversation, f.machine, groups, true).await;
    let other = f.conversation().await;
    let bystander = seed_everything(&f, other, f.machine, groups, true).await;
    let victim_withdrawn = seed_withdrawn_start(&f, victim.in_place_job, 10_001).await;
    let bystander_withdrawn = seed_withdrawn_start(&f, bystander.in_place_job, 10_002).await;
    let victim_withdrawn_before = withdrawn_start_mentions(&f.pool, victim_withdrawn.command).await;
    let bystander_withdrawn_before =
        withdrawn_start_mentions(&f.pool, bystander_withdrawn.command).await;
    assert_withdrawn_start_links(
        &f,
        &victim_withdrawn,
        Some(victim.conversation),
        victim.in_place_job,
    )
    .await;
    assert_withdrawn_start_links(
        &f,
        &bystander_withdrawn,
        Some(bystander.conversation),
        bystander.in_place_job,
    )
    .await;

    let mut coverage_needles = victim.needles.clone();
    coverage_needles.push(victim_withdrawn.command.to_string());
    let seeded = mentions(&f.pool, &coverage_needles).await;
    for table in fk_chain(&f.pool).await {
        if matches!(table.as_str(), "instruction_preset_revisions") {
            continue;
        }
        assert!(
            seeded.contains_key(&table),
            "seed misses {table}: the test must cover every table reaching conversations"
        );
    }
    let revisions: i64 = sqlx::query_scalar(
        "select count(*) from instruction_preset_revisions where edited_conversation_id=$1",
    )
    .bind(victim.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(revisions, 1);
    let untouched = mentions(&f.pool, &bystander.needles).await;
    assert_eq!(seeded["job_wait_reservations"].len(), 1);
    assert_eq!(untouched["job_wait_reservations"].len(), 1);
    for (conversation, rows) in [
        (victim.conversation, &seeded),
        (bystander.conversation, &untouched),
    ] {
        let tasks = &rows["go_native_delegate_tasks"];
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].contains(&native_task_brief(conversation)));
        assert_eq!(rows["settings_read_proofs"].len(), 1);
        assert_eq!(rows["settings_read_states"].len(), 1);
        assert_eq!(rows["settings_proposal_bases"].len(), 1);
        assert_eq!(rows["settings_proposal_operations"].len(), 1);
        assert_eq!(rows["settings_consent_rejections"].len(), 1);
    }
    for rows in [&seeded, &untouched] {
        assert_eq!(rows["go_native_input_probes"].len(), 1);
        assert_eq!(rows["go_native_input_observations"].len(), 1);
        assert_eq!(rows["go_native_screened_records"].len(), 2);
    }

    let response = delete(&f, victim.conversation, "delete-1").await;
    assert_eq!(response.status, 204, "{:?}", response.body);

    let mut left = mentions(&f.pool, &victim.needles).await;
    let tombstones = left.remove("conversation_tombstones").unwrap_or_default();
    assert_eq!(tombstones.len(), 1, "exactly one tombstone");
    assert!(!tombstones[0].contains("секретный"));
    let announced = left.remove("events").unwrap_or_default();
    assert_eq!(announced.len(), 1, "only the deletion event: {announced:?}");
    assert!(announced[0].contains("conversation_deleted"));
    // Подписчик узнаёт об удалении: задание называет только идентификатор.
    let told = left.remove("scheduled_jobs").unwrap_or_default();
    assert_eq!(told.len(), 1, "the delegate's event: {told:?}");
    assert!(told[0].contains("session_task") && told[0].contains("deleted"));
    assert!(!told[0].contains("секретный"));
    // Обязательство отзыва переживает разговор намеренно: файл на машине
    // должен исчезнуть, поэтому долг не ссылается на удалённую строку.
    let revocations = left.remove("secret_revocations").unwrap_or_default();
    assert_eq!(
        revocations.len(),
        1,
        "the surviving revoke: {revocations:?}"
    );
    assert!(revocations[0].contains("session_end"));
    assert!(left.is_empty(), "rows still reference it: {left:?}");

    assert_eq!(
        mentions(&f.pool, &bystander.needles).await,
        untouched,
        "the neighbour must not change at all"
    );
    assert_eq!(
        withdrawn_start_mentions(&f.pool, victim_withdrawn.command).await,
        victim_withdrawn_before,
        "retained withdrawn command, attempt and evidence for the victim stay exact"
    );
    assert_eq!(
        withdrawn_start_mentions(&f.pool, bystander_withdrawn.command).await,
        bystander_withdrawn_before,
        "the bystander withdrawn start is untouched"
    );
    assert_withdrawn_start_links(&f, &victim_withdrawn, None, victim.in_place_job).await;
    assert_withdrawn_start_links(
        &f,
        &bystander_withdrawn,
        Some(bystander.conversation),
        bystander.in_place_job,
    )
    .await;
    let snapshots: i64 = sqlx::query_scalar("select count(*) from limit_snapshots")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(snapshots, 2, "shared limit history stays");
    let presets: i64 =
        sqlx::query_scalar("select count(*) from instruction_presets where title like 'preset-%'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(presets, 2, "a preset outlives the session that created it");
}

/// Вводы, которые разговор оставил в других сессиях: сообщение, бриф и событие подписки.
async fn sent_to_others(f: &Fixture, sender: Uuid, receiver: Uuid, title: &str, answer: &str) {
    let context = ToolContext {
        memory: Default::default(),
        pool: f.pool.clone(),
        config: Default::default(),
        limits: Default::default(),
        settle: SettleConfig {
            idle_quiet: std::time::Duration::from_secs(5),
            idle_background_max: std::time::Duration::from_secs(15 * 60),
            nudge_enabled: true,
        },
        alarms_enabled: true,
        nudge_enabled: true,
        routing_enabled: true,
        routing_stale: std::time::Duration::from_secs(1800),
        routing_queue_horizon: std::time::Duration::from_secs(6 * 3600),
        spawn_queue: Default::default(),
        guards: Default::default(),
        dispatcher: None,
        cloud: None,
        registry: canterlot_hub::session::Registry::new(Default::default()),
        shutdown: tokio_util::sync::CancellationToken::new(),
    };
    let caller = Caller {
        owner_id: f.owner,
        conversation_id: sender,
        execution_id: Uuid::now_v7(),
        machine_id: f.machine,
        call_id: Uuid::now_v7(),
    };
    session_tools::call(
        &context,
        &caller,
        "sessions.send",
        json!({"session_id": receiver, "text": "тело сообщения"}),
    )
    .await
    .unwrap();
    for (kind, text) in [
        (
            "spawn",
            format!(
                "[canterlot] You were started by session \"{title}\" (id {sender}). \
                 It is an agent, not the owner.\n\nтело брифа"
            ),
        ),
        (
            "event",
            format!(
                "[canterlot] Session \"{title}\" (id {sender}, synthetic, model secret-model) is now idle.\n\
                 Turns: 2, duration 1m 5s, tokens in/out 10/20.\n\
                 Worktree: /w/worktrees/{sender}, branch canterlot/x.\n\
                 Final answer:\n{answer}"
            ),
        ),
    ] {
        submit_input(
            &f.pool,
            SubmitInput {
                owner_id: f.owner,
                conversation_id: receiver,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text { text }],
                received_at: chrono::Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({"kind": kind, "from": sender, "title": title,
                                    "harness": "synthetic", "model": "secret-model",
                                    "chain_depth": 3})),
            },
        )
        .await
        .unwrap();
    }
}

async fn a_deleted_sender_leaves_no_name_in_other_sessions(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (sender, receiver, other) = (
        f.conversation().await,
        f.conversation().await,
        f.conversation().await,
    );
    let title = format!("секретный заголовок {sender}");
    for (id, name) in [(sender, title.as_str()), (other, "сосед")] {
        sqlx::query("update conversations set title=$2,model='secret-model' where id=$1")
            .bind(id)
            .bind(name)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    sent_to_others(&f, sender, receiver, &title, "итог работы").await;
    sent_to_others(&f, other, receiver, "сосед", "итог соседа").await;
    // Заметки, ещё ждущие доставки: однострочная о приёме и с узнаваемым заголовком.
    let notes = [
        format!(
            "[canterlot] Session \"{title}\" (id {sender}) was accepted: it is stopped and archived."
        ),
        format!(
            "[canterlot] Session \"{title}\" (id {sender}, synthetic, model secret-model) is now stopped.\n\
             Outcome: stopped.\nFinal answer:\nзаметка работы"
        ),
    ];
    for text in &notes {
        sqlx::query(
            "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
             values($1,'session_task',$2,$3,now()+interval '1 hour',$4)",
        )
        .bind(Uuid::now_v7())
        .bind(f.owner)
        .bind(receiver)
        .bind(json!({"action": "note", "text": text, "origin": {
            "kind": "event", "from": sender, "title": title, "harness": "synthetic",
            "model": "secret-model", "chain_depth": 2, "event": {"kind": "accepted"}}}))
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let needles = vec![title.clone(), sender.to_string()];
    assert!(mentions(&f.pool, &needles).await.contains_key("inputs"));

    let response = delete(&f, sender, "delete-sender").await;
    assert_eq!(response.status, 204, "{:?}", response.body);

    let mut left = mentions(&f.pool, &needles).await;
    assert_eq!(
        left.remove("conversation_tombstones").map(|t| t.len()),
        Some(1)
    );
    let announced = left.remove("events").unwrap_or_default();
    assert_eq!(announced.len(), 1, "only the deletion event: {announced:?}");
    assert!(announced[0].contains("conversation_deleted"));
    assert!(left.is_empty(), "the name survives in {left:?}");
    // Текст итога остаётся у получателя: ввод, его команда и событие очереди. Больше нигде.
    let kept = mentions(&f.pool, &["итог работы".to_owned()]).await;
    assert_eq!(
        kept.keys().map(String::as_str).collect::<Vec<_>>(),
        ["commands", "events", "inputs"],
        "{kept:?}"
    );
    assert!(kept.values().all(|rows| rows.len() == 1), "{kept:?}");

    let rows: Vec<(Value, Value, Value)> = sqlx::query_as(
        "select i.content,i.origin,c.payload->'content' from inputs i
         join commands c on c.id=i.command_id
         where i.conversation_id=$1 and i.origin ? 'sender_deleted' order by i.input_seq",
    )
    .bind(receiver)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    let texts: Vec<&str> = rows
        .iter()
        .map(|(content, _, _)| content[0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "[canterlot] Message from a session that was deleted. \
             This is another agent, not the owner.\n\nтело сообщения",
            "[canterlot] You were started by a session that was deleted. \
             It was an agent, not the owner.\n\nтело брифа",
            "[canterlot] Report from a delegate session that was later deleted. \
             It was an agent, not the owner.\nThe session is now idle.\n\
             Turns: 2, duration 1m 5s, tokens in/out 10/20.\n\
             Worktree: /w/worktrees/(deleted), branch canterlot/x.\n\
             Final answer:\nитог работы",
        ]
    );
    let kinds = ["message", "spawn", "event"];
    for ((content, origin, command), kind) in rows.iter().zip(kinds) {
        assert_eq!(
            content, command,
            "the queued command is what the agent gets"
        );
        let depth = if kind == "message" { 1 } else { 3 };
        assert_eq!(
            origin,
            &json!({"kind": kind, "chain_depth": depth, "sender_deleted": true})
        );
    }
    let queued: Vec<Value> = sqlx::query_scalar(
        "select payload from events where conversation_id=$1 and kind='input_queued'
         and payload->'origin' ? 'sender_deleted' order by scope_seq",
    )
    .bind(receiver)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(queued.len(), 3);
    for (event, (content, origin, _)) in queued.iter().zip(&rows) {
        assert_eq!(&event["content"], content);
        assert_eq!(&event["origin"], origin);
    }
    let pending: Vec<Value> = sqlx::query_scalar(
        "select payload from scheduled_jobs where conversation_id=$1
         and payload->>'action'='note' order by id",
    )
    .bind(receiver)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        pending,
        [
            json!({"action": "note",
                   "text": "[canterlot] A session this conversation heard from was deleted.",
                   "origin": {"kind": "event", "chain_depth": 2, "sender_deleted": true}}),
            json!({"action": "note",
                   "text": "[canterlot] Report from a delegate session that was later deleted. \
                            It was an agent, not the owner.\nThe session is now stopped.\n\
                            Outcome: stopped.\nFinal answer:\nзаметка работы",
                   "origin": {"kind": "event", "chain_depth": 2, "sender_deleted": true}}),
        ]
    );

    let neighbour: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1 and origin->>'title'='сосед'
         and origin->>'from'=$2",
    )
    .bind(receiver)
    .bind(other.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(neighbour, 3, "another sender keeps its name");
}

/// Как удаляется делегат: корзина, ручное удаление, срок хранения принятых.
#[derive(Clone, Copy, Debug)]
enum Removal {
    Trash,
    Manual,
    AcceptedRetention,
}

/// Итог делегата остаётся у родителя без строки с названием при любом пути удаления.
async fn a_delegate_result_keeps_its_text_in_the_parent_after_any_delete(pool: PgPool) {
    let f = Fixture::new(pool).await;
    for removal in [Removal::Trash, Removal::Manual, Removal::AcceptedRetention] {
        let parent = f.conversation().await;
        let child = f.conversation().await;
        let title = format!("делегат-секрет {child}");
        sqlx::query(
            "update conversations set title=$2,model='secret-model',parent_conversation_id=$3,
                                      spawn_depth=1 where id=$1",
        )
        .bind(child)
        .bind(&title)
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
        submit_input(
            &f.pool,
            SubmitInput {
                owner_id: f.owner,
                conversation_id: parent,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: format!(
                        "[canterlot] Session \"{title}\" (id {child}, synthetic, model secret-model) is now idle.\n\
                         Final answer:\nитог {removal:?}"
                    ),
                }],
                received_at: chrono::Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: Some(json!({"kind": "event", "from": child, "title": title,
                                    "harness": "synthetic", "model": "secret-model",
                                    "chain_depth": 0, "event": {"kind": "session_result"}})),
            },
        )
        .await
        .unwrap();
        match removal {
            Removal::Trash => {
                let response = trash(&f, child, &format!("trash-{child}")).await;
                assert_eq!(response.status, 204, "{:?}", response.body);
            }
            Removal::Manual => canterlot_hub::deletion::delete(
                &f.pool,
                f.store.as_ref(),
                f.owner,
                child,
                &format!("delete-{child}"),
                Uuid::now_v7(),
            )
            .await
            .unwrap(),
            Removal::AcceptedRetention => {
                sqlx::query("update conversations set archived_at=$2,accepted_at=$2 where id=$1")
                    .bind(child)
                    .bind(chrono::Utc::now() - chrono::TimeDelta::days(4))
                    .execute(&f.pool)
                    .await
                    .unwrap();
                let (dispatcher, _) = canterlot_hub::dispatcher::Dispatcher::channel();
                let purged = canterlot_hub::scheduler::Scheduler::new(
                    f.pool.clone(),
                    dispatcher,
                    Default::default(),
                )
                .purge_accepted_retention(chrono::Utc::now())
                .await
                .unwrap();
                assert_eq!(purged, 1);
            }
        }
        let (content, origin, command): (Value, Value, Value) = sqlx::query_as(
            "select i.content,i.origin,c.payload->'content' from inputs i
             join commands c on c.id=i.command_id where i.conversation_id=$1",
        )
        .bind(parent)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            content[0]["text"],
            format!(
                "[canterlot] Report from a delegate session that was later deleted. \
                 It was an agent, not the owner.\nThe session is now idle.\n\
                 Final answer:\nитог {removal:?}"
            ),
            "{removal:?}"
        );
        assert_eq!(content, command, "{removal:?}");
        assert_eq!(
            origin,
            json!({"kind": "event", "chain_depth": 0, "sender_deleted": true}),
            "{removal:?}"
        );
        let named: i64 = sqlx::query_scalar(
            "select count(*) from inputs i join commands c on c.id=i.command_id
             where i.conversation_id=$1
               and (i::text like '%'||$2||'%' or c.payload::text like '%'||$2||'%')",
        )
        .bind(parent)
        .bind(child.to_string())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            named, 0,
            "{removal:?}: the parent keeps no id or title of the child"
        );
    }
}

async fn delete_frees_the_files_of_the_session_and_no_others(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let groups = group(&f).await;
    let victim = seed_everything(&f, f.conversation, f.machine, groups, false).await;
    let other = f.conversation().await;
    let bystander = seed_everything(&f, other, f.machine, groups, false).await;
    let staged = {
        let bytes = content(64, 3);
        let response = f
            .create_in(victim.conversation, "c.txt", "text/plain", &bytes)
            .await;
        let id = id_of(&response);
        let half = bytes.len() / 2;
        f.patch_bytes(id, 0, &bytes[..half]).await;
        id
    };
    let files = |seeded: &Seeded| {
        let mut ids = seeded.attachments.clone();
        ids.push(seeded.media);
        ids
    };
    for id in files(&victim).into_iter().chain(files(&bystander)) {
        assert!(f.blob_path(id).exists(), "{id}");
    }
    assert!(f.staging_path(staged).exists());

    let response = delete(&f, victim.conversation, "delete-files").await;
    assert_eq!(response.status, 204, "{:?}", response.body);

    for id in files(&victim) {
        assert!(!f.blob_path(id).exists(), "{id} must be freed");
    }
    assert!(!f.staging_path(staged).exists(), "staging must be freed");
    for id in files(&bystander) {
        assert!(f.blob_path(id).exists(), "{id} belongs to a neighbour");
    }
}

async fn retry_replays_and_a_new_request_gets_a_clear_not_found(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let id = f.conversation;
    assert_eq!(trash(&f, id, "same").await.status, 204);
    assert_eq!(trash(&f, id, "same").await.status, 204, "same key replays");
    assert_eq!(trash(&f, id, "other").await.status, 204, "already trashed");
    assert_eq!(purge(&f, id, "purge").await.status, 204);
    assert_eq!(purge(&f, id, "purge").await.status, 204, "same key replays");
    let again = trash(&f, id, "after").await;
    assert_eq!(again.status, 404);
    assert_eq!(code(&again), "conversation_deleted");
    let unknown = trash(&f, Uuid::now_v7(), "unknown").await;
    assert_eq!(unknown.status, 404);
    assert_eq!(code(&unknown), "not_found");
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='conversation_deleted'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 1);
    let tombstones: i64 = sqlx::query_scalar("select count(*) from conversation_tombstones")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(tombstones, 1);
}

async fn a_key_of_another_request_is_a_conflict(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let other = f.conversation().await;
    assert_eq!(delete(&f, f.conversation, "shared").await.status, 204);
    let response = delete(&f, other, "shared").await;
    assert_eq!(response.status, 409);
    assert_eq!(code(&response), "idempotency_conflict");
    let alive: bool = sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
        .bind(other)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(alive);
}

async fn every_live_state_refuses_and_changes_nothing(pool: PgPool) {
    let f = Fixture::new(pool).await;
    for state in ["created", "starting", "running", "stopping", "owner_lost"] {
        let id = f.conversation().await;
        live_in(&f, id, state).await;
        let needles = [id.to_string()];
        let before = mentions(&f.pool, &needles).await;
        let response = delete(&f, id, &format!("live-{state}")).await;
        assert_eq!(response.status, 409, "{state}");
        assert_eq!(code(&response), "conversation_live", "{state}");
        assert_eq!(mentions(&f.pool, &needles).await, before, "{state}");
    }
}

async fn a_conversation_of_another_owner_is_invisible(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let stranger = Uuid::now_v7();
    exec(&f.pool, "insert into owners(id) values($1)", &[stranger]).await;
    let machine = Uuid::now_v7();
    exec(
        &f.pool,
        "insert into machines(id,owner_id,name) values($1,$2,'чужая')",
        &[machine, stranger],
    )
    .await;
    let foreign = testkit::seed_conversation(&f.pool, stranger, machine).await;
    let response = delete(&f, foreign, "foreign").await;
    assert_eq!(response.status, 404);
    assert_eq!(code(&response), "not_found");
    let alive: bool = sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
        .bind(foreign)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(alive);
}

async fn a_reference_from_a_neighbour_hands_the_attachment_over(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let groups = group(&f).await;
    let victim = seed_everything(&f, f.conversation, f.machine, groups, false).await;
    let other = f.conversation().await;
    let neighbour = seed_everything(&f, other, f.machine, groups, false).await;
    let input: Uuid = sqlx::query_scalar("select id from inputs where command_id=$1")
        .bind(neighbour.command)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let shared = victim.attachments[0];
    exec(
        &f.pool,
        "insert into input_attachments(input_id,attachment_id,position) values($1,$2,7)",
        &[input, shared],
    )
    .await;
    assert_eq!(
        trash(&f, victim.conversation, "shared-reference")
            .await
            .status,
        204
    );
    let response = purge(&f, victim.conversation, "shared-reference-purge").await;
    assert_eq!(response.status, 204, "{:?}", response.body);
    // Вложение, на которое ссылается ввод соседа, переходит к нему вместе с blob;
    // от удалённой сессии остаётся только сам файл в строках вложения и ссылки соседа.
    let holder: Uuid = sqlx::query_scalar("select conversation_id from attachments where id=$1")
        .bind(shared)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(holder, other);
    assert!(f.blob_path(shared).exists());
    let mut left = mentions(&f.pool, &victim.needles).await;
    assert_eq!(
        left.remove("conversation_tombstones").map(|t| t.len()),
        Some(1)
    );
    let announced = left.remove("events").unwrap_or_default();
    assert_eq!(announced.len(), 1, "only the deletion event: {announced:?}");
    assert!(announced[0].contains("conversation_deleted"));
    let told = left.remove("scheduled_jobs").unwrap_or_default();
    assert!(
        told.iter()
            .all(|job| job.contains("session_task") && job.contains("deleted"))
    );
    assert!(
        left.keys().all(|table| table == "attachments"
            || table == "input_attachments"
            || table == "secret_revocations"),
        "{left:#?}"
    );
    for (table, rows) in &left {
        if table == "secret_revocations" {
            // Обязательство отзыва переживает разговор и помнит его каталог.
            assert!(rows.iter().all(|row| row.contains("session_end")));
            continue;
        }
        assert!(
            rows.iter().all(|row| row.contains(&shared.to_string())),
            "{left:#?}"
        );
        assert!(
            rows.iter()
                .all(|row| !row.contains(&victim.conversation.to_string())),
            "{left:#?}"
        );
    }
    for id in &victim.attachments[1..] {
        assert!(!f.blob_path(*id).exists());
    }
}

async fn other_devices_learn_through_the_event_flow(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let groups = group(&f).await;
    let victim = seed_everything(&f, f.conversation, f.machine, groups, false).await;
    let other = f.conversation().await;
    let scope = Scope::Conversations { owner_id: f.owner }.key();
    let head: i64 = sqlx::query_scalar("select last_seq from scope_counters where scope=$1")
        .bind(&scope)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(delete(&f, victim.conversation, "evented").await.status, 204);

    let page: Value = f
        .client
        .send(
            Method::GET,
            "/api/v1/events?scope=conversations&after=0&limit=100",
            None,
            None,
        )
        .await
        .json();
    let events = page["events"].as_array().unwrap();
    let last = events.last().unwrap();
    assert_eq!(last["kind"], "conversation_deleted");
    assert_eq!(last["conversation_id"], victim.conversation.to_string());
    assert_eq!(last["payload"]["id"], victim.conversation.to_string());
    // Остаются соседняя сессия и потомок удалённой.
    assert_eq!(last["payload"]["counts"]["all"], 2);
    // Корзина оставила в журнале обновление, окончательная уборка спрятала его и добавила удаление.
    assert_eq!(last["scope_seq"], (head + 2).to_string());
    assert!(
        events[..events.len() - 1]
            .iter()
            .filter(|event| event["kind"] != "limits_providers_changed")
            .all(|event| event["kind"] == "hidden"),
        "the old rows lose their content but keep the sequence: {events:?}"
    );
    assert_eq!(events[0]["scope_seq_from"], "1");

    let list: Value = f
        .client
        .send(Method::GET, "/api/v1/snapshot/conversations", None, None)
        .await
        .json();
    let ids: Vec<&str> = list["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "the neighbour and the orphaned delegate");
    assert!(ids.contains(&other.to_string().as_str()));
    assert!(!ids.contains(&victim.conversation.to_string().as_str()));
    let scope_row: bool = sqlx::query_scalar(
        "select exists(select 1 from scope_counters where scope=$1 or scope like $2)",
    )
    .bind(format!("conversation:{}", victim.conversation))
    .bind(format!("%{}%", victim.conversation))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!scope_row);
}

async fn a_deleted_conversation_answers_conversation_deleted_everywhere(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let id = f.conversation;
    assert_eq!(delete(&f, id, "gone").await.status, 204);
    for (method, path, body) in [
        (Method::GET, format!("/api/v1/conversations/{id}"), None),
        (
            Method::GET,
            format!("/api/v1/conversations/{id}/snapshot"),
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/inputs"),
            Some(json!({"content":[{"type":"text","text":"поздно"}]})),
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/executions"),
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/resume"),
            Some(json!({})),
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/interrupt"),
            None,
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/stop"),
            Some(json!({})),
        ),
        (
            Method::POST,
            format!("/api/v1/conversations/{id}/compact"),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/v1/conversations/{id}/settings"),
            Some(json!({"effort":"high"})),
        ),
        (
            Method::POST,
            format!(
                "/api/v1/conversations/{id}/inputs/{}/send-now",
                Uuid::now_v7()
            ),
            None,
        ),
    ] {
        let key = (method != Method::GET).then(|| Uuid::now_v7().to_string());
        let response = f.client.send(method, &path, key.as_deref(), body).await;
        assert_eq!(response.status, 404, "{path}: {:?}", response.body);
        assert_eq!(code(&response), "conversation_deleted", "{path}");
    }
    let revived: i64 = sqlx::query_scalar("select count(*) from conversations where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(revived, 0);
}

/// Машина с действующим токеном и разговором на ней; исполнение остановлено.
async fn machine_with_session(f: &Fixture) -> (machines::NewMachine, Vec<u8>, Seeded) {
    use sha2::Digest as _;
    let machine = machines::add(&f.pool, f.owner, "worker").await.unwrap();
    let digest = sha2::Sha256::digest(machine.token.as_bytes()).to_vec();
    let conversation = testkit::seed_conversation(&f.pool, f.owner, machine.machine_id).await;
    let groups = group(f).await;
    let seeded = seed_everything(f, conversation, machine.machine_id, groups, false).await;
    (machine, digest, seeded)
}

fn journal(id: Uuid, first: u64, bodies: Vec<record_body::Body>) -> JournalRecords {
    JournalRecords {
        journal_id: id.to_string(),
        records: bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| JournalRecord {
                seq: first + i as u64,
                body: Some(RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

fn delta(block: Uuid) -> record_body::Body {
    record_body::Body::BlockDelta(BlockDelta {
        block_id: block.to_string(),
        base_rev: 1,
        rev: 2,
        append: "поздний текст".into(),
    })
}

async fn late_journal_records_are_acknowledged_and_change_nothing(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (machine, digest, seeded) = machine_with_session(&f).await;
    assert_eq!(delete(&f, seeded.conversation, "late").await.status, 204);
    let ingest = Ingest::new(f.pool.clone());
    let outcome = ingest
        .apply_batch(
            machine.machine_id,
            &digest,
            JournalKind::Sj,
            &journal(seeded.journal, 3, vec![delta(Uuid::now_v7())]),
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });
    let replay = ingest
        .apply_batch(
            machine.machine_id,
            &digest,
            JournalKind::Sj,
            &journal(seeded.journal, 1, vec![delta(Uuid::now_v7())]),
        )
        .await
        .unwrap();
    assert_eq!(
        replay,
        IngestOutcome::Committed { up_to_seq: 3 },
        "a replay from the start stops at the cursor"
    );
    let needles = [seeded.conversation.to_string()];
    let left = mentions(&f.pool, &needles).await;
    assert_eq!(
        left.keys().collect::<Vec<_>>(),
        [
            "conversation_tombstones",
            "events",
            "scheduled_jobs",
            "secret_revocations"
        ],
        "the job is the subscriber's event about the deletion, the revoke outlives it"
    );
    let revocations = left.get("secret_revocations").expect("detached revoke");
    assert_eq!(revocations.len(), 1);
    assert!(revocations[0].contains("session_end"));
    let conversation_events: i64 =
        sqlx::query_scalar("select count(*) from events where scope like 'conversation:%'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(conversation_events, 0);
}

async fn a_journal_first_seen_after_delete_is_acknowledged(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (machine, digest, seeded) = machine_with_session(&f).await;
    assert_eq!(delete(&f, seeded.conversation, "late").await.status, 204);
    let unseen = Uuid::now_v7();
    let opened = record_body::Body::JournalOpened(JournalOpened {
        execution_id: seeded.execution.to_string(),
        generation: 1,
        supervisor_protocol_version: 1,
    });
    let outcome = Ingest::new(f.pool.clone())
        .apply_batch(
            machine.machine_id,
            &digest,
            JournalKind::Sj,
            &journal(unseen, 1, vec![opened, delta(Uuid::now_v7())]),
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 2 });
}

async fn a_journal_of_a_truly_unknown_execution_is_still_refused(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (machine, digest, seeded) = machine_with_session(&f).await;
    assert_eq!(delete(&f, seeded.conversation, "late").await.status, 204);
    let opened = record_body::Body::JournalOpened(JournalOpened {
        execution_id: Uuid::now_v7().to_string(),
        generation: 1,
        supervisor_protocol_version: 1,
    });
    let outcome = Ingest::new(f.pool.clone())
        .apply_batch(
            machine.machine_id,
            &digest,
            JournalKind::Sj,
            &journal(Uuid::now_v7(), 1, vec![opened]),
        )
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
}

async fn late_control_facts_are_acknowledged(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (machine, digest, seeded) = machine_with_session(&f).await;
    assert_eq!(delete(&f, seeded.conversation, "late").await.status, 204);
    let facts = vec![
        record_body::Body::CommandStored(CommandStored {
            machine_time_ms: 0,
            command_id: seeded.stored_command.to_string(),
            dispatch_attempt: 1,
        }),
        record_body::Body::InputRejected(InputRejected {
            command_id: seeded.stored_command.to_string(),
            dispatch_attempt: 1,
            reason: "generation_closed".into(),
        }),
        record_body::Body::ExecutionState(canterlot_proto::worker::v1::ExecutionState {
            execution_id: seeded.execution.to_string(),
            generation: 1,
            state: "stopped".into(),
            outcome: "user_stop".into(),
            ..Default::default()
        }),
    ];
    let outcome = Ingest::new(f.pool.clone())
        .apply_batch(
            machine.machine_id,
            &digest,
            JournalKind::Cj,
            &journal(Uuid::now_v7(), 1, facts),
        )
        .await
        .unwrap();
    assert_eq!(outcome, IngestOutcome::Committed { up_to_seq: 3 });
    let command: i64 = sqlx::query_scalar("select count(*) from commands where id=$1")
        .bind(seeded.command)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(command, 0);
}

async fn reconcile_is_quiet_about_a_deleted_execution(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (machine, _, seeded) = machine_with_session(&f).await;
    assert_eq!(delete(&f, seeded.conversation, "late").await.status, 204);
    Ingest::new(f.pool.clone())
        .reconcile(
            machine.machine_id,
            &ReconcileReport {
                executions: vec![ExecutionObservation {
                    execution_id: seeded.execution.to_string(),
                    generation: 1,
                    state: "stopped".into(),
                    outcome: "user_stop".into(),
                    supervisor_attached: false,
                    sj_journal_id: seeded.journal.to_string(),
                }],
            },
        )
        .await
        .unwrap();
    let divergences: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='state_divergence' and payload::text like $1",
    )
    .bind(format!("%{}%", seeded.execution))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(divergences, 0);
}

async fn delete_racing_a_start_never_loses_either_side(pool: PgPool) {
    let f = Fixture::new(pool).await;
    for round in 0..20 {
        let id = f.conversation().await;
        let (delete_key, start_key) = (
            format!("race-delete-{round}"),
            format!("race-start-{round}"),
        );
        let path = format!("/api/v1/conversations/{id}/resume");
        let (deleted, started) = tokio::join!(
            delete(&f, id, &delete_key),
            f.client
                .send(Method::POST, &path, Some(&start_key), Some(json!({}))),
        );
        let conversations: i64 =
            sqlx::query_scalar("select count(*) from conversations where id=$1")
                .bind(id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        let live = sqlx::query_scalar::<_, i64>(
            "select count(*) from executions where conversation_id=$1 and state='created'",
        )
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        match (deleted.status.as_u16(), started.status.as_u16()) {
            (204, 404) => assert_eq!((conversations, live), (0, 0)),
            (409, 201) => assert_eq!((conversations, live), (1, 1)),
            other => panic!("unexpected race outcome {other:?}"),
        }
    }
}

async fn a_stopped_session_with_a_real_execution_can_be_deleted(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let started = executions::start(&f.pool, f.owner, f.conversation, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(
        code(&delete(&f, f.conversation, "while-live").await),
        "conversation_live"
    );
    executions::set_state(
        &f.pool,
        started.execution_id,
        ExecutionState::Failed,
        Some("start_rejected"),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(delete(&f, f.conversation, "after-stop").await.status, 204);
}

/// Текст правки отложенного сообщения лежит в ответе строки идемпотентности, поэтому
/// окончательное удаление должно уносить её вместе с остальными данными разговора,
/// а не ждать семидневной уборки планировщика.
async fn deleting_a_conversation_removes_scheduled_message_text_from_idempotency(pool: PgPool) {
    use canterlot_hub::{
        config::SchedulerConfig,
        scheduler::{self, NewScheduled, PatchScheduled},
    };
    use chrono::{TimeDelta, Utc};

    let f = Fixture::new(pool).await;
    // Планировщик сервиса нужен, чтобы правка шла тем же путём, что и из HTTP.
    let _scheduler = scheduler::Scheduler::new(
        f.pool.clone(),
        canterlot_hub::dispatcher::Dispatcher::channel().0,
        SchedulerConfig::default(),
    );
    let now = Utc::now();
    let text = |text: &str| vec![ContentBlock::Text { text: text.into() }];
    let message = scheduler::schedule_message(
        &f.pool,
        f.owner,
        "sched-create",
        NewScheduled {
            conversation_id: f.conversation,
            run_at: now + TimeDelta::hours(1),
            content: text("секретный черновик"),
            attachment_ids: vec![],
        },
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    scheduler::update_message(
        &f.pool,
        f.owner,
        message.id,
        "sched-edit",
        PatchScheduled {
            run_at: None,
            content: Some(text("секретный черновик")),
        },
        now,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let bound: Option<Uuid> =
        sqlx::query_scalar("select conversation_id from idempotency_keys where key='sched-edit'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        bound,
        Some(f.conversation),
        "the key names its conversation"
    );

    assert_eq!(delete(&f, f.conversation, "delete-sched").await.status, 204);
    let left: i64 = sqlx::query_scalar(
        "select count(*) from idempotency_keys where key='sched-edit'
            or response::text like '%секретный черновик%'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(left, 0, "no scheduled text survives the conversation");
}

/// Команда «забудь разговор» на машине: строки и возможность для проверок ниже.
const FORGET_CAPABILITY: &str = "forget_conversation_v1";

async fn make_codex(
    f: &Fixture,
    conversation: Uuid,
    capabilities: &str,
    threads: &[&str],
) -> Vec<Uuid> {
    sqlx::query("update conversations set harness='codex' where id=$1")
        .bind(conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update machines set capabilities=$2::text[] where id=$1")
        .bind(f.machine)
        .bind(capabilities)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut executions = Vec::new();
    for (generation, thread) in threads.iter().enumerate() {
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,outcome,native_conversation_id)
             values($1,$2,$3,'stopped','user_stop',nullif($4,''))",
        )
        .bind(execution)
        .bind(conversation)
        .bind(i64::try_from(generation).unwrap() + 1)
        .bind(*thread)
        .execute(&f.pool)
        .await
        .unwrap();
        executions.push(execution);
    }
    executions
}

async fn forget_commands(f: &Fixture) -> Vec<(Option<Uuid>, Value, String)> {
    sqlx::query_as(
        "select conversation_id, payload, delivery_state from commands
          where machine_id=$1 and kind='forget_conversation' order by created_at",
    )
    .bind(f.machine)
    .fetch_all(&f.pool)
    .await
    .unwrap()
}

/// Окончательное удаление разговора Codex ставит машине с возможностью одну команду с
/// родными id тредов; ни id разговора, ни привязки к его строкам в ней нет: строки
/// разговора исчезнут, а команда должна пережить их.
async fn final_delete_asks_a_capable_machine_to_forget_the_threads(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let executions = make_codex(
        &f,
        f.conversation,
        &format!("{{pilot_v1,{FORGET_CAPABILITY}}}"),
        &["thread-b", "thread-a", "", "thread-a"],
    )
    .await;
    assert_eq!(trash(&f, f.conversation, "trash-1").await.status, 204);
    assert!(
        forget_commands(&f).await.is_empty(),
        "the trash is reversible: nothing is forgotten yet"
    );
    assert_eq!(purge(&f, f.conversation, "purge-1").await.status, 204);
    let commands = forget_commands(&f).await;
    assert_eq!(commands.len(), 1, "{commands:?}");
    let (conversation, payload, state) = &commands[0];
    assert_eq!(*conversation, None);
    assert_eq!(state, "pending");
    let execution_ids: Vec<String> = executions.iter().map(Uuid::to_string).collect();
    assert_eq!(
        payload,
        &json!({"thread_ids": ["thread-a", "thread-b"], "execution_ids": execution_ids})
    );
    assert!(!payload.to_string().contains(&f.conversation.to_string()));
}

async fn a_machine_without_the_capability_is_not_asked_to_forget(pool: PgPool) {
    let f = Fixture::new(pool).await;
    make_codex(&f, f.conversation, "{pilot_v1}", &["thread-a"]).await;
    assert_eq!(delete(&f, f.conversation, "delete-1").await.status, 204);
    assert!(forget_commands(&f).await.is_empty());
}

async fn every_conversation_with_executions_asks_to_forget_its_commands(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let capabilities = format!("{{pilot_v1,{FORGET_CAPABILITY}}}");
    // Квитанции есть у команд любого харнесса, поэтому команда ставится и не-Codex
    // разговору; родных id тредов у него нет.
    let executions = make_codex(&f, f.conversation, &capabilities, &["thread-a"]).await;
    sqlx::query("update conversations set harness='claude_code' where id=$1")
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(delete(&f, f.conversation, "delete-1").await.status, 204);
    let commands = forget_commands(&f).await;
    assert_eq!(commands.len(), 1);
    let execution_ids: Vec<String> = executions.iter().map(Uuid::to_string).collect();
    assert_eq!(
        commands[0].1,
        json!({"thread_ids": [], "execution_ids": execution_ids})
    );
    // Разговор без исполнений не получал команд: забывать нечего.
    let empty = f.conversation().await;
    make_codex(&f, empty, &capabilities, &[]).await;
    assert_eq!(delete(&f, empty, "delete-2").await.status, 204);
    assert_eq!(forget_commands(&f).await.len(), 1);
}

async fn a_revoked_machine_is_dropped_and_its_pending_command_closes(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let capabilities = format!("{{pilot_v1,{FORGET_CAPABILITY}}}");
    make_codex(&f, f.conversation, &capabilities, &["thread-a"]).await;
    // Команда уже ждёт машину, потом её отзывают: ждать больше некого.
    assert_eq!(delete(&f, f.conversation, "delete-1").await.status, 204);
    assert_eq!(forget_commands(&f).await.len(), 1);
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(f.machine)
        .bind(vec![7u8; 32])
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(machines::revoke(&f.pool, f.machine).await.unwrap());
    let commands = forget_commands(&f).await;
    assert_eq!(commands[0].2, "completed");
    // Новая просьба на отозванную машину не ставится вовсе.
    let second = f.conversation().await;
    make_codex(&f, second, &capabilities, &["thread-z"]).await;
    assert_eq!(delete(&f, second, "delete-2").await.status, 204);
    assert_eq!(forget_commands(&f).await.len(), 1, "no new command");
}

/// Команда отдельных разговоров одной машины не склеивается: у каждого свой набор тредов.
async fn each_deleted_conversation_gets_its_own_command(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let capabilities = format!("{{pilot_v1,{FORGET_CAPABILITY}}}");
    make_codex(&f, f.conversation, &capabilities, &["thread-a"]).await;
    let second = f.conversation().await;
    make_codex(&f, second, &capabilities, &["thread-z"]).await;
    assert_eq!(delete(&f, f.conversation, "delete-1").await.status, 204);
    assert_eq!(delete(&f, second, "delete-2").await.status, 204);
    let mut ids: Vec<Value> = forget_commands(&f)
        .await
        .into_iter()
        .map(|(_, payload, _)| payload["thread_ids"].clone())
        .collect();
    ids.sort_by_key(Value::to_string);
    assert_eq!(ids, vec![json!(["thread-a"]), json!(["thread-z"])]);
}

/// Итог воркера закрывает свою команду; чужая попытка и повтор ничего не меняют.
async fn the_workers_report_closes_the_forget_command(pool: PgPool) {
    let f = Fixture::new(pool).await;
    make_codex(
        &f,
        f.conversation,
        &format!("{{pilot_v1,{FORGET_CAPABILITY}}}"),
        &["thread-a"],
    )
    .await;
    assert_eq!(delete(&f, f.conversation, "delete-1").await.status, 204);
    sqlx::query("insert into machine_credentials(machine_id,token_sha256) values($1,$2)")
        .bind(f.machine)
        .bind(sha2::Sha256::digest(f.machine.as_bytes()).to_vec())
        .execute(&f.pool)
        .await
        .unwrap();
    let command: Uuid =
        sqlx::query_scalar("select id from commands where kind='forget_conversation'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let report = |attempt: u32, outcome: &str, removed: u32| {
        let pool = f.pool.clone();
        let machine = f.machine;
        let outcome = outcome.to_owned();
        async move {
            Ingest::new(pool)
                .apply_batch(
                    machine,
                    sha2::Sha256::digest(machine.as_bytes()).as_slice(),
                    JournalKind::Cj,
                    &JournalRecords {
                        journal_id: Uuid::now_v7().to_string(),
                        records: vec![JournalRecord {
                            seq: 1,
                            body: Some(RecordBody {
                                body: Some(record_body::Body::ConversationForgotten(
                                    ConversationForgotten {
                                        command_id: command.to_string(),
                                        dispatch_attempt: attempt,
                                        outcome,
                                        removed,
                                        skipped: 0,
                                    },
                                )),
                            }),
                        }],
                    },
                )
                .await
                .unwrap();
        }
    };
    let state = || async {
        sqlx::query_as::<_, (String, Option<Value>)>(
            "select delivery_state, result from commands where id=$1",
        )
        .bind(command)
        .fetch_one(&f.pool)
        .await
        .unwrap()
    };
    let attempt: i32 = sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
        .bind(command)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    // Чужая попытка не закрывает команду.
    report(u32::try_from(attempt).unwrap() + 1, "forgotten", 1).await;
    assert_eq!(state().await.0, "pending");
    report(u32::try_from(attempt).unwrap(), "forgotten", 1).await;
    let (delivery, result) = state().await;
    let result = result.unwrap();
    assert_eq!(delivery, "completed");
    assert_eq!(result["outcome"], "forgotten");
    assert_eq!(result["removed"], 1);
    // Повтор итога не переписывает закрытую команду.
    report(u32::try_from(attempt).unwrap(), "failed", 0).await;
    assert_eq!(state().await.1.unwrap()["outcome"], "forgotten");
}

/// Команда «забудь разговор»: когда ставится, кому и что в ней.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn forget_command_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        final_delete_asks_a_capable_machine_to_forget_the_threads,
        a_machine_without_the_capability_is_not_asked_to_forget,
        every_conversation_with_executions_asks_to_forget_its_commands,
        a_revoked_machine_is_dropped_and_its_pending_command_closes,
        each_deleted_conversation_gets_its_own_command,
        the_workers_report_closes_the_forget_command,
    );
}

/// Удаление разговора: ни строки в ссылающихся таблицах, имена и итоги в других
/// сессиях, файлы, повтор запроса.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn delete_effects_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        delete_leaves_no_row_in_any_table_that_references_the_conversation,
        a_deleted_sender_leaves_no_name_in_other_sessions,
        a_delegate_result_keeps_its_text_in_the_parent_after_any_delete,
        delete_frees_the_files_of_the_session_and_no_others,
        retry_replays_and_a_new_request_gets_a_clear_not_found,
    );
}

/// Удаление: конфликт ключа, отказ живых состояний, чужой владелец, передача
/// вложения соседу, событие для других устройств.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn delete_refusals_and_handover_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        a_key_of_another_request_is_a_conflict,
        every_live_state_refuses_and_changes_nothing,
        a_conversation_of_another_owner_is_invisible,
        a_reference_from_a_neighbour_hands_the_attachment_over,
        other_devices_learn_through_the_event_flow,
    );
}

/// После удаления: ответ conversation_deleted, поздние записи журналов и факты
/// управления, сверка, гонка со стартом, тексты запланированных сообщений.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn late_facts_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        a_deleted_conversation_answers_conversation_deleted_everywhere,
        late_journal_records_are_acknowledged_and_change_nothing,
        a_journal_first_seen_after_delete_is_acknowledged,
        a_journal_of_a_truly_unknown_execution_is_still_refused,
        late_control_facts_are_acknowledged,
        reconcile_is_quiet_about_a_deleted_execution,
        delete_racing_a_start_never_loses_either_side,
        a_stopped_session_with_a_real_execution_can_be_deleted,
        deleting_a_conversation_removes_scheduled_message_text_from_idempotency,
    );
}
