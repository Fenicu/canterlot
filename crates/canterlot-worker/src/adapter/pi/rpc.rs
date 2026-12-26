//! Кадры RPC Pi: JSONL по stdin/stdout, деление только по `\n`, сопоставление
//! ответов с запросами по `id`. Строка длиннее [`MAX_LINE`] не читается в память:
//! выдаётся одно диагностическое событие, чтение продолжается со следующей строки.

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Обработчик кадров во время ожидания ответа: чужой диалог надо погасить сразу,
/// иначе Pi не ответит на команду. `Some` — кадр ответа, который нужно записать.
pub type FrameService = Box<dyn FnMut(&Value) -> Option<Value> + Send>;

/// Предел одной строки stdout. Много мегабайт даёт большой результат инструмента
/// или картинка в base64; всё, что длиннее, — уже не кадр протокола.
pub const MAX_LINE: usize = 64 * 1024 * 1024;

/// Сколько кадров ждут потребителя. Очередь ограничена, чтобы память воркера не росла
/// вместе с потоком: заполненная очередь не тормозит Pi, а переносит накопление в его
/// процесс и трубу stdout. Кадр при этом остаётся не длиннее [`MAX_LINE`].
const FRAME_QUEUE: usize = 8;

/// Тип синтетического кадра для пропущенной или испорченной строки. Настоящие
/// события Pi так не называются; переводчик ленты превращает его в Diagnostic.
pub const DIAGNOSTIC_TYPE: &str = "canterlot_rpc_diagnostic";

#[derive(Debug)]
pub enum RpcError {
    Io(io::Error),
    /// Процесс закрыл stdout или stdin: ответа уже не будет.
    Closed,
    /// Срок ожидания ответа вышел; поздний ответ отбрасывается, если его никто
    /// не удержал. Значение — был ли за это ожидание явный отказ наблюдаемой
    /// команды (`watch`): срок не должен терять уже увиденное доказательство.
    Timeout(bool),
    /// Pi ответил `success:false`.
    Refused(String),
    /// Тело запроса не объект: у команд Pi поля лежат в объекте.
    Invalid(&'static str),
    /// В нативном режиме Pi обязан подтвердить отключение автосжатия.
    UnverifiedAutoCompaction,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "pi rpc i/o failed: {error}"),
            Self::Closed => f.write_str("pi rpc closed"),
            Self::Timeout(_) => f.write_str("pi rpc request timed out"),
            Self::Refused(error) => write!(f, "pi refused the request: {error}"),
            Self::Invalid(reason) => write!(f, "pi rpc request is invalid: {reason}"),
            Self::UnverifiedAutoCompaction => {
                f.write_str("pi auto-compaction is not confirmed off")
            }
        }
    }
}

impl std::error::Error for RpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for RpcError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

enum Incoming {
    Frame(Value),
    Oversized(usize),
    Malformed(String),
}

fn parse_line(line: &[u8]) -> Incoming {
    match std::str::from_utf8(line) {
        Ok(text) => match serde_json::from_str(text) {
            Ok(frame) => Incoming::Frame(frame),
            Err(error) => Incoming::Malformed(format!("malformed json line: {error}")),
        },
        Err(_) => Incoming::Malformed("stdout line is not utf-8".into()),
    }
}

/// Известная форма отказа команды расширения: `extensionPath` ровно равен
/// ожидаемому пути, событие — `command`, а `error` — непустая строка. Текст
/// ошибки здесь не читается дальше самой проверки: наружу он не идёт.
fn command_error_matches(frame: &Value, extension_path: &str) -> bool {
    frame.get("type").and_then(Value::as_str) == Some("extension_error")
        && frame.get("extensionPath").and_then(Value::as_str) == Some(extension_path)
        && frame.get("event").and_then(Value::as_str) == Some("command")
        && frame
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.chars().any(|c| !c.is_whitespace()))
}

fn diagnostic(message: String, bytes: Option<usize>) -> Value {
    json!({
        "type": DIAGNOSTIC_TYPE,
        "message": message,
        "bytes": bytes,
    })
}

