-- Жизненный цикл выпусков: редакции обещания, этапы, решения владельца и доказательства.
-- Черновики без доски и ручной режим остаются доступными; история не зависит от
-- строк доски и разговора, а доказательства привязаны к точной редакции и сборке.

alter table requests drop constraint requests_kind_check;
alter table requests add constraint requests_kind_check
  check (kind in ('permission', 'question', 'spawn_approval', 'settings_change', 'cloud_window', 'release_change'));

alter table releases
  add column state text not null default 'draft'
    check (state in ('draft', 'agreed', 'in_progress', 'ready', 'published', 'closed', 'cancelled')),
  add column revision bigint not null default 1 check (revision > 0),
  add column agreed_revision bigint check (agreed_revision > 0),
  add column published_build_id text check (published_build_id is null or char_length(published_build_id) between 1 and 200),
  add column updated_at timestamptz not null default clock_timestamp();

alter table releases
  add constraint releases_agreed_revision check (
    (state = 'draft' and agreed_revision is null)
    or (state in ('agreed', 'in_progress', 'ready', 'published', 'closed')
        and agreed_revision is not null and agreed_revision <= revision)
    or (state = 'cancelled'
        and (agreed_revision is null or agreed_revision <= revision))
  );

-- Неизменяемая редакция обещания хранит точный снимок независимо от доски.
create table release_revisions (
  release_id uuid not null references releases(id) on delete cascade,
  revision bigint not null check (revision > 0),
  version text not null check (char_length(version) between 1 and 200),
  goal text not null check (octet_length(goal) between 1 and 4096),
  members jsonb not null
    check (jsonb_typeof(members) = 'array' and pg_column_size(members) <= 65536),
  created_at timestamptz not null default clock_timestamp(),
  primary key (release_id, revision)
);

insert into release_revisions(release_id, revision, version, goal, members, created_at)
select r.id, r.revision, r.version, r.goal,
  coalesce((
    select jsonb_agg(jsonb_build_object(
      'title', m.title,
      'acceptance', m.acceptance,
      'task_id', m.task_id,
      'revision', m.task_revision
    ) order by m.position)
    from release_members m where m.release_id = r.id
  ), '[]'::jsonb),
  r.created_at
from releases r;

-- История неизменяема: строки только добавляются, номер растёт в пределах выпуска.
create table release_history (
  release_id uuid not null references releases(id) on delete cascade,
  seq bigint not null check (seq > 0),
  owner_id uuid not null,
  memory_domain text not null check (memory_domain in ('work', 'personal')),
  project_id uuid,
  kind text not null check (kind in (
    'created',
    'edited',
    'frozen',
    'change_proposed',
    'change_approved',
    'change_refused',
    'change_stale',
    'stage_changed',
    'evidence_recorded',
    'published',
    'closed',
    'cancelled'
  )),
  revision bigint not null check (revision > 0),
  state text not null
    check (state in ('draft', 'agreed', 'in_progress', 'ready', 'published', 'closed', 'cancelled')),
  actor_kind text not null check (actor_kind in ('agent', 'owner', 'system')),
  actor_conversation_id uuid,
  request_id uuid,
  payload jsonb not null default '{}'::jsonb
    check (jsonb_typeof(payload) = 'object' and pg_column_size(payload) <= 65536),
  created_at timestamptz not null default clock_timestamp(),
  primary key (release_id, seq)
);

insert into release_history(
  release_id, seq, owner_id, memory_domain, project_id, kind, revision, state,
  actor_kind, actor_conversation_id, payload, created_at
)
select r.id, 1, r.owner_id, r.memory_domain, r.project_id, 'created', r.revision, 'draft',
  'agent', r.creator_id,
  jsonb_build_object(
    'version', r.version,
    'goal', r.goal,
    'task_count', (select count(*) from release_members m where m.release_id = r.id)
  ),
  r.created_at
from releases r;

create index release_history_release on release_history(release_id, seq desc);

-- Повтор изменяющей команды с тем же ключом возвращает сохранённый исход.
create table release_commands (
  owner_id uuid not null references owners(id) on delete cascade,
  memory_domain text not null check (memory_domain in ('work', 'personal')),
  conversation_id uuid not null,
  key_hash bytea not null,
  operation text not null check (operation in (
    'release.create', 'release.update', 'release.stage', 'release.evidence'
  )),
  request_hash bytea not null,
  result jsonb not null
    check (jsonb_typeof(result) = 'object' and pg_column_size(result) <= 131072),
  created_at timestamptz not null default clock_timestamp(),
  primary key (owner_id, memory_domain, conversation_id, key_hash)
);

-- Ручное свидетельство и проверенная публикация различаются источником и verified.
create table release_evidence (
  id uuid primary key,
  release_id uuid not null references releases(id) on delete cascade,
  owner_id uuid not null,
  memory_domain text not null check (memory_domain in ('work', 'personal')),
  project_id uuid,
  revision bigint not null check (revision > 0),
  kind text not null check (kind in ('readiness', 'publication')),
  source text not null check (source in ('manual', 'trusted')),
  verified boolean not null default false,
  member_position integer check (member_position is null or member_position >= 0),
  build_id text check (build_id is null or char_length(build_id) between 1 and 200),
  note text check (note is null or octet_length(note) between 1 and 1024),
  actor_conversation_id uuid,
  recorded_at timestamptz not null default clock_timestamp(),
  check (verified = (kind = 'publication' and source = 'trusted')),
  check (
    (kind = 'readiness' and source = 'manual' and member_position is not null and build_id is null)
    or (kind = 'publication' and member_position is null and build_id is not null)
  ),
  foreign key (release_id, revision) references release_revisions (release_id, revision) on delete cascade
);

create index release_evidence_current
  on release_evidence(release_id, revision, kind, recorded_at desc);
