-- Происхождение подтверждает владелец отдельно для каждой машины. Путь
-- проверяется только внутри выданного допуска, сам по себе прав не даёт.
create table release_projects (
    id uuid primary key,
    owner_id uuid not null references owners(id) on delete cascade,
    memory_domain text not null check (memory_domain in ('work', 'personal')),
    unique (id, owner_id, memory_domain)
);

create table release_origins (
    project_id uuid not null references release_projects(id) on delete cascade,
    machine_id uuid not null,
    repository_id uuid not null,
    primary key (project_id, machine_id),
    unique (machine_id, repository_id)
);

-- Допуск конкретному разговору не наследуется и не переезжает с доской.
-- Идентификаторы без FK на чат и машину сохраняют основание после удаления.
create table release_bindings (
    conversation_id uuid primary key,
    project_id uuid not null,
    machine_id uuid not null,
    workdir text not null check (workdir <> ''),
    confirmed_at timestamptz not null default clock_timestamp(),
    revoked_at timestamptz,
    unique (conversation_id, project_id),
    foreign key (project_id, machine_id) references release_origins on delete cascade
);

-- Первая редакция и чек создания не зависят от последующих правок доски.
-- При отсутствии проекта пространство ручных меток ограничено разговором.
create table releases (
    id uuid primary key,
    owner_id uuid not null references owners(id) on delete cascade,
    memory_domain text not null check (memory_domain in ('work', 'personal')),
    creator_id uuid not null,
    project_id uuid,
    version text not null check (char_length(version) between 1 and 200),
    version_key text collate "C" generated always as
        (normalize(casefold(version collate pg_unicode_fast), NFC)) stored,
    goal text not null check (octet_length(goal) between 1 and 4096),
    key_hash bytea not null,
    request_hash bytea not null,
    created_at timestamptz not null default clock_timestamp(),
    unique (owner_id, memory_domain, creator_id, key_hash),
    unique (id, project_id),
    foreign key (project_id, owner_id, memory_domain) references release_projects (id, owner_id, memory_domain) on delete cascade,
    foreign key (creator_id, project_id) references release_bindings (conversation_id, project_id) on delete cascade
);
create unique index releases_project_version on releases(project_id, version_key) where project_id is not null;
create unique index releases_manual_version on releases(owner_id, memory_domain, creator_id, version_key) where project_id is null;
create index releases_project_list on releases(project_id, id desc);

-- UUID строки plan_tasks не меняется при перенумерации. Не ставим FK на
-- строку доски: при каскадном удалении разговора обещание не должно исчезнуть.
create table release_task_origins (
    task_id uuid primary key,
    project_id uuid not null,
    origin_conversation_id uuid not null,
    unique (task_id, project_id),
    foreign key (origin_conversation_id, project_id) references release_bindings (conversation_id, project_id) on delete cascade
);

-- Отдельный текст обещания, без заголовков, заметок, отчётов или блоков чата.
create table release_members (
    release_id uuid not null references releases(id) on delete cascade,
    position integer not null check (position >= 0),
    title text not null check (char_length(title) between 1 and 200),
    acceptance text check (octet_length(acceptance) between 1 and 2048),
    task_id uuid,
    task_revision bigint check (task_revision > 0),
    project_id uuid,
    controlling boolean not null,
    primary key (release_id, position),
    check ((task_id is null) = (task_revision is null) and (task_id is null) = (project_id is null)),
    check (not controlling or task_id is not null),
    foreign key (release_id, project_id) references releases (id, project_id) on delete cascade,
    foreign key (task_id, project_id) references release_task_origins (task_id, project_id) on delete cascade
);
create unique index release_one_controller on release_members(task_id) where controlling;