/// Читает stdout до конца и складывает кадры в ограниченную очередь. Заполненная
/// очередь останавливает чтение: буферизация уходит в процесс Pi и трубу stdout, а
/// память воркера не растёт вместе с потоком.
async fn pump<R>(reader: R, frames: mpsc::Sender<Incoming>)
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut partial: Vec<u8> = Vec::new();
    let mut discarded: Option<usize> = None;
    while let Ok(available) = reader.fill_buf().await {
        if available.is_empty() {
            if let Some(bytes) = discarded.take() {
                let _ = frames.send(Incoming::Oversized(bytes)).await;
            } else if !partial.is_empty() {
                let line = std::mem::take(&mut partial);
                let _ = frames.send(parse_line(&line)).await;
            }
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk = newline.unwrap_or(available.len());
        let consumed = newline.map_or(chunk, |position| position + 1);
        if let Some(bytes) = discarded.as_mut() {
            *bytes += consumed;
        } else if partial.len() + chunk > MAX_LINE {
            discarded = Some(std::mem::take(&mut partial).len() + consumed);
        } else {
            partial.extend_from_slice(&available[..chunk]);
        }
        reader.consume(consumed);
        if newline.is_some() {
            if let Some(bytes) = discarded.take() {
                let _ = frames.send(Incoming::Oversized(bytes)).await;
            } else {
                let mut line = std::mem::take(&mut partial);
                // Pi заканчивает строки `\n`; один `\r` перед ним — не данные.
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let _ = frames.send(parse_line(&line)).await;
            }
        }
    }
}

struct ReaderTask(tokio::task::JoinHandle<()>);

impl Drop for ReaderTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Канал RPC. Запись буферизуется: `write_raw` не ждёт, а ближайший `request`,
/// `flush` или `next_event` отправляет накопленное. Так отменённая запись не теряет
/// кадр: неписаный остаток остаётся в буфере до следующего вызова.
pub struct RpcChannel {
    writer: Option<Box<dyn AsyncWrite + Unpin + Send>>,
    out: Vec<u8>,
    out_pos: usize,
    #[cfg(feature = "test-seams")]
    compact_write_observed: bool,
    #[cfg(feature = "test-seams")]
    compact_write_observer: Option<std::os::unix::net::UnixStream>,
    frames: mpsc::Receiver<Incoming>,
    _reader: ReaderTask,
    /// Кадры, пришедшие во время ожидания ответа, в исходном порядке.
    pending: VecDeque<Value>,
    /// Единственный просроченный `prompt`, чей запоздалый ответ ещё может
    /// доказать приём: во время постороннего ожидания такой кадр не теряется,
    /// а встаёт в очередь по месту прихода. Один кадр на одно удержание.
    late_prompt_id: Option<String>,
    late_prompt_parked: bool,
    /// Наблюдаемая команда удержанного `prompt` и явный отказ именно её:
    /// засчитываются только кадры, принятые каналом уже после удержания.
    /// Кадры, принятые раньше (в том числе давно лежащие в `pending` от
    /// прежних запросов), сюда не попадают — их учитывал тот запрос.
    late_prompt_watch: Option<String>,
    late_prompt_failed: bool,
    /// Ответ единственного ожидающего ручного сжатия: посторонний запрос
    /// не должен потерять его, пока ждёт свой ответ. Один кадр на удержание.
    late_compact_id: Option<String>,
    late_compact_parked: bool,
    /// Видел ли текущий запрос отказ наблюдаемой команды: живёт в канале,
    /// чтобы срок ожидания не терял уже увиденное вместе с будущим ожидания.
    watch_seen: bool,
    prefix: String,
    counter: u64,
    service: Option<FrameService>,
}

