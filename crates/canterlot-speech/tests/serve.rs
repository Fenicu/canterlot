//! Служба целиком: бинарник `serve` с ложным движком в дочернем процессе, протокол
//! по настоящему unix-сокету.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::net::UnixStream;

use canterlot_speech::config::file_sha256;
use canterlot_speech::frame::{self, Frame, KIND_AUDIO, KIND_JSON, ReadLimits};

const BIN: &str = env!("CARGO_BIN_EXE_canterlot-speech");

struct Service {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    log: PathBuf,
    child: Child,
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Service {
    /// `extra` — строки TOML верхнего уровня, `limits` — содержимое `[limits]`.
    fn launch(fake: &str, extra: &str, limits: &str) -> Service {
        let dir = tempfile::Builder::new()
            .prefix("cs")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::write(dir.path().join("v.gguf"), b"vad").unwrap();
        let sv = file_sha256(&dir.path().join("v.gguf")).unwrap();
        let socket = dir.path().join("s.sock");
        let config = dir.path().join("speech.toml");
        // Ложному движку пакет модели не нужен: только форма секции [asr].
        std::fs::write(
            &config,
            format!(
                "socket = \"{}\"\ncache_dir = \"{}\"\n{extra}\n[asr]\nmodel_dir = \"model\"\nmanifest_sha256 = \"{}\"\nonnxruntime = \"libonnxruntime.so\"\n[vad]\npath = \"v.gguf\"\nsha256 = \"{sv}\"\n[limits]\n{limits}\n",
                socket.display(),
                dir.path().join("cache").display(),
                "0".repeat(64)
            ),
        )
        .unwrap();
        let log = dir.path().join("log");
        let child = Command::new(BIN)
            .args(["serve", "--config"])
            .arg(&config)
            .args(["--fake-engine", fake])
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let svc = Service {
            _dir: dir,
            socket,
            log,
            child,
        };
        let until = Instant::now() + Duration::from_secs(20);
        while !svc.socket.exists() {
            assert!(
                Instant::now() < until,
                "служба не открыла сокет: {}",
                svc.logs()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        svc
    }

    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    async fn wait_log(&self, needle: &str, count: usize) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.logs().matches(needle).count() < count {
            assert!(
                Instant::now() < until,
                "в логе нет {needle} x{count}:\n{}",
                self.logs()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.socket).await.unwrap()
    }

    async fn start(&self) -> UnixStream {
        let mut s = self.connect().await;
        send_json(
            &mut s,
            r#"{"type":"start","protocol":1,"sample_rate":16000,"format":"s16le","client":"test"}"#,
        )
        .await;
        s
    }

    async fn health(&self) -> Value {
        canterlot_speech::server::query_health(&self.socket)
            .await
            .unwrap()
    }

    /// Прогрев: служба отвечает `health` и закрывает соединение, не дожидаясь загрузки.
    async fn warm(&self) -> Value {
        let mut s = self.connect().await;
        send_json(&mut s, r#"{"type":"warm"}"#).await;
        let msgs = read_all(&mut s).await;
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert_eq!(msgs[0]["type"], "health", "{msgs:?}");
        msgs[0].clone()
    }
}

async fn send_json(s: &mut UnixStream, text: &str) {
    frame::write_frame(s, KIND_JSON, text.as_bytes())
        .await
        .unwrap();
}

/// 100 мс звука: речь — громкий сигнал, тишина — нули.
fn chunk(speech: bool) -> Vec<u8> {
    let v: i16 = if speech { 5000 } else { 0 };
    frame::pcm_to_bytes(&[v; 1600])
}

async fn send_audio(s: &mut UnixStream, pattern: &[(bool, u32)]) {
    for (speech, tenths) in pattern {
        for _ in 0..*tenths {
            // Служба могла уже закрыть соединение с ошибкой: её прочтёт read_all.
            if frame::write_frame(s, KIND_AUDIO, &chunk(*speech))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Сообщения службы до закрытия соединения.
async fn read_all<R: tokio::io::AsyncRead + Unpin>(s: &mut R) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        match tokio::time::timeout(
            Duration::from_secs(20),
            frame::read_frame(s, ReadLimits::SERVICE),
        )
        .await
        .expect("служба молчит")
        {
            Ok(Frame::Json(b)) => out.push(serde_json::from_slice(&b).unwrap()),
            Ok(Frame::Audio(_)) => panic!("звук от службы"),
            Err(_) => return out,
        }
    }
}

async fn read_one(s: &mut UnixStream) -> Value {
    match tokio::time::timeout(
        Duration::from_secs(20),
        frame::read_frame(s, ReadLimits::SERVICE),
    )
    .await
    .expect("служба молчит")
    .unwrap()
    {
        Frame::Json(b) => serde_json::from_slice(&b).unwrap(),
        Frame::Audio(_) => panic!("звук от службы"),
    }
}

fn types(msgs: &[Value]) -> Vec<String> {
    msgs.iter()
        .map(|m| match m["type"].as_str().unwrap() {
            "state" => format!("state:{}", m["state"].as_str().unwrap()),
            "error" => format!("error:{}", m["code"].as_str().unwrap()),
            t => t.to_owned(),
        })
        .collect()
}

fn pid_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat.contains(") Z "),
        Err(_) => false,
    }
}

fn spawned_pids(log: &str) -> Vec<u32> {
    log.lines()
        .filter(|l| l.contains("engine_spawned"))
        .filter_map(|l| {
            l.split("pid=")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

const SPEECH_PAUSE_SPEECH: &[(bool, u32)] = &[(true, 10), (false, 8), (true, 10)];

#[tokio::test]
async fn dictation_buffers_while_loading_and_finishes_with_final() {
    let svc = Service::launch("load=500,decode=20", "", "");
    let h = svc.health().await;
    assert_eq!(h["ok"], true);
    assert_eq!(h["engine"], "cold");
    assert_eq!(h["mode"], Value::Null);
    assert_eq!(h["model"], "model");

    let mut s = svc.start().await;
    send_audio(&mut s, SPEECH_PAUSE_SPEECH).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    let t = types(&msgs);
    assert_eq!(t[0], "state:loading", "{t:?}");
    assert_eq!(t[1], "state:listening", "{t:?}");
    assert_eq!(msgs[1]["mode"], "gpu");
    assert_eq!(t.last().unwrap(), "final", "{t:?}");
    let fin = msgs.last().unwrap();
    assert_eq!(fin["reason"], "finish");
    let words: Vec<&str> = fin["text"].as_str().unwrap().split(' ').collect();
    assert_eq!(
        words.len(),
        2,
        "два сегмента, звук до загрузки не потерян: {fin}"
    );
    let seqs: Vec<u64> = msgs
        .iter()
        .filter(|m| m["type"] == "text")
        .map(|m| m["seq"].as_u64().unwrap())
        .collect();
    assert!(
        !seqs.is_empty() && seqs.windows(2).all(|w| w[0] < w[1]),
        "{seqs:?}"
    );

    // Клиент видит конец соединения раньше, чем служба пишет итог диктовки в
    // журнал и обновляет статус: писатель закрывает сокет сам. Под нагрузкой
    // этот разрыв виден (8 из 200 запусков), поэтому ждём запись, а не читаем журнал
    // сразу. Статус выставляется до записи, так что после неё health уже точный.
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    let h = svc.health().await;
    assert_eq!(h["engine"], "warm");
    assert_eq!(h["mode"], "gpu");
    let logs = svc.logs();
    assert!(logs.contains("outcome=\"finish\""), "{logs}");
    assert!(
        !logs.contains(fin["text"].as_str().unwrap()),
        "текст не попадает в лог"
    );
}

#[tokio::test]
async fn stream_grows_tentative_text_and_final_comes_from_commits() {
    let svc = Service::launch("decode=10", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 20)]).await;
    // Хвост растёт из шагов потока, а не из полного прохода.
    let live = loop {
        let m = read_one(&mut s).await;
        if m["type"] == "text" && !m["tentative"].as_str().unwrap_or_default().is_empty() {
            break m;
        }
        assert_ne!(m["type"], "final", "итог без хвоста: {m}");
    };
    assert_eq!(live["committed"], "");
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    let fin = msgs.last().expect("итог");
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(fin["reason"], "finish");
    assert_eq!(
        fin["text"], "s2000",
        "окончательный текст — из полного прохода"
    );
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    let logs = svc.logs();
    assert!(
        logs.contains("stale_stream_events=") && logs.contains("stream_lag_max_ms="),
        "{logs}"
    );
}

#[tokio::test]
async fn cancel_closes_without_reply_and_engine_stays_warm() {
    let svc = Service::launch("decode=20", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 10)]).await;
    send_json(&mut s, r#"{"type":"cancel"}"#).await;
    let t = types(&read_all(&mut s).await);
    assert!(
        t.iter().all(|m| m.starts_with("state") || m == "text"),
        "{t:?}"
    );
    svc.wait_log("outcome=\"cancel\"", 1).await;

    let mut s = svc.start().await;
    let first = read_one(&mut s).await;
    // Отмена во время загрузки не ждёт её: следующий start может застать
    // ещё идущую загрузку и присоединиться к ней.
    if first["state"] == "loading" {
        assert_eq!(read_one(&mut s).await["state"], "listening");
    } else {
        assert_eq!(first["state"], "listening", "тёплый движок сразу слушает");
    }
    drop(s);
    svc.wait_log("kind=\"dictation_finished\"", 2).await;
    assert_eq!(spawned_pids(&svc.logs()).len(), 1);
}

#[tokio::test]
async fn frame_validation() {
    let svc = Service::launch("", "", "");
    for (bytes, code) in [
        (vec![1u8, 2, 3], "bad_audio"),
        (vec![], "bad_audio"),
        (vec![0u8; 8194], "bad_audio"),
    ] {
        let mut s = svc.start().await;
        frame::write_frame(&mut s, KIND_AUDIO, &bytes)
            .await
            .unwrap();
        let t = types(&read_all(&mut s).await);
        assert_eq!(t.last().unwrap(), &format!("error:{code}"), "{t:?}");
    }
    let mut s = svc.start().await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    send_audio(&mut s, &[(true, 1)]).await;
    let t = types(&read_all(&mut s).await);
    assert!(
        t.last() == Some(&"error:bad_request".to_owned()) || t.last() == Some(&"final".to_owned()),
        "{t:?}"
    );

    let mut s = svc.connect().await;
    send_json(
        &mut s,
        r#"{"type":"start","protocol":1,"sample_rate":48000,"format":"s16le"}"#,
    )
    .await;
    assert_eq!(types(&read_all(&mut s).await), vec!["error:bad_audio"]);
    let mut s = svc.connect().await;
    send_json(
        &mut s,
        r#"{"type":"start","sample_rate":16000,"format":"s16le"}"#,
    )
    .await;
    assert_eq!(types(&read_all(&mut s).await), vec!["error:bad_request"]);
    let mut s = svc.connect().await;
    send_audio(&mut s, &[(true, 1)]).await;
    assert_eq!(types(&read_all(&mut s).await), vec!["error:bad_request"]);
}

#[tokio::test]
async fn audio_ahead_of_wall_clock_is_bad_audio() {
    let svc = Service::launch("", "", "max_lead = \"1s\"");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(false, 30)]).await;
    let t = types(&read_all(&mut s).await);
    assert_eq!(t.last().unwrap(), "error:bad_audio", "{t:?}");
}

#[tokio::test]
async fn idle_and_lifetime_limits() {
    let svc = Service::launch(
        "",
        "",
        "idle = \"700ms\"\nmax_audio = \"1s\"\nlifetime = \"2s\"",
    );
    let mut s = svc.start().await;
    send_audio(&mut s, &[(false, 1)]).await;
    let started = Instant::now();
    let t = types(&read_all(&mut s).await);
    assert_eq!(t.last().unwrap(), "error:idle", "{t:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let s = svc.start().await;
    let started = Instant::now();
    // Тишина по 100 мс каждые 300 мс: idle не наступает, звук не кончается.
    // Чтение идёт одновременно с отправкой и обрывается на итоге, а не после
    // лишних секунд записи в закрытый сокет.
    let (mut r, mut w) = s.into_split();
    let heartbeats = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if frame::write_frame(&mut w, KIND_AUDIO, &frame::pcm_to_bytes(&[0; 800]))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let msgs = tokio::time::timeout(Duration::from_secs(10), read_all(&mut r))
        .await
        .expect("служба должна закрыть диктовку по сроку жизни");
    heartbeats.abort();
    let t = types(&msgs);
    assert_eq!(t.last().unwrap(), "error:lifetime", "{t:?}");
    assert!(started.elapsed() >= Duration::from_secs(2));
}

#[tokio::test]
async fn max_audio_finalizes_with_too_long() {
    let svc = Service::launch("decode=10", "", "max_audio = \"1s\"");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 15)]).await;
    let msgs = read_all(&mut s).await;
    let fin = msgs.last().unwrap();
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(fin["reason"], "too_long");
    assert_eq!(fin["text"], "s1000", "ровно 1 с звука");
}

