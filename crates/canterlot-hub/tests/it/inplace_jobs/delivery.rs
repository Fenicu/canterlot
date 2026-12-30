//! Граница выбора доставки: повтор распознаётся по ключу, а не по тому,
//! успел ли заказчик получить ответ первого вызова.

use canterlot_hub::db;
use sqlx::{Postgres, Transaction};

use super::*;
use crate::support::locks;

fn request() -> Value {
    json!({"workdir": "/tmp/w", "shell": "echo result", "idempotency_key": "one"})
}

/// Команда и задача созданы вместе. Первая новая версия строки — уточнение
/// срока после фиксации. Ждём её, чтобы остановить именно выбор доставки,
/// а не запись срока, от которой ещё не начался отсчёт.
async fn awaited_job(fx: &Fx) -> Uuid {
    let id = fx.only_job().await;
    until("the waiter to refresh its deadline", || async {
        sqlx::query_scalar(
            "select j.xmin <> c.xmin from jobs j join commands c on c.payload->>'job_id'=j.id::text
             where j.id=$1 and c.kind='start_inplace_job'",
        )
        .bind(id)
        .fetch_one(&fx.pool)
        .await
        .unwrap()
    })
    .await;
    id
}

async fn block_waiter(fx: &Fx, elapsed: Duration) -> (Uuid, Transaction<'static, Postgres>) {
    let id = awaited_job(fx).await;
    let mut finish = db::begin(&fx.pool).await.unwrap();
    inplace_jobs::lock_machine(&mut finish, fx.a).await.unwrap();
    inplace_jobs::lock_dispatch_admissions(&mut finish, fx.a, &[fx.conversation])
        .await
        .unwrap();
    let job = inplace_jobs::lock_row(&mut finish, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.delivery, None);
    let pid = locks::pid(&mut finish).await;
    locks::waiting_behind(&fx.pool, pid, 1).await;
    // Двигаем только часы вызова, пока он ждёт строку. Срок подбора в БД
    // независим от них. С остановленными часами не делаем запросов к пулу.
    if !elapsed.is_zero() {
        tokio::time::pause();
        tokio::time::advance(elapsed).await;
        tokio::time::resume();
    }
    (id, finish)
}

async fn record_finish(fx: &Fx, tx: &mut Transaction<'static, Postgres>, id: Uuid) {
    let fact = JobFinished {
        job_id: id.to_string(),
        attempt: 1,
        outcome: JobOutcome::Succeeded as i32,
        exit_code: Some(0),
        log_bytes: 6,
        tail: b"result".to_vec(),
        ..Default::default()
    };
    facts::apply_finished(tx, fx.a, &fact, Uuid::now_v7())
        .await
        .unwrap();
}

#[tokio::test]
async fn waiter_crossing_the_default_deadline_under_the_row_lock_sends_one_message() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let finish = async {
        let (id, mut tx) = block_waiter(&fx, Duration::from_secs(20)).await;
        record_finish(&fx, &mut tx, id).await;
        tx.commit().await.unwrap();
        id
    };
    let (reply, id) = tokio::join!(fx.call("job.run", request()), finish);
    let reply = reply.unwrap();
    assert_eq!(job_id(&reply), id);
    assert_eq!(fx.job(id).await.delivery.as_deref(), Some("message"));
    assert!(reply.get("output_tail").is_none(), "{reply}");
    assert_eq!(fx.messages(id).await, 1);
}

