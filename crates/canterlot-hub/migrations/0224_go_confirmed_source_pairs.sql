-- Непрерывность объявления управляемого профиля. Поддерживаемая ротация
-- требует подтверждения той же подписки на воркере и сохраняет UUID профиля.
-- Удаление строки, замена профиля и новое восстановление начинают новую цепочку.
alter table go_profile_sources
  add column declaration_lineage uuid not null default gen_random_uuid();

create function preserve_go_declaration_lineage() returns trigger language plpgsql as $$
begin
  if old.machine_id = new.machine_id
     and old.account = new.account
     and old.profile_id = new.profile_id
     and old.restore_generation = new.restore_generation
     and (
       (old.binding_revision = new.binding_revision and old.account_revision = new.account_revision)
       or (old.binding_revision <> new.binding_revision
           and new.account_revision - old.account_revision = 1)
     ) then
    new.declaration_lineage := old.declaration_lineage;
  else
    new.declaration_lineage := gen_random_uuid();
  end if;
  return new;
end;
$$;

create trigger go_declaration_lineage
  before update on go_profile_sources for each row execute function preserve_go_declaration_lineage();

-- Здесь только подтверждения, выполненные после миграции. Записи переживают
-- исчезновение машины, объявления и жизненного цикла пары.
create table go_confirmed_source_pins (
  id bigint generated always as identity primary key,
  owner_id uuid not null references owners(id) on delete cascade,
  restore_generation uuid not null,
  account text not null check (account ~ '^[a-z0-9-]{1,40}$'),
  machine_id uuid not null,
  profile_id uuid not null,
  binding_revision uuid not null,
  account_revision bigint not null check (account_revision > 0),
  declaration_lineage uuid not null,
  activation_epoch uuid not null,
  confirmation_id uuid not null,
  unique (owner_id, restore_generation, account, activation_epoch),
  unique (owner_id, restore_generation, id)
);

-- Более раннее подтверждение могло пережить ротацию. Храним точную ревизию
-- его объявления на момент второго подтверждения, а не только начальную.
create table go_confirmed_source_edges (
  owner_id uuid not null,
  restore_generation uuid not null,
  earlier_pin bigint not null,
  later_pin bigint not null check (earlier_pin < later_pin),
  earlier_binding_revision uuid not null,
  earlier_account_revision bigint not null check (earlier_account_revision > 0),
  primary key (owner_id, restore_generation, earlier_pin, later_pin),
  foreign key (owner_id, restore_generation, earlier_pin)
    references go_confirmed_source_pins(owner_id, restore_generation, id) on delete cascade,
  foreign key (owner_id, restore_generation, later_pin)
    references go_confirmed_source_pins(owner_id, restore_generation, id) on delete cascade
);

create index go_confirmed_source_edges_later
  on go_confirmed_source_edges (owner_id, restore_generation, later_pin);

-- Для сопоставления под замком владельца. Отчёт машины берёт тот же замок
-- до публикации объявлений и согласования опросчика.
create view go_current_managed_named_sources as
select q.owner_id, q.account, q.activation_epoch, q.confirmation_id,
       s.machine_id, s.profile_id, s.binding_revision, s.account_revision,
       s.declaration_lineage, s.restore_generation, s.connection_id
  from quota_pair_lifecycle q
  join go_profile_sources s on s.machine_id=q.polling_machine_id and s.account=q.account
  join machines m on m.id=s.machine_id and m.owner_id=q.owner_id
  join installation i on i.restore_generation=s.restore_generation
  join go_account_revisions r on r.machine_id=s.machine_id and r.account=s.account
                              and r.revision=s.account_revision
  join go_usage_poll_state p on (p.owner_id,p.provider,p.account)=(q.owner_id,q.provider,q.account)
                            and (p.source_machine_id,p.source_profile_id,p.source_binding_revision)
                                =(s.machine_id,s.profile_id,s.binding_revision)
 where q.provider='opencode' and q.mode='named' and q.activation_epoch is not null
   and q.confirmation_id is not null and s.source_state='ready'
   and s.connection_id <> '00000000-0000-0000-0000-000000000000'::uuid
   and not exists (
       select 1 from go_profile_sources other
       join machines om on om.id=other.machine_id and om.owner_id=q.owner_id
       where other.account=q.account and other.machine_id<>s.machine_id
   );