#[tokio::test]
async fn second_dictation_waits_third_is_busy() {
    let svc = Service::launch("", "", "queue_wait = \"1s\"");
    let mut first = svc.start().await;
    assert_eq!(read_one(&mut first).await["state"], "loading");
    assert_eq!(read_one(&mut first).await["state"], "listening");
    let mut second = svc.start().await;
    assert_eq!(read_one(&mut second).await["state"], "loading");
    let mut third = svc.start().await;
    assert_eq!(types(&read_all(&mut third).await), vec!["error:busy"]);
    assert_eq!(svc.health().await["busy"], true);
    let t = types(&read_all(&mut second).await);
    assert_eq!(
        t.last().unwrap(),
        "error:busy",
        "очередь не освободилась за 1 с"
    );

    let mut waiting = svc.start().await;
    assert_eq!(read_one(&mut waiting).await["state"], "loading");
    send_json(&mut first, r#"{"type":"finish"}"#).await;
    assert_eq!(read_all(&mut first).await.last().unwrap()["type"], "final");
    assert_eq!(read_one(&mut waiting).await["state"], "listening");
}

#[tokio::test]
async fn stuck_native_run_is_killed_after_grace() {
    let svc = Service::launch("stall", "", "cancel_grace = \"500ms\"");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 10), (false, 8)]).await;
    // Окончательное задание висит в движке; отмена его не останавливает.
    tokio::time::sleep(Duration::from_millis(300)).await;
    send_json(&mut s, r#"{"type":"cancel"}"#).await;
    read_all(&mut s).await;
    svc.wait_log("reason=\"cancel_grace\"", 1).await;
    // `engine_killed` пишется раньше, чем сбрасывается статус; итог диктовки — после.
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    let pid = spawned_pids(&svc.logs())[0];
    assert!(!pid_alive(pid), "зависший движок убит");
    assert_eq!(svc.health().await["engine"], "cold");
}

