-- До подтверждения запуска бриф не является командой или вводом в очереди.
-- Строка хранит его только до переноса в обычную ленту этого разговора.
create table go_native_delegate_tasks (
    conversation_id uuid primary key references conversations(id) on delete cascade,
    start_command_id uuid not null unique references go_native_reservations(command_id) on delete cascade,
    data_key uuid not null,
    deadline timestamptz not null,
    chain_depth integer not null check (chain_depth >= 0),
    state text not null default 'pending' check (state in ('pending','input','held')),
    brief text check (brief is null or octet_length(brief) between 1 and 65536),
    input_id uuid,
    check (
        (state='pending' and brief is not null and input_id is null)
        or (state='input' and brief is null and input_id is not null)
        or state='held'
    )
);

create index go_native_delegate_tasks_unconfirmed
    on go_native_delegate_tasks(deadline) where state in ('pending','input');
