fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Генерация зависит ровно от этих файлов и этого скрипта: без явных
    // указаний долговременный кэш сборки может переиспользовать старый
    // бинарник скрипта с прежним списком skip_debug.
    for path in [
        "build.rs",
        "proto/canterlot/worker/v1/worker.proto",
        "proto/canterlot/worker/v1/ipc.proto",
        "proto/canterlot/enroll/v1/enroll.proto",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    tonic_prost_build::configure()
        .extern_path(".canterlot.worker.v1", "crate::worker::v1")
        // Размер варианта растёт с аддитивными полями команды: форму oneof не меняем.
        .type_attribute(
            ".canterlot.worker.ipc.v1.ControlToSupervisor.msg",
            "#[allow(clippy::large_enum_variant)]",
        )
        .build_server(false)
        .build_client(false)
        // Защищённые конверты: Debug пишется вручную в redacted_debug.rs,
        // сырой nonce и вложенные пути в отладочный вывод не попадают.
        .skip_debug([
            ".canterlot.worker.ipc.v1.Deliver",
            ".canterlot.worker.ipc.v1.LocalFile",
            ".canterlot.worker.ipc.v1.Attach",
            ".canterlot.worker.ipc.v1.Ownership",
            ".canterlot.worker.ipc.v1.AgentCall",
            ".canterlot.worker.ipc.v1.AgentCallResult",
            ".canterlot.worker.ipc.v1.GoalRequest",
            ".canterlot.worker.ipc.v1.GuardedStart",
            ".canterlot.worker.ipc.v1.GuardedInput",
            ".canterlot.worker.ipc.v1.GoStart",
            ".canterlot.worker.ipc.v1.GoDeliver",
            ".canterlot.worker.ipc.v1.GoNativeStart",
            ".canterlot.worker.ipc.v1.GoNativeDeliver",
            ".canterlot.worker.ipc.v1.GoNativeCompact",
            ".canterlot.worker.ipc.v1.GoNativeInputDelivery",
            ".canterlot.worker.ipc.v1.GoNativeInputReconcileRequest",
            ".canterlot.worker.ipc.v1.GoNativeInputReconcileReply",
        ])
        .compile_protos(&["proto/canterlot/worker/v1/ipc.proto"], &["proto"])?;
    tonic_prost_build::configure()
        // Сохраняем форму существующего oneof при аддитивном расширении команд.
        .type_attribute(
            ".canterlot.worker.v1.ControlDown.msg",
            "#[allow(clippy::large_enum_variant)]",
        )
        // `Hello` растёт аддитивно (эпоха хранилища): форма oneof не меняется,
        // и вариант с `Hello` больше остальных в обоих потоках.
        .type_attribute(
            ".canterlot.worker.v1.ControlUp.msg",
            "#[allow(clippy::large_enum_variant)]",
        )
        .type_attribute(
            ".canterlot.worker.v1.DataUp.msg",
            "#[allow(clippy::large_enum_variant)]",
        )
        // `StartExecution` растёт аддитивно (рецепт форка): форма oneof команды не меняется.
        .type_attribute(
            ".canterlot.worker.v1.Command.kind",
            "#[allow(clippy::large_enum_variant)]",
        )
        // `MediaHeader` растёт аддитивно (журнал задачи): форма oneof не меняется.
        .type_attribute(
            ".canterlot.worker.v1.MediaChunk.part",
            "#[allow(clippy::large_enum_variant)]",
        )
        .skip_debug([
            ".canterlot.worker.v1.Hello",
            ".canterlot.worker.v1.Accepted",
            ".canterlot.worker.v1.DeliverDecision",
            ".canterlot.worker.v1.RequestOpened",
            ".canterlot.worker.v1.TodoItem",
            ".canterlot.worker.v1.TodoUpdated",
            ".canterlot.worker.v1.PromptSuggested",
            ".canterlot.worker.v1.BackgroundTask",
            ".canterlot.worker.v1.DecisionApplied",
            ".canterlot.worker.v1.TextBlock",
            ".canterlot.worker.v1.DeliverInput",
            ".canterlot.worker.v1.SteerInput",
            ".canterlot.worker.v1.Command",
            ".canterlot.worker.v1.NamedGoCommandOutcome",
            ".canterlot.worker.v1.NativeGoCommandOutcome",
            ".canterlot.worker.v1.BlockDelta",
            ".canterlot.worker.v1.BlockFinal",
            ".canterlot.worker.v1.BlockStarted",
            ".canterlot.worker.v1.PhaseChanged",
            ".canterlot.worker.v1.AttachmentRef",
            ".canterlot.worker.v1.AttachmentChunk",
            ".canterlot.worker.v1.MediaChunk",
            ".canterlot.worker.v1.Instructions",
            ".canterlot.worker.v1.AgentCallRequest",
            ".canterlot.worker.v1.AgentCallResponse",
            ".canterlot.worker.v1.SuggestWorkdirs",
            ".canterlot.worker.v1.WorkdirSuggestions",
            ".canterlot.worker.v1.ReadOwnerInstructions",
            ".canterlot.worker.v1.McpConfigRequest",
            ".canterlot.worker.v1.McpSecretPair",
            ".canterlot.worker.v1.OwnerInstructionsOverview",
            ".canterlot.worker.v1.OwnerInstructionsFile",
            ".canterlot.worker.v1.WriteOwnerInstructions",
            ".canterlot.worker.v1.ProjectInstructionsRequest",
            ".canterlot.worker.v1.ProjectInstructionsReply",
            ".canterlot.worker.v1.WorktreeSpec",
            ".canterlot.worker.v1.RemoveWorktree",
            ".canterlot.worker.v1.GitCommit",
            ".canterlot.worker.v1.GitFile",
            ".canterlot.worker.v1.GitFacts",
            ".canterlot.worker.v1.BranchMerge",
            ".canterlot.worker.v1.ProbePath",
            ".canterlot.worker.v1.PathProbeExists",
            ".canterlot.worker.v1.DiskHotspot",
            ".canterlot.worker.v1.SecretDeliver",
            ".canterlot.worker.v1.RevokeSecret",
            ".canterlot.worker.v1.SecretDelivered",
            ".canterlot.worker.v1.SecretFailed",
            ".canterlot.worker.v1.SecretRemoved",
            ".canterlot.worker.v1.SecretRemoveFailed",
            ".canterlot.worker.v1.GoalState",
            ".canterlot.worker.v1.GoalChanged",
            ".canterlot.worker.v1.GoalCommand",
            ".canterlot.worker.v1.StartInPlaceJob",
            ".canterlot.worker.v1.JobLogChunk",
            ".canterlot.worker.v1.JobFinished",
            ".canterlot.worker.v1.RunnerToken",
            ".canterlot.worker.v1.OwnerJobSubmit",
            ".canterlot.worker.v1.OwnerJobFinished",
            ".canterlot.worker.v1.OpenCodeLoginState",
            ".canterlot.worker.v1.NativeChildBinding",
            ".canterlot.worker.v1.GuardedStart",
            ".canterlot.worker.v1.GuardedInput",
            ".canterlot.worker.v1.GoExecutionBinding",
            ".canterlot.worker.v1.GoStart",
            ".canterlot.worker.v1.GoInput",
            ".canterlot.worker.v1.GoSteer",
            ".canterlot.worker.v1.GoNativeExecutionBinding",
            ".canterlot.worker.v1.GoNativeStart",
            ".canterlot.worker.v1.GoNativeInput",
            ".canterlot.worker.v1.GoNativeSteer",
            ".canterlot.worker.v1.GoNativeCompact",
            ".canterlot.worker.v1.GoNativeInputProbe",
            ".canterlot.worker.v1.GoNativeInputReadinessReply",
            ".canterlot.worker.v1.GoNativeInputDelivery",
            ".canterlot.worker.v1.GoNativeInputObservation",
            ".canterlot.worker.v1.GoNativeInputSjEvidence",
            ".canterlot.worker.v1.GoNativeInputReconcileRequest",
            ".canterlot.worker.v1.GoNativeInputReconcileReply",
            ".canterlot.worker.v1.GoUsagePoll",
            ".canterlot.worker.v1.GoUsagePollResult",
            ".canterlot.worker.v1.RequestSessionCatalog",
            ".canterlot.worker.v1.SessionCatalogReply",
            ".canterlot.worker.v1.SessionCatalogEntry",
        ])
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/canterlot/worker/v1/worker.proto"], &["proto"])?;
    tonic_prost_build::configure()
        // Код и токен не должны попасть в журнал через `{:?}`: Debug пишется вручную.
        .skip_debug([
            ".canterlot.enroll.v1.JoinRequest",
            ".canterlot.enroll.v1.JoinResponse",
        ])
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/canterlot/enroll/v1/enroll.proto"], &["proto"])?;
    Ok(())
}
