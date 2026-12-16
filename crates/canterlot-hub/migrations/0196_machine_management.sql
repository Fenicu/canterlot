-- Архив — только видимость в основном списке. Доступ определяет активный токен.
alter table machines
    add column archived boolean not null default false,
    add column management_revision bigint not null default 0;

-- Подтверждение относится к показанной машине и именно к тому поколению доступа.
-- Ротация через CLI или несущую тоже должна сделать старое подтверждение негодным.
create function bump_machine_access_revision() returns trigger
language plpgsql as $$
begin
    update machines set management_revision = management_revision + 1
        where id = case when tg_op = 'DELETE' then old.machine_id else new.machine_id end;
    return null;
end
$$;

create trigger machine_access_revision
    after insert or update of revoked_at or delete on machine_credentials
    for each row execute function bump_machine_access_revision();

create function bump_machine_card_revision() returns trigger
language plpgsql as $$
begin
    new.management_revision := old.management_revision + 1;
    return new;
end
$$;

create trigger machine_card_revision
    before update of archived, pending_enrollment, name, role, is_carrier, slot on machines
    for each row
    when ((old.archived, old.pending_enrollment, old.name, old.role, old.is_carrier, old.slot)
        is distinct from
          (new.archived, new.pending_enrollment, new.name, new.role, new.is_carrier, new.slot))
    execute function bump_machine_card_revision();