#[tokio::test]
async fn load_failure_is_engine_unavailable_and_unhealthy() {
    let svc = Service::launch("fail_load", "", "");
    let mut s = svc.start().await;
    let t = types(&read_all(&mut s).await);
    assert_eq!(t.last().unwrap(), "error:engine_unavailable", "{t:?}");
    svc.wait_log("kind=\"engine_load_failed\"", 1).await;
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    assert_eq!(svc.health().await["ok"], false);
}

#[tokio::test]
async fn decode_failure_is_engine_failed() {
    let svc = Service::launch("fail_decode", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, SPEECH_PAUSE_SPEECH).await;
    let t = types(&read_all(&mut s).await);
    assert_eq!(t.last().unwrap(), "error:engine_failed", "{t:?}");
    svc.wait_log("reason=\"decode_failed\"", 1).await;
}

#[tokio::test]
async fn child_exit_during_stream_feed_ends_dictation() {
    // Движок умирает на втором поданном звуке: клиент не должен висеть.
    let svc = Service::launch("exit_on_feed=2", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, SPEECH_PAUSE_SPEECH).await;
    let msgs = tokio::time::timeout(Duration::from_secs(5), read_all(&mut s))
        .await
        .expect("диктовка не закончилась за 5 с");
    let fin = msgs.last().expect("итог диктовки");
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(fin["reason"], "error", "{msgs:?}");
    svc.wait_log("kind=\"engine_killed\"", 1).await;

    // Следующая диктовка запускает новый движок и снова слушает.
    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    assert_eq!(read_one(&mut s).await["state"], "listening");
    drop(s);
    svc.wait_log("outcome=\"cancel\"", 1).await;
    assert_eq!(spawned_pids(&svc.logs()).len(), 2);
}