/// Срок под замком именно строки задачи: держатель держит только строку (без допуска),
/// поэтому ждущий уже взял допуск и стоит на строке; после сдвига часов выбор — сообщение.
#[tokio::test]
async fn waiter_crossing_the_deadline_on_a_row_only_lock_sends_one_message() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let call = fx.call("job.run", request());
    let interlock = async {
        let id = awaited_job(&fx).await;
        let mut holder = db::begin(&fx.pool).await.unwrap();
        let job = inplace_jobs::lock_row(&mut holder, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.delivery, None);
        let pid = locks::pid(&mut holder).await;
        locks::waiting_behind(&fx.pool, pid, 1).await;
        // Синтетический терминальный итог под той же строкой: без факта, который
        // брал бы допуск заказчика под уже взятой строкой.
        sqlx::query(
            "update jobs set state='succeeded', exit_code=0, duration_ms=1000,
                    output_bytes=6, tail=decode('726573756c74','hex'), truncated=false,
                    finished_at=clock_timestamp(), last_fact_at=clock_timestamp(),
                    updated_at=clock_timestamp()
             where id=$1",
        )
        .bind(id)
        .execute(&mut *holder)
        .await
        .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(20)).await;
        tokio::time::resume();
        holder.commit().await.unwrap();
        id
    };
    let (reply, id) = tokio::join!(call, interlock);
    let reply = reply.unwrap();
    assert_eq!(job_id(&reply), id);
    assert_eq!(reply["state"], "succeeded");
    assert_eq!(fx.job(id).await.delivery.as_deref(), Some("message"));
    assert!(reply.get("output_tail").is_none(), "{reply}");
    assert_eq!(fx.messages(id).await, 1);
}

/// Потеря до фиксации выбора оставляет стража. После неё прерываем вызов
/// на чтении имени машины: результат ещё не собран и не передан в транспорт.
async fn lose_call(fx: &Fx, caller: Caller, args: Value, after_commit: bool) -> Uuid {
    let interrupt = async {
        // Те же 20 с под замком при максимальном ожидании ещё не исчерпывают срок.
        let elapsed = if after_commit {
            Duration::from_secs(20)
        } else {
            Duration::ZERO
        };
        let (id, mut tx) = block_waiter(fx, elapsed).await;
        record_finish(fx, &mut tx, id).await;
        if !after_commit {
            return (id, tx);
        }
        // Транзакция итога ещё читает machines. Встаём за ней до того,
        // как ждущий сможет увидеть итог и обратиться за именем машины.
        let mut gate = db::begin(&fx.pool).await.unwrap();
        let finish_pid = locks::pid(&mut tx).await;
        let lock = sqlx::query("lock table machines in access exclusive mode").execute(&mut *gate);
        let release = async {
            locks::waiting_behind(&fx.pool, finish_pid, 2).await;
            tx.commit().await.unwrap();
        };
        let (locked, ()) = tokio::join!(lock, release);
        locked.unwrap();
        let gate_pid = locks::pid(&mut gate).await;
        locks::waiting_behind(&fx.pool, gate_pid, 1).await;
        (id, gate)
    };
    let (id, gate) = tokio::select! {
        reply = session_tools::call(&fx.context, &caller, "job.run", args) => {
            panic!("the call escaped the barrier: {reply:?}")
        }
        blocked = interrupt => blocked,
    };
    // Вызов уже сброшен; проверяем видимую другой транзакции сторону границы.
    let expected = after_commit.then_some("inline");
    assert_eq!(fx.job(id).await.delivery.as_deref(), expected);
    gate.commit().await.unwrap();
    fx.delivery_chosen(id).await;
    id
}

async fn replay(fx: &Fx, original: Caller, args: Value, id: Uuid, delivery: &str) {
    let retry = fx.caller();
    assert_ne!(retry.call_id, original.call_id);
    let reply = session_tools::call(&fx.context, &retry, "job.run", args)
        .await
        .unwrap();
    assert_eq!(job_id(&reply), id);
    assert_eq!(reply["state"], "succeeded");
    assert_eq!(reply["output_tail"], "result");
    assert_eq!(sweep::on_start(&fx.pool).await.unwrap(), 0);
    let job = fx.job(id).await;
    assert_eq!(job.call_id, Some(original.call_id));
    assert_eq!(job.delivery.as_deref(), Some(delivery));
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
    assert_eq!(fx.messages(id).await, i64::from(delivery == "message"));
}

