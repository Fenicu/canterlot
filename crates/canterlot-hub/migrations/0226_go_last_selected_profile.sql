-- UUID последнего выбранного профиля нужен только для сверки прав после
-- исчезновения источника. Ни метка, ни права, ни старый замер его не заполняют.
alter table go_usage_poll_state
  add column last_selected_profile_id uuid
    check (last_selected_profile_id <> '00000000-0000-0000-0000-000000000000'::uuid);

-- Первый неготовый отчёт другой машины мог появиться без сверки пары.
-- Он не опровергает сохранённый выбор, если готовое объявление одно и совпадает.
with current_ready_declarations as (
  select m.owner_id, s.account, s.machine_id, s.profile_id, s.binding_revision,
         count(*) over (partition by m.owner_id, s.account) as declaration_count
    from go_profile_sources s
    join machines m on m.id=s.machine_id
    join installation i on i.restore_generation=s.restore_generation
    join go_account_revisions r on r.machine_id=s.machine_id and r.account=s.account
                              and r.revision=s.account_revision
   where s.source_state='ready'
)
update go_usage_poll_state p
   set last_selected_profile_id=d.profile_id
  from current_ready_declarations d
 where d.owner_id=p.owner_id and d.account=p.account and p.provider='opencode'
   and d.declaration_count=1
   and (p.source_machine_id, p.source_profile_id, p.source_binding_revision)
       = (d.machine_id, d.profile_id, d.binding_revision);

-- Запись выбранного источника и его UUID для сверки прав не расходятся.
-- При снятии источника прежний UUID остаётся в строке пары.
create function go_remember_selected_profile() returns trigger language plpgsql as $$
begin
  new.last_selected_profile_id := new.source_profile_id;
  return new;
end;
$$;

create trigger go_remember_selected_profile
  before update of source_profile_id on go_usage_poll_state
  for each row when (new.source_profile_id is not null)
  execute function go_remember_selected_profile();