#[tokio::test]
async fn cpu_mode_sends_only_committed_text() {
    let svc = Service::launch("cpu", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 20), (false, 8), (true, 20)]).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    assert_eq!(msgs[1]["mode"], "cpu");
    for m in msgs.iter().filter(|m| m["type"] == "text") {
        assert_eq!(m["tentative"], "", "в режиме CPU нет хвоста: {m}");
    }
    assert_eq!(msgs.last().unwrap()["type"], "final");
}

#[tokio::test]
async fn cpu_mode_with_stream_grows_tentative_text() {
    let svc = Service::launch("cpu,cpu_stream,decode=10", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 20)]).await;
    let mut saw_cpu = false;
    let live = loop {
        let m = read_one(&mut s).await;
        if m["type"] == "state" && m["state"] == "listening" {
            assert_eq!(m["mode"], "cpu");
            saw_cpu = true;
        }
        if m["type"] == "text" && !m["tentative"].as_str().unwrap_or_default().is_empty() {
            break m;
        }
        assert_ne!(m["type"], "final", "итог без хвоста: {m}");
    };
    assert!(saw_cpu);
    assert_eq!(live["committed"], "");
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    assert_eq!(msgs.last().unwrap()["type"], "final");
}

#[tokio::test]
async fn health_command_exit_codes() {
    let svc = Service::launch("", "", "");
    let out = Command::new(BIN)
        .args(["health", "--socket"])
        .arg(&svc.socket)
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["engine"], "cold");

    let missing = Path::new("/tmp/canterlot-speech-no-such.sock");
    let out = Command::new(BIN)
        .args(["health", "--socket"])
        .arg(missing)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert!(String::from_utf8_lossy(&out.stderr).contains("speech_unavailable"));
}

