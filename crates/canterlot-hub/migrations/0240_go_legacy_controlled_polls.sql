-- Повторное закрытие допуска не устраняет промежуток без ограждения.
alter table go_legacy_admission_closed
  add column fence uuid not null default gen_random_uuid();

-- Первоначальный снимок неизменен. Отдельно учитываем только последний
-- последовательный резерв внутри независимо проверенной изоляции.
alter table go_legacy_retirement
  add column fence uuid,
  add column poll_route jsonb,
  add column named_sources jsonb,
  add column applied_generation uuid,
  add column frame_delivered boolean,
  add constraint go_legacy_poll_isolation check (
    (poll_route is null and named_sources is null and applied_generation is null)
    or (verified_at is not null and poll_route is not null and named_sources is not null
        and coalesce(length(poll_route->>'account'), 0) > 0
        and generations ? (poll_route->>'account')
        and not (named_sources ? (poll_route->>'account')))
  ),
  add constraint go_legacy_poll_settlement check (
    applied_generation is not null or frame_delivered is null
  );

-- Нужны точные привязки всех действующих пар, включая эпоху и историю объявления.
-- Замена потока источника отдельно требует свежего ACK по его живому адресу.
create function go_legacy_named_scope(scope_owner uuid)
returns jsonb language sql stable as $$
  select jsonb_object_agg(s.account, to_jsonb(s) - 'connection_id')
  from go_current_managed_named_sources s where s.owner_id=scope_owner
  having count(*)=(select count(*) from quota_pair_lifecycle
                   where owner_id=scope_owner and provider='opencode' and mode='named')
$$;

-- У ожидающего запроса нет применённых резервов. После приёма только
-- проверенный точный адрес может продвинуться, общий адрес сверяется всегда.
create or replace function go_legacy_current_check(scope_owner uuid, scope_machine uuid, instance uuid)
returns setof go_legacy_retirement language sql stable as $$
  select r.* from (
    select * from go_legacy_retirement
    where owner_id=scope_owner and machine_id=scope_machine and hub_instance=instance
    order by sequence desc limit 1
  ) r
  join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
  join installation i on i.owner_id=r.owner_id
  join go_legacy_admission_closed c on c.owner_id=r.owner_id and c.fence=r.fence
  where r.installation_id=i.installation_id and r.restore_generation=i.restore_generation
    and r.database_oid=(select oid from pg_database where datname=current_database())
    and r.postmaster_start=pg_postmaster_start_time()
    and r.journal_id is not distinct from m.cj_journal_id
    and (r.poll_route is null or r.named_sources=go_legacy_named_scope(r.owner_id))
    and (r.applied_generation is null or r.frame_delivered is not null)
    and go_legacy_exposure_generations(r.owner_id, r.machine_id) =
        case when r.applied_generation is null then r.generations
             else r.generations || jsonb_build_object(r.poll_route->>'account', r.applied_generation)
        end
$$;

-- Изоляция разрешённого канала не служит квитанцией остановки этого же адреса.
create or replace function go_legacy_current_retirement(scope_owner uuid, scope_machine uuid, instance uuid)
returns uuid language sql stable as $$
  select challenge from go_legacy_current_check(scope_owner, scope_machine, instance)
  where verified_at is not null and poll_route is null
$$;