#[tokio::test]
async fn lost_inline_reply_is_read_by_key_without_message_or_restart() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let caller = fx.caller();
    let mut args = request();
    args["wait_seconds"] = json!(60);
    let id = lose_call(&fx, caller, args.clone(), true).await;
    replay(&fx, caller, args, id, "inline").await;
}

#[tokio::test]
async fn loss_before_the_decision_and_terminal_replay_keep_one_message() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let caller = fx.caller();
    let id = lose_call(&fx, caller, request(), false).await;
    replay(&fx, caller, request(), id, "message").await;
    deliver_job_result(&fx, id).await;
    replay(&fx, caller, request(), id, "message").await;
    deliver_job_result(&fx, id).await;
    assert_eq!(input_texts(&fx).await.len(), 1);
}

#[tokio::test]
async fn a_key_cannot_replay_a_different_command_or_disclose_the_old_output() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let caller = fx.caller();
    let mut args = request();
    args["wait_seconds"] = json!(0);
    let pending = session_tools::call(&fx.context, &caller, "job.run", args.clone())
        .await
        .unwrap();
    let id = job_id(&pending);
    assert_eq!(fx.job(id).await.delivery.as_deref(), Some("message"));
    let mut tx = db::begin(&fx.pool).await.unwrap();
    record_finish(&fx, &mut tx, id).await;
    tx.commit().await.unwrap();
    replay(&fx, caller, args.clone(), id, "message").await;
    args["shell"] = json!("echo different");
    let conflict = fx.call("job.run", args).await;
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
    assert_eq!(fx.messages(id).await, 1);
    assert!(
        conflict.is_err(),
        "changed intent was accepted: {conflict:?}"
    );
}

/// Граница верхнего ожидания та же: 60 секунд под замком строки уже не дают inline.
#[tokio::test]
async fn waiter_crossing_sixty_seconds_under_the_row_lock_sends_one_message() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let finish = async {
        let (id, mut tx) = block_waiter(&fx, Duration::from_secs(60)).await;
        record_finish(&fx, &mut tx, id).await;
        tx.commit().await.unwrap();
        id
    };
    let mut args = request();
    args["wait_seconds"] = json!(60);
    let (reply, id) = tokio::join!(fx.call("job.run", args), finish);
    let reply = reply.unwrap();
    assert_eq!(job_id(&reply), id);
    assert_eq!(fx.job(id).await.delivery.as_deref(), Some("message"));
    assert!(reply.get("output_tail").is_none(), "{reply}");
    assert_eq!(fx.messages(id).await, 1);
}

/// Подбор выбрал задачу по старому сроку вне транзакции, но под замком строки её уже
/// продлили: решение не принимается по устаревшей выборке.
#[tokio::test]
async fn sweep_revalidates_the_waiter_deadline_under_the_row_lock() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let id = job_id(&fx.run("job").await);
    let own = inplace_jobs::hub_instance();
    sqlx::query(
        "update jobs set delivery=null, waiter_instance=$2,
           waiter_deadline=now()-interval '1 second' where id=$1",
    )
    .bind(id)
    .bind(own)
    .execute(&fx.pool)
    .await
    .unwrap();
    let mut gate = db::begin(&fx.pool).await.unwrap();
    let locked = inplace_jobs::lock_row(&mut gate, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked.delivery, None);
    let pid = locks::pid(&mut gate).await;
    let sweep_pool = fx.pool.clone();
    let sweep =
        tokio::spawn(async move { sweep::undelivered_sweep(&sweep_pool, Utc::now()).await });
    locks::waiting_behind(&fx.pool, pid, 1).await;
    sqlx::query("update jobs set waiter_deadline=now()+interval '1 minute' where id=$1")
        .bind(id)
        .execute(&mut *gate)
        .await
        .unwrap();
    gate.commit().await.unwrap();
    assert_eq!(sweep.await.unwrap().unwrap(), 0);
    assert_eq!(fx.job(id).await.delivery, None);
}

