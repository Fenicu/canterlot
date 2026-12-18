//! Группа `it_sessions`: сессии и разговоры, лента и приём, история и блоки, gRPC и WSS.
//!
//! Модули остаются на своих местах в `tests/it/`, корень только объявляет их долю. Так правка
//! одного модуля пересобирает эту группу, а не общий стоблочный бинарник `it`.

#![forbid(unsafe_code)]

// Поддержка общая для всех бинарников: в этой группе часть её не нужна.
#[allow(dead_code)]
#[path = "it/support/mod.rs"]
mod support;

#[path = "it/activity.rs"]
mod activity;
#[path = "it/blocks.rs"]
mod blocks;
#[path = "it/codex_sandbox.rs"]
mod codex_sandbox;
#[path = "it/compaction.rs"]
mod compaction;
#[path = "it/composer_drafts.rs"]
mod composer_drafts;
#[path = "it/conversation_delete.rs"]
mod conversation_delete;
#[path = "it/conversation_trash.rs"]
mod conversation_trash;
#[path = "it/conversations_api.rs"]
mod conversations_api;
#[path = "it/conversations_pi.rs"]
mod conversations_pi;
#[path = "it/derived.rs"]
mod derived;
#[path = "it/edit_input.rs"]
mod edit_input;
#[path = "it/event_schema.rs"]
mod event_schema;
#[path = "it/events.rs"]
mod events;
#[path = "it/forwarded_attachment_delete.rs"]
mod forwarded_attachment_delete;
#[path = "it/go_named_blocks.rs"]
mod go_named_blocks;
#[path = "it/go_named_outcome.rs"]
mod go_named_outcome;
#[path = "it/go_named_steer.rs"]
mod go_named_steer;
#[path = "it/go_owner_chat.rs"]
mod go_owner_chat;
#[path = "it/go_owner_review_485.rs"]
mod go_owner_review_485;
#[path = "it/go_usage_poll.rs"]
mod go_usage_poll;
#[path = "it/grpc_attachments.rs"]
mod grpc_attachments;
#[path = "it/grpc_session.rs"]
mod grpc_session;
#[path = "it/history.rs"]
mod history;
#[path = "it/history_search.rs"]
mod history_search;
#[path = "it/ingest.rs"]
mod ingest;
#[path = "it/inline_suggestion.rs"]
mod inline_suggestion;
#[path = "it/model_usage.rs"]
mod model_usage;
#[path = "it/model_usage_http.rs"]
mod model_usage_http;
#[path = "it/rewind.rs"]
mod rewind;
#[path = "it/session_accept.rs"]
mod session_accept;
#[path = "it/session_api.rs"]
mod session_api;
#[path = "it/session_branch.rs"]
mod session_branch;
#[path = "it/session_branch_native.rs"]
mod session_branch_native;
#[path = "it/session_domains.rs"]
mod session_domains;
#[path = "it/session_send.rs"]
mod session_send;
#[path = "it/session_spawn.rs"]
mod session_spawn;
#[path = "it/session_subs.rs"]
mod session_subs;
#[path = "it/session_summary.rs"]
mod session_summary;
#[path = "it/session_tools_read.rs"]
mod session_tools_read;
#[path = "it/session_usage.rs"]
mod session_usage;
#[path = "it/session_wait.rs"]
mod session_wait;
#[path = "it/side_chat.rs"]
mod side_chat;
#[path = "it/snapshot_boundary.rs"]
mod snapshot_boundary;
#[path = "it/submit.rs"]
mod submit;
#[path = "it/todos_integration.rs"]
mod todos_integration;
#[cfg(all(feature = "testkit", feature = "fault-injection"))]
#[path = "it/ws.rs"]
mod ws;