#[tokio::test]
async fn idle_unload_is_a_clean_exit_without_running_atexit_handlers() {
    // Ложный движок регистрирует atexit с abort, как деструкторы ggml-cuda после
    // остановки рантайма CUDA: выход движка их запускать не должен.
    // Срок выгрузки с запасом в секунды: под нагрузкой проверка статуса после
    // загрузки не должна успеть обогнать таймер.
    let svc = Service::launch("atexit_abort", "idle_unload = \"5s\"", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 3)]).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    assert_eq!(read_all(&mut s).await.last().unwrap()["type"], "final");
    let pid = spawned_pids(&svc.logs())[0];
    assert!(pid_alive(pid));
    assert_eq!(svc.health().await["engine"], "warm");
    svc.wait_log("kind=\"engine_unloaded\"", 1).await;
    assert!(svc.logs().contains("reason=\"idle\""));
    assert!(!pid_alive(pid), "дочерний процесс завершён, VRAM свободна");
    assert_eq!(svc.health().await["engine"], "cold");
    let logs = svc.logs();
    assert!(
        logs.contains("kind=\"engine_unloaded\"") && logs.contains("status=0"),
        "{logs}"
    );
    assert!(
        !logs.contains(" WARN ") && !logs.contains(" ERROR "),
        "чистая выгрузка без предупреждений:\n{logs}"
    );

    let mut s = svc.start().await;
    assert_eq!(
        read_one(&mut s).await["state"],
        "loading",
        "следующая диктовка грузит заново"
    );
    drop(s);
    svc.wait_log("kind=\"engine_spawned\"", 2).await;
}

#[tokio::test]
async fn warm_loads_and_unloads_after_idle() {
    // Срок выгрузки с запасом в секунды: под нагрузкой проверка статуса после
    // загрузки не должна успеть обогнать таймер.
    let svc = Service::launch("load=500", "idle_unload = \"5s\"", "");
    let reply = svc.warm().await;
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["engine"], "cold", "warm не ждёт загрузки: {reply}");

    svc.wait_log("kind=\"engine_loaded\"", 1).await;
    let h = svc.health().await;
    assert_eq!(h["engine"], "warm");
    assert_eq!(h["mode"], "gpu");

    svc.wait_log("kind=\"engine_unloaded\"", 1).await;
    assert!(svc.logs().contains("reason=\"idle\""));
    assert_eq!(svc.health().await["engine"], "cold");
    assert_eq!(spawned_pids(&svc.logs()).len(), 1);
}

#[tokio::test]
async fn start_during_warm_load_joins_it() {
    let svc = Service::launch("load=500", "", "");
    let reply = svc.warm().await;
    assert_eq!(reply["engine"], "cold");

    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    let listening = read_one(&mut s).await;
    assert_eq!(listening["state"], "listening");
    assert_eq!(listening["mode"], "gpu");
    assert_eq!(svc.health().await["busy"], true);
    assert_eq!(
        spawned_pids(&svc.logs()).len(),
        1,
        "start присоединился к загрузке warm, а не запустил вторую"
    );

    drop(s);
    svc.wait_log("outcome=\"cancel\"", 1).await;
}