/// Подбор берёт допуск заказчика раньше строки задачи: иначе он держит строку и ждёт
/// допуск, который встречная заявка/итог держит до строки. Держим допуск заказчика, пока
/// подбор обязан стоять на нём, и проверяем, что строка ещё свободна.
#[tokio::test]
async fn sweep_takes_the_caller_admission_before_the_job_row() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let id = job_id(&fx.run("job").await);
    let now = Utc::now();
    sqlx::query(
        "update jobs set delivery=null, waiter_instance=$2, waiter_deadline=$3 where id=$1",
    )
    .bind(id)
    .bind(inplace_jobs::hub_instance())
    .bind(now - chrono::TimeDelta::seconds(1))
    .execute(&fx.pool)
    .await
    .unwrap();
    fx.finished(fx.a, id, JobOutcome::Succeeded, Some(0)).await;
    let mut holder = db::begin(&fx.pool).await.unwrap();
    inplace_jobs::lock_admission(&mut holder, &[fx.conversation])
        .await
        .unwrap();
    let holder_pid = locks::pid(&mut holder).await;
    let sweep_pool = fx.pool.clone();
    let sweep = tokio::spawn(async move { sweep::undelivered_sweep(&sweep_pool, now).await });
    locks::waiting_behind(&fx.pool, holder_pid, 1).await;
    let row_free =
        sqlx::query_scalar::<_, Uuid>("select id from jobs where id=$1 for update nowait")
            .bind(id)
            .fetch_optional(&mut *holder)
            .await;
    holder.commit().await.unwrap();
    assert_eq!(sweep.await.unwrap().unwrap(), 1);
    assert!(
        row_free.is_ok(),
        "sweep took the job row before caller admission: {row_free:?}"
    );
    assert_eq!(fx.job(id).await.delivery.as_deref(), Some("message"));
    assert_eq!(fx.messages(id).await, 1);
    assert_eq!(sweep::undelivered_sweep(&fx.pool, now).await.unwrap(), 0);
    assert_eq!(fx.messages(id).await, 1);
}

/// Наблюдение можно менять в повторе, исполнение — нет; изменённый env отклоняется без
/// выдачи старого итога и без секрета в ошибке.
#[tokio::test]
async fn a_key_replay_allows_another_wait_but_rejects_changed_env() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let mut args = request();
    args["wait_seconds"] = json!(0);
    args["env"] = json!({"B": "2", "A": "1"});
    let pending = fx.call("job.run", args.clone()).await.unwrap();
    let id = job_id(&pending);
    let mut tx = db::begin(&fx.pool).await.unwrap();
    record_finish(&fx, &mut tx, id).await;
    tx.commit().await.unwrap();
    let mut observed = args.clone();
    observed["wait_seconds"] = json!(60);
    let replay = fx.call("job.run", observed).await.unwrap();
    assert_eq!(job_id(&replay), id);
    assert_eq!(replay["output_tail"], "result");
    let mut changed = args.clone();
    changed["env"] = json!({"A": "1", "B": "secret-value"});
    let conflict = fx.call("job.run", changed).await;
    assert!(conflict.is_err(), "changed env was accepted");
    let text = format!("{conflict:?}");
    assert!(!text.contains("secret-value"), "{text}");
    assert!(!text.contains("output_tail"), "{text}");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
    assert_eq!(fx.messages(id).await, 1);
}

