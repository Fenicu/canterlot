-- Доказательство полного чтения настройки для безопасного предложения замены.
-- Хранится на хабе, а не в памяти процесса: рестарт, потеря курсора или вытеснение
-- не должны открывать обход проверки. Приватное основание (сырое значение со скрытыми
-- полями и ревизией) лежит только в этой доверенной таблице и наружу не отдаётся.
create table settings_read_proofs (
    token text primary key,
    owner_id uuid not null references owners(id) on delete cascade,
    conversation_id uuid not null references conversations(id) on delete cascade,
    execution_id uuid not null,
    machine_id uuid not null,
    setting_kind text not null,
    resource_id uuid,
    role_fingerprint text not null,
    access_fingerprint text not null,
    projection_hash text not null,
    visible_revision bigint not null,
    basis_hash text not null,
    basis jsonb not null,
    issued_at timestamptz not null default clock_timestamp(),
    expires_at timestamptz not null
);

create index settings_read_proofs_expiry on settings_read_proofs (expires_at);
create index settings_read_proofs_conversation on settings_read_proofs (conversation_id);

-- Последнее состояние чтения по субъекту и предмету: частичное чтение ставит
-- отметку, показывающую, что старый путь без доказательства больше не является
-- достаточным до нового полного чтения. Отметка переживает рестарт процесса.
create table settings_read_states (
    owner_id uuid not null,
    conversation_id uuid not null references conversations(id) on delete cascade,
    execution_id uuid not null,
    setting_kind text not null,
    resource_id uuid not null default '00000000-0000-0000-0000-000000000000',
    complete boolean not null,
    updated_at timestamptz not null default clock_timestamp(),
    primary key (owner_id, conversation_id, execution_id, setting_kind, resource_id)
);

-- Приватное основание конкретной открытой карточки: по нему применение карточки
-- сверяет живое состояние под замком и сохраняет скрытые значения. Само основание
-- не попадает в payload запроса, события или карточку владельцу.
create table settings_proposal_bases (
    request_id uuid primary key references requests(id) on delete cascade,
    proof_token text,
    owner_id uuid not null,
    conversation_id uuid not null,
    execution_id uuid not null,
    machine_id uuid not null,
    setting_kind text not null,
    resource_id uuid,
    role_fingerprint text not null,
    access_fingerprint text not null,
    projection_hash text not null,
    visible_revision bigint not null,
    basis_hash text not null,
    basis jsonb not null,
    created_at timestamptz not null default clock_timestamp()
);