impl RpcChannel {
    pub fn new<W, R>(prefix: impl Into<String>, writer: W, reader: R) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (sender, frames) = mpsc::channel(FRAME_QUEUE);
        let reader = ReaderTask(tokio::spawn(pump(reader, sender)));
        Self {
            writer: Some(Box::new(writer)),
            out: Vec::new(),
            out_pos: 0,
            #[cfg(feature = "test-seams")]
            compact_write_observed: false,
            #[cfg(feature = "test-seams")]
            compact_write_observer: None,
            frames,
            _reader: reader,
            pending: VecDeque::new(),
            late_prompt_id: None,
            late_prompt_parked: false,
            late_prompt_watch: None,
            late_prompt_failed: false,
            late_compact_id: None,
            late_compact_parked: false,
            watch_seen: false,
            prefix: prefix.into(),
            counter: 0,
            service: None,
        }
    }

    /// Обработчик кадров, приходящих во время запроса. Ошибка записи ответа
    /// возвращается из запроса: процесс, которому не удалось ответить, сломан.
    pub fn set_frame_service(&mut self, service: Option<FrameService>) {
        self.service = service;
    }

    /// Удержать запоздалый ответ ровно этого просроченного `prompt`: пока
    /// адаптер ждёт посторонний ответ, кадр с этим id встанет в очередь,
    /// а не будет отброшен как ответ давно просроченного запроса.
    pub fn retain_late_prompt(&mut self, id: &str, watch: Option<&str>, command_failed: bool) {
        self.late_prompt_id = Some(id.to_owned());
        self.late_prompt_parked = false;
        self.late_prompt_watch = watch.map(str::to_owned);
        self.late_prompt_failed = command_failed;
    }

    /// Снять удержание: доказательство уже решено, ход закрыт или процесс
    /// заменён — поздний кадр снова просто отбрасывается.
    pub fn clear_late_prompt(&mut self) {
        self.late_prompt_id = None;
        self.late_prompt_parked = false;
        self.late_prompt_watch = None;
        self.late_prompt_failed = false;
    }

    /// Удержать ответ ручного сжатия с точным id: если он придёт во время
    /// другого запроса, кадр встанет в очередь по месту прихода, а не будет
    /// отброшен как ответ просроченной команды.
    pub fn retain_late_compact(&mut self, id: &str) {
        self.late_compact_id = Some(id.to_owned());
        self.late_compact_parked = false;
    }

    /// Снять удержание ответа сжатия: команда закрыта или процесс заменён.
    pub fn clear_late_compact(&mut self) {
        self.late_compact_id = None;
        self.late_compact_parked = false;
    }

    /// Явный отказ именно удержанной команды, принятый каналом после
    /// удержания (начальное значение — отказ за время исходного ожидания).
    pub fn late_prompt_failed(&self) -> bool {
        self.late_prompt_failed
    }

    /// Поставить кадр в буфер. Ошибку ввода-вывода видит ближайший `flush`.
    pub fn write_raw(&mut self, frame: &Value) -> io::Result<()> {
        if self.writer.is_none() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        let start = self.out.len();
        if let Err(error) = serde_json::to_writer(&mut self.out, frame) {
            self.out.truncate(start);
            return Err(io::Error::other(error));
        }
        self.out.push(b'\n');
        Ok(())
    }

    /// Отправить накопленные кадры и дождаться, пока их примет stdin.
    /// Отмена ожидания оставляет недописанный остаток и досылает только его.
    /// Ошибка записи окончательна: writer и остаток сбрасываются, повторной
    /// отправки и ожидания на сломанном stdin больше нет.
    pub async fn flush(&mut self) -> io::Result<()> {
        if self.writer.is_none() {
            self.out.clear();
            self.out_pos = 0;
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        let mut failure: Option<io::Error> = None;
        while self.out_pos < self.out.len() {
            #[cfg(feature = "test-seams")]
            if !self.compact_write_observed {
                self.compact_write_observer = self.observe_compact_write();
            }
            let result = match self.writer.as_mut() {
                Some(writer) => writer.write(&self.out[self.out_pos..]).await,
                None => {
                    failure = Some(io::Error::from(io::ErrorKind::BrokenPipe));
                    break;
                }
            };
            #[cfg(feature = "test-seams")]
            if let Some(mut observer) = self.compact_write_observer.take() {
                use std::io::Write as _;
                match &result {
                    Ok(written) => writeln!(observer, "{written}").unwrap(),
                    Err(error) => writeln!(observer, "{:?}", error.kind()).unwrap(),
                }
            }
            match result {
                Ok(0) => {
                    failure = Some(io::Error::from(io::ErrorKind::WriteZero));
                    break;
                }
                Ok(written) => self.out_pos += written,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if failure.is_none() {
            let result = match self.writer.as_mut() {
                Some(writer) => writer.flush().await,
                None => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            };
            if let Err(error) = result {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            self.writer = None;
            self.out.clear();
            self.out_pos = 0;
            return Err(error);
        }
        self.out.clear();
        self.out_pos = 0;
        Ok(())
    }

    #[cfg(feature = "test-seams")]
    fn observe_compact_write(&mut self) -> Option<std::os::unix::net::UnixStream> {
        use std::io::{Read as _, Write as _};

        if self.out_pos != 0 {
            return None;
        }
        let path = std::env::var_os("CANTERLOT_TEST_SEAMS_PI_COMPACT_WRITE")?;
        if !serde_json::from_slice::<Value>(&self.out).is_ok_and(|frame| frame["type"] == "compact")
        {
            return None;
        }
        self.compact_write_observed = true;
        // Сокет получает буфер перед первым вызовом writer, stdin ещё не тронут.
        let mut gate = std::os::unix::net::UnixStream::connect(path).unwrap();
        gate.set_read_timeout(Some(Duration::from_secs(40)))
            .unwrap();
        gate.write_all(&self.out).unwrap();
        let mut release = [0];
        gate.read_exact(&mut release).unwrap();
        assert_eq!(&release, b"+");
        Some(gate)
    }

    /// EOF stdin: Pi завершается сам, дожидаясь начатой работы. Кадры после закрытия
    /// некому читать, поэтому приёмник закрывается: pump отбрасывает остаток stdout,
    /// а не встаёт на полной очереди.
    pub async fn close_input(&mut self) {
        let _ = self.flush().await;
        self.drop_input();
        self.frames.close();
    }

    /// Закрыть stdin без ожидания (брошенный процесс); недописанный буфер теряется.
    pub fn drop_input(&mut self) {
        self.writer.take();
    }

    /// Запрос вида `{"id":"<prefix>_<n>","type":<kind>,...body}` и ответ на него.
    /// Возвращается поле `data` ответа (`success:true`), ошибка — `Refused`.
    pub async fn request(
        &mut self,
        kind: &str,
        body: Value,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        self.counter += 1;
        let id = format!("{}_{}", self.prefix, self.counter);
        self.request_with_id(&id, kind, body, deadline).await
    }

    /// Запрос с заранее заданным id: `prompt` доказывает приём только ответом на
    /// идентификатор команды `c_<command_id>_<attempt>`.
    pub async fn request_with_id(
        &mut self,
        id: &str,
        kind: &str,
        body: Value,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        Ok(self
            .request_with_id_watching(id, kind, body, deadline, None)
            .await?
            .0)
    }

    /// Тот же запрос с наблюдением только за кадрами этого ожидания: второй
    /// элемент результата — был ли среди них явный отказ команды с путём
    /// `watch` (например, `command:boom`). Кадры, уже лежащие в очереди
    /// `pending` до запроса, не смотрятся: старый кадр не должен помечать
    /// следующий ввод. Совпавшие кадры, как и все остальные, всё равно
    /// встают в очередь для перевода в диагностику.
    pub async fn request_with_id_watching(
        &mut self,
        id: &str,
        kind: &str,
        body: Value,
        deadline: Duration,
        watch: Option<&str>,
    ) -> Result<(Value, bool), RpcError> {
        let Value::Object(mut fields) = body else {
            return Err(RpcError::Invalid("body must be an object"));
        };
        let id = id.to_owned();
        fields.insert("id".into(), Value::String(id.clone()));
        fields.insert("type".into(), Value::String(kind.to_owned()));
        self.write_raw(&Value::Object(fields))?;
        self.flush().await?;
        self.watch_seen = false;
        let wait = async {
            loop {
                let Some(frame) = self.recv().await else {
                    return Err(RpcError::Closed);
                };
                if frame.get("type").and_then(Value::as_str) != Some("response") {
                    if watch.is_some_and(|path| command_error_matches(&frame, path)) {
                        self.watch_seen = true;
                    }
                    let response = self.service.as_mut().and_then(|service| service(&frame));
                    if let Some(response) = response {
                        self.write_raw(&response)?;
                        self.flush().await?;
                    } else {
                        self.pending.push_back(frame);
                    }
                    continue;
                }
                if frame.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                    // Ответ на давно просроченный запрос: его уже никто не ждёт.
                    // Исключения — единственный удержанный просроченный
                    // `prompt` (доказательство приёма) и ответ ожидающего
                    // ручного сжатия: они встают в очередь по месту прихода,
                    // каждый один раз.
                    let frame_id = frame.get("id").and_then(Value::as_str);
                    let retained_prompt = self
                        .late_prompt_id
                        .as_deref()
                        .is_some_and(|late| frame_id == Some(late));
                    let retained_compact = self
                        .late_compact_id
                        .as_deref()
                        .is_some_and(|late| frame_id == Some(late));
                    if retained_prompt && !self.late_prompt_parked {
                        self.late_prompt_parked = true;
                        self.pending.push_back(frame);
                    } else if retained_compact && !self.late_compact_parked {
                        self.late_compact_parked = true;
                        self.pending.push_back(frame);
                    }
                    continue;
                }
                if frame.get("success").and_then(Value::as_bool) == Some(true) {
                    return Ok((
                        frame.get("data").cloned().unwrap_or(Value::Null),
                        self.watch_seen,
                    ));
                }
                let error = frame
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request was refused")
                    .to_owned();
                return Err(RpcError::Refused(error));
            }
        };
        let result = tokio::time::timeout(deadline, wait).await;
        match result {
            Ok(result) => result,
            Err(_) => Err(RpcError::Timeout(self.watch_seen)),
        }
    }

    /// Следующий кадр, включая ответ на запрос. Ответ без ожидающего его
    /// `request` доходит до адаптера: он сам решает, чей это id и не истёк ли
    /// срок. Пропущенная строка приходит синтетическим кадром
    /// [`DIAGNOSTIC_TYPE`], испорченная — тоже.
    pub async fn next_event(&mut self) -> Option<Value> {
        let _ = self.flush().await;
        if let Some(frame) = self.pending.pop_front() {
            return Some(frame);
        }
        self.recv().await
    }

    async fn recv(&mut self) -> Option<Value> {
        match self.frames.recv().await? {
            Incoming::Frame(frame) => {
                // Здесь, в единственной точке приёма, решается принадлежность
                // отказа команды удержанию: посчитан только кадр, принятый
                // уже после удержания. Кадры из `pending` сюда не попадают —
                // они были приняты раньше и свой счёт уже получили у запроса.
                if self
                    .late_prompt_watch
                    .as_deref()
                    .is_some_and(|watch| command_error_matches(&frame, watch))
                {
                    self.late_prompt_failed = true;
                }
                Some(frame)
            }
            Incoming::Oversized(bytes) => Some(diagnostic(
                format!("stdout line over {MAX_LINE} bytes skipped"),
                Some(bytes),
            )),
            Incoming::Malformed(message) => Some(diagnostic(message, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    mod compact_boundary;

    use super::*;
    use std::io;
    use tokio::io::{AsyncWriteExt, duplex};

    fn channel<W, R>(writer: W, reader: R) -> RpcChannel
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        RpcChannel::new("t", writer, reader)
    }

    async fn feed(bytes: Vec<u8>, capacity: usize) -> RpcChannel {
        let (mut writer, reader) = duplex(capacity);
        tokio::spawn(async move {
            writer.write_all(&bytes).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        channel(tokio::io::sink(), reader)
    }

    #[tokio::test]
    async fn frame_queue_is_bounded() {
        let (_writer, reader) = duplex(1);
        let channel = channel(tokio::io::sink(), reader);
        assert_eq!(channel.frames.capacity(), FRAME_QUEUE);
    }

    /// После EOF stdin кадры больше некому читать: закрытый приёмник не даёт pump
    /// встать на полной очереди, и stdout дочитывается до конца.
    #[tokio::test]
    async fn close_input_keeps_draining_stdout_without_a_consumer() {
        let (stdin_write, stdin_read) = duplex(1024);
        let (mut pi_write, channel_read) = duplex(1024);
        let mut channel = channel(stdin_write, channel_read);
        let line = format!("{{\"type\":\"event\",\"value\":\"{}\"}}", "x".repeat(1024));
        let text: String = std::iter::repeat_n(line, 100)
            .map(|line| line + "\n")
            .collect();
        let writer = tokio::spawn(async move {
            pi_write.write_all(text.as_bytes()).await.unwrap();
            pi_write.shutdown().await.unwrap();
        });
        channel.close_input().await;
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("stdout is drained after close")
            .unwrap();
        drop(stdin_read);
    }

    #[tokio::test]
    async fn splits_only_on_lf_and_strips_one_cr() {
        let text = "{\"value\":\"a\u{2028}b\"}\r\n{\"value\":\"c\u{2029}d\"}\n";
        let mut channel = feed(text.as_bytes().to_vec(), 4096).await;
        assert_eq!(channel.next_event().await.unwrap()["value"], "a\u{2028}b");
        assert_eq!(channel.next_event().await.unwrap()["value"], "c\u{2029}d");
        assert!(channel.next_event().await.is_none());
    }

    #[tokio::test]
    async fn partial_lines_are_joined_across_reads() {
        let (mut writer, reader) = duplex(8);
        let frame = br#"{"type":"event","value":"joined"}"#.to_vec();
        tokio::spawn(async move {
            for part in frame.chunks(5) {
                writer.write_all(part).await.unwrap();
                writer.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
            writer.write_all(b"\n").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let mut channel = channel(tokio::io::sink(), reader);
        let event = channel.next_event().await.unwrap();
        assert_eq!(event["value"], "joined");
    }

    #[tokio::test]
    async fn responses_are_matched_by_id_events_pass_through() {
        let (channel_write, mut test_read) = duplex(4096);
        let (mut test_write, channel_read) = duplex(4096);
        let mut channel = channel(channel_write, channel_read);
        let server = tokio::spawn(async move {
            let mut request = String::new();
            BufReader::new(&mut test_read)
                .read_line(&mut request)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let id = request["id"].clone();
            let mut lines = String::new();
            lines += &format!("{{\"type\":\"event\",\"n\":1,\"id\":{id}}}\n");
            lines += &format!(
                "{{\"type\":\"response\",\"id\":{id},\"command\":\"get_state\",\"success\":true,\"data\":{{\"sessionFile\":\"/srv/s\"}}}}\n"
            );
            lines += "{\"type\":\"event\",\"n\":2}\n";
            test_write.write_all(lines.as_bytes()).await.unwrap();
            test_write.shutdown().await.unwrap();
        });
        let data = channel
            .request("get_state", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(data["sessionFile"], "/srv/s");
        assert_eq!(channel.next_event().await.unwrap()["n"], 1);
        assert_eq!(channel.next_event().await.unwrap()["n"], 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reader_handles_8_mib_line_and_skips_oversized() {
        const BIG: usize = 8 * 1024 * 1024;
        let big = format!("{{\"type\":\"event\",\"value\":\"{}\"}}", "x".repeat(BIG));
        let oversized = "y".repeat(MAX_LINE + 1);
        let tail = "{\"type\":\"event\",\"value\":\"tail\"}";
        let bytes = format!("{big}\n{oversized}\n{tail}\n").into_bytes();
        let mut channel = feed(bytes, 64 * 1024).await;

        let event = channel.next_event().await.unwrap();
        assert_eq!(event["type"], "event");
        assert_eq!(event["value"].as_str().unwrap().len(), BIG);

        let diagnostic = channel.next_event().await.unwrap();
        assert_eq!(diagnostic["type"], DIAGNOSTIC_TYPE);
        assert!(diagnostic["bytes"].as_u64().unwrap() > MAX_LINE as u64);

        assert_eq!(channel.next_event().await.unwrap()["value"], "tail");
        assert!(channel.next_event().await.is_none());
    }

    #[tokio::test]
    async fn malformed_line_yields_one_diagnostic_and_reader_goes_on() {
        let mut channel = feed(b"not json\n{\"type\":\"event\",\"n\":7}\n".to_vec(), 4096).await;
        let diagnostic = channel.next_event().await.unwrap();
        assert_eq!(diagnostic["type"], DIAGNOSTIC_TYPE);
        assert_eq!(channel.next_event().await.unwrap()["n"], 7);
    }

    /// Сервер получает сначала просроченный `prompt`, затем посторонний запрос и
    /// между ними кладёт события и кадры из `middle`.
    fn serve_unrelated<R, W>(
        read: R,
        mut write: W,
        middle: Vec<String>,
    ) -> tokio::task::JoinHandle<()>
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let mut request = String::new();
            let mut reader = BufReader::new(read);
            reader.read_line(&mut request).await.unwrap();
            request.clear();
            reader.read_line(&mut request).await.unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let id = request["id"].clone();
            let mut lines = String::from("{\"type\":\"event\",\"n\":1}\n");
            for line in &middle {
                lines.push_str(line);
                lines.push('\n');
            }
            lines.push_str(&format!(
                "{{\"type\":\"response\",\"id\":{id},\"command\":\"get_state\",\"success\":true,\"data\":{{\"ok\":true}}}}\n"
            ));
            lines.push_str("{\"type\":\"event\",\"n\":2}\n");
            write.write_all(lines.as_bytes()).await.unwrap();
            write.shutdown().await.unwrap();
        })
    }

    /// Запоздалый ответ на просроченный `prompt` не теряется, пока адаптер ждёт
    /// посторонний ответ: он встаёт в очередь по месту прихода, один раз.
    #[tokio::test]
    async fn late_prompt_response_is_parked_once_during_an_unrelated_request() {
        let (channel_write, test_read) = duplex(4096);
        let (test_write, channel_read) = duplex(4096);
        let mut channel = channel(channel_write, channel_read);
        let late = "{\"type\":\"response\",\"id\":\"c_cmd_1\",\"command\":\"prompt\",\"success\":true,\"data\":{\"disposition\":\"started\"}}".to_owned();
        let server = serve_unrelated(test_read, test_write, vec![late.clone(), late]);
        channel
            .write_raw(&json!({"id": "c_cmd_1", "type": "prompt", "message": "hi"}))
            .unwrap();
        channel.retain_late_prompt("c_cmd_1", None, false);
        let data = channel
            .request("get_state", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(data["ok"], true);
        assert_eq!(channel.next_event().await.unwrap()["n"], 1);
        let parked = channel.next_event().await.unwrap();
        assert_eq!(parked["id"], "c_cmd_1");
        assert_eq!(parked["command"], "prompt");
        assert_eq!(channel.next_event().await.unwrap()["n"], 2);
        assert!(channel.next_event().await.is_none());
        server.await.unwrap();
    }

    /// Ответ ожидающего ручного сжатия не теряется во время постороннего
    /// запроса: встаёт в очередь один раз и только по точному id.
    #[tokio::test]
    async fn late_compact_response_is_parked_once_during_an_unrelated_request() {
        let compact = "{\"type\":\"response\",\"id\":\"m_cmd_1\",\"command\":\"compact\",\"success\":true,\"data\":{\"tokensBefore\":120}}".to_owned();
        let wrong = "{\"type\":\"response\",\"id\":\"m_old\",\"command\":\"compact\",\"success\":true,\"data\":{\"tokensBefore\":1}}".to_owned();
        for (retain, middle, parked) in [
            (
                Some("m_cmd_1"),
                vec![wrong.clone(), compact.clone(), compact.clone()],
                true,
            ),
            (Some("m_other"), vec![compact.clone()], false),
            (None, vec![compact.clone()], false),
        ] {
            let (channel_write, test_read) = duplex(4096);
            let (test_write, channel_read) = duplex(4096);
            let mut channel = channel(channel_write, channel_read);
            let server = serve_unrelated(test_read, test_write, middle);
            channel
                .write_raw(&json!({"id": "m_cmd_1", "type": "compact"}))
                .unwrap();
            if let Some(id) = retain {
                channel.retain_late_compact(id);
            }
            let data = channel
                .request("get_state", json!({}), Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(data["ok"], true);
            assert_eq!(channel.next_event().await.unwrap()["n"], 1);
            if parked {
                let response = channel.next_event().await.unwrap();
                assert_eq!(response["id"], "m_cmd_1");
                assert_eq!(response["command"], "compact");
            }
            assert_eq!(channel.next_event().await.unwrap()["n"], 2);
            assert!(channel.next_event().await.is_none());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn cleared_compact_retention_drops_late_response() {
        let (channel_write, test_read) = duplex(4096);
        let (test_write, channel_read) = duplex(4096);
        let mut channel = channel(channel_write, channel_read);
        let compact = "{\"type\":\"response\",\"id\":\"m_cmd_1\",\"command\":\"compact\",\"success\":true,\"data\":{\"tokensBefore\":120}}".to_owned();
        let server = serve_unrelated(test_read, test_write, vec![compact]);
        channel
            .write_raw(&json!({"id": "m_cmd_1", "type": "compact"}))
            .unwrap();
        channel.retain_late_compact("m_cmd_1");
        channel.clear_late_compact();
        let data = channel
            .request("get_state", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(data["ok"], true);
        assert_eq!(channel.next_event().await.unwrap()["n"], 1);
        assert_eq!(channel.next_event().await.unwrap()["n"], 2);
        assert!(channel.next_event().await.is_none());
        server.await.unwrap();
    }

    /// Без удержания или с чужим id поздний ответ отбрасывается как раньше, а
    /// снятие удержания (перезапуск, замена процесса) тоже его отбрасывает.
    #[tokio::test]
    async fn unretained_late_responses_are_still_dropped() {
        for retain in [None, Some("c_other_1"), Some("c_cmd_1")] {
            let (channel_write, test_read) = duplex(4096);
            let (test_write, channel_read) = duplex(4096);
            let mut channel = channel(channel_write, channel_read);
            let late = "{\"type\":\"response\",\"id\":\"c_cmd_1\",\"command\":\"prompt\",\"success\":true,\"data\":{\"disposition\":\"started\"}}".to_owned();
            let server = serve_unrelated(test_read, test_write, vec![late]);
            channel
                .write_raw(&json!({"id": "c_cmd_1", "type": "prompt", "message": "hi"}))
                .unwrap();
            if let Some(id) = retain {
                channel.retain_late_prompt(id, None, false);
                if id == "c_cmd_1" {
                    channel.clear_late_prompt();
                }
            }
            let data = channel
                .request("get_state", json!({}), Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(data["ok"], true);
            assert_eq!(channel.next_event().await.unwrap()["n"], 1);
            assert_eq!(channel.next_event().await.unwrap()["n"], 2);
            assert!(channel.next_event().await.is_none());
            server.await.unwrap();
        }
    }

    /// Отказ команды прежнего запроса, уже лежащий в `pending`, удержание не
    /// отравляет: засчитывается только кадр, принятый после удержания.
    #[tokio::test]
    async fn late_watch_counts_only_errors_received_after_retention() {
        let (channel_write, test_read) = duplex(4096);
        let (test_write, channel_read) = duplex(4096);
        let mut channel = channel(channel_write, channel_read);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(test_read);
            let mut write = test_write;
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                let id = request["id"].clone();
                let text = format!(
                    "{{\"type\":\"extension_error\",\"extensionPath\":\"command:boom\",\"event\":\"command\",\"error\":\"x\"}}\n{{\"type\":\"response\",\"id\":{id},\"command\":\"get_state\",\"success\":true,\"data\":{{\"ok\":true}}}}\n"
                );
                if write.write_all(text.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        channel
            .write_raw(&json!({"id": "c_cmd_1", "type": "prompt", "message": "hi"}))
            .unwrap();
        let data = channel
            .request("get_state", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(data["ok"], true);
        channel.retain_late_prompt("c_cmd_1", Some("command:boom"), false);
        let drained = channel.next_event().await.unwrap();
        assert_eq!(drained["type"], "extension_error");
        assert!(
            !channel.late_prompt_failed(),
            "a queued error from before the retention must not count"
        );
        let data = channel
            .request("get_state", json!({}), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(data["ok"], true);
        assert!(
            channel.late_prompt_failed(),
            "an error received after the retention must count"
        );
        channel.clear_late_prompt();
        assert!(!channel.late_prompt_failed());
        drop(channel);
        server.await.unwrap();
    }

    struct PartialBroken {
        calls: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    }

    impl AsyncWrite for PartialBroken {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            let calls = self.get_mut().calls.clone();
            let mut calls = calls.lock().unwrap();
            calls.push(buf.len());
            if calls.len() == 1 {
                std::task::Poll::Ready(Ok(buf.len().min(8)))
            } else {
                std::task::Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct GateState {
        calls: usize,
        released: bool,
        waker: Option<std::task::Waker>,
        bytes: Vec<u8>,
    }

    struct GatedWriter(std::sync::Arc<std::sync::Mutex<GateState>>);

    impl AsyncWrite for GatedWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            let state = self.get_mut().0.clone();
            let mut state = state.lock().unwrap();
            state.calls += 1;
            if !state.released {
                state.waker = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
            state.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn broken_reader_fails_flush_once_while_stdout_stays_live() {
        let (stdin_writer, stdin_reader) = duplex(64);
        drop(stdin_reader);
        let (mut stdout_writer, channel_read) = duplex(64);
        let mut channel = channel(stdin_writer, channel_read);
        channel
            .write_raw(&json!({"id": "m_compact", "type": "compact"}))
            .unwrap();
        let error = channel.flush().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(channel.out.is_empty());
        assert_eq!(channel.out_pos, 0);
        assert!(channel.writer.is_none());
        assert!(
            channel
                .write_raw(&json!({"id": "m_2", "type": "compact"}))
                .is_err()
        );
        stdout_writer
            .write_all(b"{\"type\":\"event\",\"n\":1}\n")
            .await
            .unwrap();
        assert_eq!(channel.next_event().await.unwrap()["n"], 1);
    }

    #[tokio::test]
    async fn partial_write_failure_is_not_retried() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (_stdout_writer, channel_read) = duplex(64);
        let mut channel = channel(
            PartialBroken {
                calls: calls.clone(),
            },
            channel_read,
        );
        channel
            .write_raw(&json!({"id": "m_compact", "type": "compact"}))
            .unwrap();
        let error = channel.flush().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert!(channel.out.is_empty());
        assert_eq!(channel.out_pos, 0);
        assert!(channel.writer.is_none());
        let retry = channel.flush().await.unwrap_err();
        assert_eq!(retry.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            calls.lock().unwrap().len(),
            2,
            "a failed flush must not retry bytes or a broken writer"
        );
    }

    #[tokio::test]
    async fn slow_successful_flush_stays_pending_until_released() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(GateState::default()));
        let (_stdout_writer, channel_read) = duplex(64);
        let mut channel = channel(GatedWriter(state.clone()), channel_read);
        channel
            .write_raw(&json!({"id": "m_compact", "type": "compact"}))
            .unwrap();
        let expected = channel.out.clone();
        let mut flush = Box::pin(channel.flush());
        let first = tokio::select! {
            biased;
            result = &mut flush => Some(result),
            () = std::future::ready(()) => None,
        };
        assert!(first.is_none(), "flush must stay pending, not fail");
        {
            let mut gate = state.lock().unwrap();
            assert_eq!(gate.calls, 1);
            gate.released = true;
            if let Some(waker) = gate.waker.take() {
                waker.wake();
            }
        }
        flush.await.unwrap();
        let gate = state.lock().unwrap();
        assert_eq!(gate.bytes, expected);
        drop(gate);
        assert!(channel.out.is_empty());
        assert!(channel.writer.is_some());
    }

    #[tokio::test]
    async fn refused_response_maps_to_refused_error() {
        let (channel_write, mut test_read) = duplex(4096);
        let (mut test_write, channel_read) = duplex(4096);
        let mut channel = channel(channel_write, channel_read);
        let server = tokio::spawn(async move {
            let mut request = String::new();
            BufReader::new(&mut test_read)
                .read_line(&mut request)
                .await
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let id = request["id"].clone();
            let line = format!(
                "{{\"type\":\"response\",\"id\":{id},\"command\":\"prompt\",\"success\":false,\"error\":\"Agent is already processing\"}}\n"
            );
            test_write.write_all(line.as_bytes()).await.unwrap();
        });
        let error = channel
            .request("prompt", json!({"message": "hi"}), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RpcError::Refused(message) if message == "Agent is already processing"),
            "{error}"
        );
        server.await.unwrap();
    }
}