#[tokio::test]
async fn failed_warm_load_is_reported_and_retried() {
    let svc = Service::launch("fail_load", "", "");
    let _ = svc.warm().await;
    svc.wait_log("kind=\"engine_load_failed\"", 1).await;
    let h = svc.health().await;
    assert_eq!(h["ok"], false, "{h}");
    assert_eq!(h["engine"], "cold");

    let _ = svc.warm().await;
    svc.wait_log("kind=\"engine_load_failed\"", 2).await;
    assert_eq!(
        spawned_pids(&svc.logs()).len(),
        2,
        "следующий warm снова грузит движок"
    );
    assert_eq!(svc.health().await["ok"], false);
}

#[tokio::test]
async fn stale_expiry_does_not_unload_new_recording() {
    let svc = Service::launch("", "idle_unload = \"3s\"", "");
    let _ = svc.warm().await;
    svc.wait_log("kind=\"engine_loaded\"", 1).await;

    // Запись начинается задолго до срока и идёт, когда старый срок уже прошёл:
    // под нагрузкой запас в секунды, а не в сотню миллисекунд.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "listening");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let h = svc.health().await;
    assert_eq!(h["engine"], "warm", "старый срок не выгрузил новую запись");
    assert_eq!(h["busy"], true);

    drop(s);
    svc.wait_log("outcome=\"cancel\"", 1).await;
}

#[tokio::test]
async fn warm_on_warm_engine_rearms_timer() {
    let svc = Service::launch("", "idle_unload = \"3s\"", "");
    let _ = svc.warm().await;
    svc.wait_log("kind=\"engine_loaded\"", 1).await;

    // Повторный warm приходит задолго до срока; проверка — уже после старого срока
    // и заметно раньше нового, поэтому запас в секунды.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let reply = svc.warm().await;
    assert_eq!(reply["engine"], "warm");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        svc.health().await["engine"],
        "warm",
        "повторный warm отодвинул срок выгрузки"
    );
    assert_eq!(spawned_pids(&svc.logs()).len(), 1);

    svc.wait_log("kind=\"engine_unloaded\"", 1).await;
    assert!(svc.logs().contains("reason=\"idle\""));
    assert_eq!(svc.health().await["engine"], "cold");
}

#[tokio::test]
async fn hung_shared_load_times_out_and_the_next_start_retries() {
    let svc = Service::launch("hang_load", "", "load_deadline = \"300ms\"");
    let reply = svc.warm().await;
    assert_eq!(reply["engine"], "cold");
    svc.wait_log("kind=\"engine_load_failed\"", 1).await;
    let h = svc.health().await;
    assert_eq!(h["ok"], false, "{h}");
    assert_eq!(h["engine"], "cold");

    // Следующий warm снова грузит движок; start, пришедший на эту загрузку,
    // получает engine_unavailable, а не висит до своего срока.
    let _ = svc.warm().await;
    let mut s = svc.start().await;
    let t = types(&read_all(&mut s).await);
    assert_eq!(t.last().unwrap(), "error:engine_unavailable", "{t:?}");
    svc.wait_log("kind=\"engine_load_failed\"", 2).await;
    assert_eq!(spawned_pids(&svc.logs()).len(), 2);
}

#[tokio::test]
async fn concurrent_warm_and_start_spawn_one_engine() {
    let svc = Service::launch("load=800", "", "");
    let reply = svc.warm().await;
    assert_eq!(reply["engine"], "cold");
    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    assert_eq!(read_one(&mut s).await["state"], "listening");
    assert_eq!(
        spawned_pids(&svc.logs()).len(),
        1,
        "start присоединился к загрузке warm"
    );
    drop(s);
    svc.wait_log("outcome=\"cancel\"", 1).await;
}

#[tokio::test]
async fn direct_cold_start_uses_the_load_deadline() {
    let svc = Service::launch(
        "load=1200",
        "",
        "start_deadline = \"400ms\"\nload_deadline = \"2s\"",
    );
    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    assert_eq!(read_one(&mut s).await["state"], "listening");
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    assert_eq!(read_all(&mut s).await.last().unwrap()["type"], "final");
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    let logs = svc.logs();
    assert_eq!(spawned_pids(&logs).len(), 1);
    assert!(!logs.contains("reason=\"start_timeout\""), "{logs}");
}