/// Без ключа повтор распознаётся только по тому же id вызова; другая команда с тем же
/// вызовом тоже не получает старый результат.
#[tokio::test]
async fn a_call_id_replay_rejects_a_changed_command_without_the_old_output() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let caller = fx.caller();
    let args = json!({"workdir": "/tmp/w", "shell": "echo result", "wait_seconds": 0});
    let pending = session_tools::call(&fx.context, &caller, "job.run", args.clone())
        .await
        .unwrap();
    let id = job_id(&pending);
    let mut tx = db::begin(&fx.pool).await.unwrap();
    record_finish(&fx, &mut tx, id).await;
    tx.commit().await.unwrap();
    let mut changed = args.clone();
    changed["shell"] = json!("echo different");
    let conflict = session_tools::call(&fx.context, &caller, "job.run", changed).await;
    assert!(conflict.is_err(), "changed command was accepted");
    let text = format!("{conflict:?}");
    assert!(!text.contains("output_tail"), "{text}");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
    let replay = session_tools::call(&fx.context, &caller, "job.run", args)
        .await
        .unwrap();
    assert_eq!(job_id(&replay), id);
    assert_eq!(replay["output_tail"], "result");
}

/// Строка до миграции 0247 без отпечатка намерения сверяется по сохранённым полям: тот же
/// запуск повторяется, изменённая команда по-прежнему отклоняется без старого итога.
#[tokio::test]
async fn legacy_job_without_intent_hash_replays_and_rejects_changes() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let mut args = request();
    args["wait_seconds"] = json!(0);
    args["env"] = json!({"A": "1"});
    let pending = fx.call("job.run", args.clone()).await.unwrap();
    let id = job_id(&pending);
    sqlx::query("update jobs set request_intent_sha256=null where id=$1")
        .bind(id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let mut tx = db::begin(&fx.pool).await.unwrap();
    record_finish(&fx, &mut tx, id).await;
    tx.commit().await.unwrap();
    let replay = fx.call("job.run", args.clone()).await.unwrap();
    assert_eq!(job_id(&replay), id);
    assert_eq!(replay["output_tail"], "result");
    let mut changed = args;
    changed["shell"] = json!("echo different");
    let conflict = fx.call("job.run", changed).await;
    assert!(
        conflict.is_err(),
        "changed shell was accepted for a legacy row"
    );
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 1);
}

/// Если id вызова указывает на одну задачу, а ключ — на другую, повтор не выбирает
/// молча старую из них, а отклоняет неоднозначность как конфликт.
#[tokio::test]
async fn call_and_key_matches_must_agree_on_one_job() {
    let pool = canterlot_hub::testkit::db().await;
    let fx = Fx::new(pool).await;
    let first_caller = fx.caller();
    let first_args = json!({"workdir": "/tmp/w", "shell": "echo first", "wait_seconds": 0});
    let first = job_id(
        &session_tools::call(&fx.context, &first_caller, "job.run", first_args.clone())
            .await
            .unwrap(),
    );
    let second_caller = fx.caller();
    let second_args = json!({
        "workdir": "/tmp/w", "shell": "echo second", "wait_seconds": 0,
        "idempotency_key": "shared-key",
    });
    let second = job_id(
        &session_tools::call(&fx.context, &second_caller, "job.run", second_args.clone())
            .await
            .unwrap(),
    );
    let mut tx = db::begin(&fx.pool).await.unwrap();
    record_finish(&fx, &mut tx, first).await;
    tx.commit().await.unwrap();
    let mixed = Caller {
        owner_id: first_caller.owner_id,
        conversation_id: first_caller.conversation_id,
        execution_id: first_caller.execution_id,
        machine_id: first_caller.machine_id,
        call_id: first_caller.call_id,
    };
    let mut mixed_args = first_args;
    mixed_args["idempotency_key"] = json!("shared-key");
    let conflict = session_tools::call(&fx.context, &mixed, "job.run", mixed_args).await;
    assert!(conflict.is_err(), "ambiguous call and key were accepted");
    assert_eq!(fx.commands(fx.a, "start_inplace_job").await, 2);
    assert_eq!(
        fx.job(second).await.idempotency_key.as_deref(),
        Some("shared-key")
    );
}
