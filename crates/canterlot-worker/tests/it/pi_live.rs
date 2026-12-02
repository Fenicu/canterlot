#![forbid(unsafe_code)]

//! L2: настоящий `pi` через загрузчик canterlot и адаптер. Временный HOME, каталог
//! агента и сессии; провайдер — заглушка OpenAI на loopback. Каталог владельца
//! `~/.pi/agent` не читается и не пишется. Тест не входит в check.sh:
//!
//! ```text
//! cargo test -p canterlot-worker --features pi-live --test it pi_live -- --ignored --test-threads=1
//! ```

use canterlot_worker::{
    adapter::{
        Adapter, AdapterEvent, CloseMode, InstructionMode, InstructionSpec, RunEnd, StartSpec,
        Transmission, TransmitOutcome, pi::PiAdapter,
    },
    config::PiConfig,
    containment::TreeContainment,
};
use std::{ffi::OsString, path::PathBuf, time::Duration};
use uuid::Uuid;

use crate::opencode_stub::Reply;
use crate::pi_lab::Lab;

const WAIT: Duration = Duration::from_secs(90);

fn instructions() -> InstructionSpec {
    InstructionSpec {
        mode: InstructionMode::Clean,
        text: String::new(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    }
}

fn cfg(lab: &Lab) -> PiConfig {
    PiConfig {
        executable: crate::pi_lab::pi_executable(),
        agent_dir: Some(lab.agent.clone()),
        package_dir: Some(lab.install.package_dir.clone()),
        node: Some(lab.install.node.clone()),
        ..PiConfig::default()
    }
}

fn overrides(lab: &Lab) -> Vec<(OsString, OsString)> {
    vec![
        ("HOME".into(), lab.home.clone().into_os_string()),
        (
            "XDG_DATA_HOME".into(),
            lab.home.join(".local/share").into_os_string(),
        ),
        ("TMPDIR".into(), lab.tmp.clone().into_os_string()),
    ]
}

struct Bench {
    lab: Lab,
    group: TreeContainment,
    adapter: PiAdapter,
    spec: StartSpec,
}

impl Bench {
    fn new(lab: Lab, execution: Uuid) -> Self {
        let adapter = PiAdapter::new(cfg(&lab), lab.exec.clone(), Duration::from_secs(10))
            .with_ready_wait(WAIT)
            .with_data_dir(lab.exec.clone())
            .with_env(overrides(&lab));
        let spec = StartSpec {
            execution_id: execution,
            generation: 1,
            workdir: lab.root.path().to_path_buf(),
            native_conversation_id: None,
            profile: "pi".into(),
            model: "mock/m".into(),
            effort: "low".into(),
            permission_mode: "owner".into(),
            instructions: instructions(),
            isolate_mcp: false,
            prompt_suggestions: false,
            disable_claude_auto_memory: false,
            fork: None,
        };
        Self {
            lab,
            group: TreeContainment::new().unwrap(),
            adapter,
            spec,
        }
    }

    async fn start(&mut self) -> canterlot_worker::adapter::Started {
        tokio::time::timeout(WAIT, self.adapter.start(&self.spec, &self.group))
            .await
            .expect("start must finish")
            .expect("start")
    }

    async fn event(&mut self) -> AdapterEvent {
        tokio::time::timeout(WAIT, self.adapter.next_event())
            .await
            .expect("adapter event")
    }

    async fn until_finished(&mut self) -> Vec<AdapterEvent> {
        let mut events = Vec::new();
        loop {
            let event = self.event().await;
            let done = matches!(event, AdapterEvent::RunFinished { .. });
            events.push(event);
            if done {
                return events;
            }
        }
    }

    fn input(&self, text: &str) -> Transmission {
        Transmission {
            command_id: Uuid::now_v7(),
            attempt: 1,
            text: text.into(),
            files: vec![],
            settings: None,
        }
    }

    async fn transmit(&mut self, text: &str) {
        let input = self.input(text);
        match tokio::time::timeout(WAIT, self.adapter.transmit(&input, &self.group))
            .await
            .expect("transmit")
        {
            TransmitOutcome::Accepted(_) => {}
            other => panic!("transmit: {other:?}"),
        }
    }

    async fn close(&mut self) {
        tokio::time::timeout(WAIT, self.adapter.close(CloseMode::Graceful, &self.group))
            .await
            .expect("close")
            .expect("close");
    }
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn first_turn_tool_interrupt_and_resume_after_restart() {
    let lab = Lab::start(vec![
        Reply::tool("bash", serde_json::json!({"command": "printf TOOL_OK"})),
        Reply::text("Done."),
        Reply::Paced {
            chunks: vec![
                "alpha ".into(),
                "beta ".into(),
                "gamma ".into(),
                "delta".into(),
            ],
            pause_ms: 800,
        },
        Reply::text("resumed"),
    ])
    .await;
    let execution = Uuid::now_v7();
    let mut bench = Bench::new(lab, execution);
    let started = bench.start().await;
    let session = started.native_conversation_id.clone();

    bench.transmit("Run the tool").await;
    let events = bench.until_finished().await;
    let end = events
        .iter()
        .find_map(|event| match event {
            AdapterEvent::RunFinished { end, .. } => Some(*end),
            _ => None,
        })
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "TOOL_OK"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "Done."
    )));
    assert!(PathBuf::from(&session).is_file(), "{session}");

    bench.transmit("Stream").await;
    // Первая дельта доказывает, что ход идёт: прерываем между кусками заглушки.
    loop {
        if matches!(
            bench.event().await,
            AdapterEvent::BlockDelta { .. } | AdapterEvent::BlockFinal { .. }
        ) {
            break;
        }
    }
    assert!(matches!(
        bench.adapter.interrupt().await,
        canterlot_worker::adapter::InterruptOutcome::Acknowledged
    ));
    let events = bench.until_finished().await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::RunFinished {
            end: RunEnd::Interrupted,
            ..
        }
    )));
    // Процесс пережил прерывание: тот же адаптер принял бы ещё ввод.
    bench.close().await;

    // Перезапуск воркера: новый процесс продолжает тот же файл.
    let mut restart = Bench::new(bench.lab, Uuid::now_v7());
    restart.spec.native_conversation_id = Some(session.clone());
    let resumed = restart.start().await;
    assert_eq!(resumed.native_conversation_id, session);
    restart.transmit("Continue").await;
    let events = restart.until_finished().await;
    assert!(events.iter().any(|event| matches!(
        event,
        AdapterEvent::BlockFinal { text, .. } if text == "resumed"
    )));
    restart.close().await;
}