#[tokio::test]
async fn joined_cold_start_reads_audio_during_a_long_load() {
    let svc = Service::launch(
        "load=1200",
        "",
        "start_deadline = \"400ms\"\nload_deadline = \"2s\"",
    );
    let reply = svc.warm().await;
    assert_eq!(reply["engine"], "cold");
    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    // Звук идёт, пока движок ещё грузится: он не должен упереться в канал.
    send_audio(&mut s, SPEECH_PAUSE_SPEECH).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    assert_eq!(read_one(&mut s).await["state"], "listening");
    let msgs = read_all(&mut s).await;
    let fin = msgs.last().unwrap();
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(
        fin["text"].as_str().unwrap().split(' ').count(),
        2,
        "звук, прочитанный во время загрузки, не потерян: {fin}"
    );
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    let logs = svc.logs();
    assert_eq!(spawned_pids(&logs).len(), 1);
    assert!(!logs.contains("reason=\"start_timeout\""), "{logs}");
}

#[tokio::test]
async fn current_stream_error_still_commits_the_full_pass() {
    let svc = Service::launch("decode=10,stream_fail_at=1", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 10)]).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    let fin = msgs.last().unwrap();
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(fin["text"], "s1000", "полный проход состоялся: {msgs:?}");
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    assert!(
        !svc.logs().contains("reason=\"stream_failed\""),
        "ошибка потока не убивает движок"
    );
}

#[tokio::test]
async fn stale_stream_error_does_not_discard_the_queued_commit() {
    let svc = Service::launch("decode=10,stream_fail_at=1,stream_delay=2000", "", "");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 10)]).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    let fin = msgs.last().unwrap();
    assert_eq!(fin["type"], "final", "{msgs:?}");
    assert_eq!(
        fin["text"], "s1000",
        "поздняя ошибка не отменила итог: {msgs:?}"
    );
    svc.wait_log("kind=\"dictation_finished\"", 1).await;
    assert!(
        !svc.logs().contains("reason=\"stream_failed\""),
        "поздняя ошибка закрытого потока не убивает движок"
    );
}

#[tokio::test]
async fn cancel_closes_a_stream_whose_open_is_not_acknowledged() {
    let svc = Service::launch("stream_open_delay=1000", "", "cancel_grace = \"3s\"");
    let mut s = svc.start().await;
    send_audio(&mut s, &[(true, 2)]).await;
    // Поток открывается в движке, но его id ещё не пришёл надзирателю.
    svc.wait_log("fake_stream_opening", 1).await;
    send_json(&mut s, r#"{"type":"cancel"}"#).await;
    let _ = read_all(&mut s).await;
    svc.wait_log("outcome=\"cancel\"", 1).await;
    svc.wait_log("fake_stream_closed", 1).await;
    let logs = svc.logs();
    assert!(
        logs.lines()
            .any(|l| l.contains("fake_stream_closed") && l.contains("open=0")),
        "после отмены в движке не осталось открытых потоков:\n{logs}"
    );
}

#[tokio::test]
async fn dead_warm_engine_is_replaced_on_next_start() {
    let svc = Service::launch("decode=10", "", "");
    let _ = svc.warm().await;
    svc.wait_log("kind=\"engine_loaded\"", 1).await;
    let pid = spawned_pids(&svc.logs())[0];
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success(), "не удалось убить движок {pid}");
    // Дожидаемся зомби: kill только доставляет сигнал, процесс может умереть чуть позже.
    // Ошибку чтения /proc не считаем смертью: она бывает и у живого процесса.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            if stat.is_ok_and(|s| s.contains(") Z ")) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("движок не умер");
    // До следующего запроса служба ещё считает движок тёплым.
    assert_eq!(svc.health().await["engine"], "warm");

    let mut s = svc.start().await;
    assert_eq!(read_one(&mut s).await["state"], "loading");
    assert_eq!(read_one(&mut s).await["state"], "listening");
    send_audio(&mut s, &[(true, 10)]).await;
    send_json(&mut s, r#"{"type":"finish"}"#).await;
    let msgs = read_all(&mut s).await;
    assert_eq!(msgs.last().unwrap()["type"], "final", "{msgs:?}");
    svc.wait_log("kind=\"engine_spawned\"", 2).await;
    assert_eq!(spawned_pids(&svc.logs()).len(), 2);
    let logs = svc.logs();
    assert!(
        logs.contains("kind=\"engine_exited\"") && logs.contains("reason=\"dead\""),
        "мёртвый тёплый движок замечен:\n{logs}"
    );
}
