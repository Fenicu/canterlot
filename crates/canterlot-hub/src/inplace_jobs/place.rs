//! Размещение задач с исходниками: хаб сам выбирает машину из раннеров несущей и самой
//! несущей. Задача без подходящего места остаётся в `waiting_runner` без машины, а
//! `place_waiting_in_tx` вызывается при подаче, при освобождении места, при подключении
//! раннера, при включении выключателя и таймером как страховка.
//!
//! Порядок блокировок: замки машин несущей и её раннеров (по возрастанию идентификатора),
//! затем строка задачи, затем счётчик событий. Замки машин берутся все сразу и блокирующе:
//! две параллельные расстановки одной несущей идут в одном порядке и не замыкают цикл, а
//! привязка в одной из них видна другой через `occupied_in_tx`.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Job, State, emit_changed, lock_machine, lock_row, max_running_in_tx, notify_outbox,
    occupied_in_tx, repo_dir_name,
};
use crate::session::{Availability, Registry};

/// Виды места в `placement` задачи.
pub const PLACEMENT_LOCAL: &str = "local";
pub const PLACEMENT_RUNNER: &str = "runner";
pub const PLACEMENT_CLOUD: &str = "cloud";

/// Задача под гейт идёт по местам в порядке рангов и ждёт верхнее, пока оно занято или
/// облако ещё может запуститься; остальные виды лизинга берут первое свободное место.
const LEASE_GATE: &str = "gate";

/// Кандидат на размещение: сама несущая или её раннер; ранг у обоих из своей строки.
#[derive(sqlx::FromRow, Debug, Clone)]
pub(crate) struct Candidate {
    id: Uuid,
    rank: i32,
    labels: Vec<String>,
    root_dir: Option<String>,
    accepts_remote_work: bool,
    capabilities: Vec<String>,
    /// Строка облачного раннера: единственное место с видом `cloud`.
    is_cloud: bool,
}

impl Candidate {
    fn is_carrier(&self, carrier: Uuid) -> bool {
        self.id == carrier
    }

    fn capable(&self) -> bool {
        self.capabilities
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_JOBS_INPLACE_V1)
    }

    fn has_labels(&self, wanted: &[String]) -> bool {
        wanted.iter().all(|label| self.labels.contains(label))
    }

    /// Место подходит задаче по виду места (или названной машине) и меткам. Облачное место
    /// сверяется с профилем из снимка или настройки, а не с полями своей строки: строка
    /// появляется с окном, и её ранг и метки могут отстать от профиля. Возможность воркера
    /// сюда не входит: до её отчёта окно на подходе, но задачу ещё нельзя отдавать.
    fn matches(&self, carrier: Uuid, job: &Job, cloud: Option<&CloudSpec>) -> bool {
        if self.is_cloud
            && let Some(cloud) = cloud
        {
            return cloud.matches(job, Some(self.id));
        }
        // Названная машина берёт только свою задачу, виды места на неё не действуют.
        let allowed = match job.requested_machine_id {
            Some(requested) => self.id == requested,
            None => self.allowed_by(carrier, &job.placement),
        };
        allowed && self.has_labels(&job.labels)
    }

    /// Место берёт новую работу сейчас: подходит задаче, воркер сообщил возможность, он на
    /// связи и не на паузе. Несущая берёт свою работу и на паузе выключателя.
    fn takes(
        &self,
        carrier: Uuid,
        job: &Job,
        cloud: Option<&CloudSpec>,
        registry: &Registry,
    ) -> bool {
        self.capable()
            && self.matches(carrier, job, cloud)
            && registry.availability(self.id) == Availability::Available
            && (self.is_carrier(carrier) || self.accepts_remote_work)
    }

    fn allowed_by(&self, carrier: Uuid, placement: &[String]) -> bool {
        let kind = if self.is_cloud {
            PLACEMENT_CLOUD
        } else if self.is_carrier(carrier) {
            PLACEMENT_LOCAL
        } else {
            PLACEMENT_RUNNER
        };
        placement.iter().any(|allowed| allowed == kind)
    }
}

/// Облако как место: ранг и метки профиля. Расстановка берёт их из свежего снимка службы,
/// сама служба — из настройки.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudSpec {
    pub rank: i32,
    pub labels: Vec<String>,
}

impl CloudSpec {
    /// Задача может идти в облако: вид места допускает `cloud` (или она названа облачной
    /// строке) и метки входят в метки профиля.
    fn matches(&self, job: &Job, row: Option<Uuid>) -> bool {
        let allowed = match job.requested_machine_id {
            Some(requested) => Some(requested) == row,
            None => job.placement.iter().any(|kind| kind == PLACEMENT_CLOUD),
        };
        allowed && job.labels.iter().all(|label| self.labels.contains(label))
    }
}

impl From<&crate::config::CloudConfig> for CloudSpec {
    fn from(config: &crate::config::CloudConfig) -> Self {
        Self {
            rank: config.rank,
            labels: config.labels.clone(),
        }
    }
}

impl From<&crate::cloud::budget::Quote> for CloudSpec {
    fn from(quote: &crate::cloud::budget::Quote) -> Self {
        Self {
            rank: quote.rank,
            labels: quote.labels.clone(),
        }
    }
}

/// Ждёт ли задача под гейт облако и на каком основании.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Не ждёт.
    No,
    /// Окно уже создаётся: его ждут, что бы ни делали статичные раннеры.
    Window,
    /// Окно откроет автоматический режим: ждут, пока все статичные раннеры, которые могли бы
    /// взять задачу, наблюдаемо недоступны (срок в десять минут копит служба).
    Auto,
}

/// Решение расстановки для одной задачи.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Привязать к кандидату с этим номером.
    Place(usize),
    /// Место на связи занято: задача под гейт ждёт его.
    Busy,
    /// Задача ждёт облако: окно идёт или откроется.
    Cloud,
    /// Места нет; задача остаётся в очереди.
    Nowhere,
}

/// Всё, от чего зависит решение: общее у расстановки, службы окон и транзакции создания,
/// чтобы задача не ждала окно, которого служба не откроет, а служба не открывала окно,
/// которого расстановка не использует.
struct Env<'a> {
    registry: &'a Registry,
    carrier: Uuid,
    /// По рангу, облачная строка с рангом профиля.
    all: &'a [Candidate],
    cloud: Option<&'a CloudSpec>,
    now: DateTime<Utc>,
}

impl Env<'_> {
    fn cloud_row(&self) -> Option<Uuid> {
        self.all
            .iter()
            .find(|candidate| candidate.is_cloud)
            .map(|candidate| candidate.id)
    }

    /// Статичные раннеры несущей, которые могли бы взять задачу, будь они на связи.
    fn static_runners<'s>(&'s self, job: &'s Job) -> impl Iterator<Item = &'s Candidate> + 's {
        self.all.iter().filter(move |candidate| {
            !candidate.is_carrier(self.carrier)
                && !candidate.is_cloud
                && candidate.capable()
                && candidate.matches(self.carrier, job, self.cloud)
        })
    }

    /// Задача ждёт облако на месте облака в порядке.
    async fn waits_for_cloud(
        &self,
        conn: &mut PgConnection,
        job: &Job,
        hold: Hold,
    ) -> Result<bool, sqlx::Error> {
        let Some(cloud) = self.cloud else {
            return Ok(false);
        };
        if !cloud.matches(job, self.cloud_row()) {
            return Ok(false);
        }
        match hold {
            Hold::No => Ok(false),
            Hold::Window => Ok(true),
            Hold::Auto => {
                // Служба откроет окно, только если все такие раннеры недоступны непрерывно
                // (`static_runners_down`). Раннер на связи или без наблюдения даст `false`:
                // ждать окно, которого не будет, нельзя.
                for runner in self.static_runners(job) {
                    if !crate::cloud::budget::runner_is_down(
                        conn,
                        self.registry,
                        runner.id,
                        self.now,
                    )
                    .await?
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }
}

/// Решение для одной задачи по порядку мест. Не берёт замков и не пишет: им пользуются и
/// расстановка, и подсчёт облачного спроса.
async fn decide(
    conn: &mut PgConnection,
    env: &Env<'_>,
    job: &Job,
    hold: Hold,
) -> Result<Verdict, sqlx::Error> {
    let gate = job.lease == LEASE_GATE;
    let hold = if gate { hold } else { Hold::No };
    let row = env.cloud_row().is_some();
    // Место облака в порядке уже учтено: его строка встретилась или запустимость решена.
    let mut settled = false;
    let mut local_ok = None;
    for (index, candidate) in env.all.iter().enumerate() {
        // Облачной строки нет (окна не было): место облака по рангу профиля.
        if hold != Hold::No
            && !settled
            && !row
            && !candidate.is_cloud
            // Равный ранг — несущая или раннер впереди: за ничью облако не платят.
            && env.cloud.is_some_and(|cloud| candidate.rank < cloud.rank)
        {
            settled = true;
            if env.waits_for_cloud(conn, job, hold).await? {
                return Ok(Verdict::Cloud);
            }
        }
        // Рабочий каталог на несущей обязан остаться в домене исходников.
        if candidate.is_carrier(env.carrier) {
            if local_ok.is_none() {
                local_ok = Some(
                    carrier_workdir_in_domain(
                        conn,
                        env.carrier,
                        job.source_repo.as_deref().unwrap_or_default(),
                        job.source_domain.as_deref().unwrap_or_default(),
                    )
                    .await?,
                );
            }
            if local_ok == Some(false) {
                continue;
            }
        }
        if !candidate.takes(env.carrier, job, env.cloud, env.registry) {
            // Облачная строка осталась от прошлого окна, выключена или ещё не сообщила
            // возможности: ждать ли окно, решает общий признак.
            if hold != Hold::No
                && !settled
                && candidate.is_cloud
                && candidate.matches(env.carrier, job, env.cloud)
            {
                settled = true;
                if env.waits_for_cloud(conn, job, hold).await? {
                    return Ok(Verdict::Cloud);
                }
            }
            continue;
        }
        if occupied_in_tx(conn, candidate.id).await?
            >= max_running_in_tx(conn, candidate.id).await?
        {
            // Место на связи, но занято: задача под гейт ждёт его, а не уходит ниже.
            if gate {
                return Ok(Verdict::Busy);
            }
            continue;
        }
        return Ok(Verdict::Place(index));
    }
    // Облако ниже всех мест: до него дошли, значит, выше места нет.
    if hold != Hold::No && !settled && !row && env.waits_for_cloud(conn, job, hold).await? {
        return Ok(Verdict::Cloud);
    }
    Ok(Verdict::Nowhere)
}

/// Порядок мест: облачная строка получает ранг профиля, больший ранг раньше, при равенстве
/// меньший идентификатор.
fn order(all: &mut [Candidate], cloud: Option<&CloudSpec>) {
    if let Some(cloud) = cloud {
        for candidate in all.iter_mut().filter(|candidate| candidate.is_cloud) {
            candidate.rank = cloud.rank;
        }
    }
    // При равном ранге облачная строка после остальных: порядок тот же, что у места облака,
    // пока строки нет (`decide`).
    all.sort_by(|a, b| {
        b.rank
            .cmp(&a.rank)
            .then(a.is_cloud.cmp(&b.is_cloud))
            .then(a.id.cmp(&b.id))
    });
}

/// Облачный спрос несущей: множество ожидающих задач, которые облако обслужит. Одна функция
/// и для расстановки, и для службы, и для транзакции создания, и по одному снимку:
///
/// - задача под гейт входит, только если `decide` отдаёт её облаку (`Hold::Auto`): выше
///   места нет или заняты места, которых она не ждёт, а все статичные раннеры, которые
///   могли бы взять именно её, наблюдаемо недоступны;
/// - остальная работа входит, если все статичные раннеры, которые могли бы взять именно её,
///   наблюдаемо недоступны (раннер на связи или без наблюдения окно не откроет).
///
/// Статичные раннеры спроса — объединение раннеров только задач из множества; их непрерывную
/// недоступность копит служба (`static_runners_down`). Проверок по другому набору раннеров
/// нигде нет.
pub async fn cloud_demand(
    conn: &mut PgConnection,
    registry: &Registry,
    carrier: Uuid,
    cloud: &CloudSpec,
    now: DateTime<Utc>,
) -> Result<crate::cloud::budget::CloudDemand, sqlx::Error> {
    demand_for(conn, registry, carrier, cloud, now, false).await
}

/// То же в транзакции создания окна: ждущие задачи спроса берутся `for share`, и отмена или
/// привязка, которые идут параллельно, либо видны этому чтению, либо ждут вставки окна. Замки
/// после замков бюджета и слота карточки; ни один путь не берёт строки задач раньше них.
pub async fn cloud_demand_locked(
    conn: &mut PgConnection,
    registry: &Registry,
    carrier: Uuid,
    cloud: &CloudSpec,
    now: DateTime<Utc>,
) -> Result<crate::cloud::budget::CloudDemand, sqlx::Error> {
    demand_for(conn, registry, carrier, cloud, now, true).await
}

async fn demand_for(
    conn: &mut PgConnection,
    registry: &Registry,
    carrier: Uuid,
    cloud: &CloudSpec,
    now: DateTime<Utc>,
    lock: bool,
) -> Result<crate::cloud::budget::CloudDemand, sqlx::Error> {
    if crate::maintenance::active_block_in_tx(conn, carrier)
        .await?
        .is_some()
    {
        return Ok(crate::cloud::budget::CloudDemand::default());
    }
    let mut all = candidates(conn, carrier).await?;
    order(&mut all, Some(cloud));
    let env = Env {
        registry,
        carrier,
        all: &all,
        cloud: Some(cloud),
        now,
    };
    demand_in(conn, &env, Hold::Auto, lock).await
}

async fn demand_in(
    conn: &mut PgConnection,
    env: &Env<'_>,
    hold: Hold,
    lock: bool,
) -> Result<crate::cloud::budget::CloudDemand, sqlx::Error> {
    let cloud = env.cloud.expect("a demand is counted for a cloud profile");
    let query = if lock {
        "select * from jobs
              where state = 'waiting_runner' and carrier_id = $1 and labels <@ $2
                and 'cloud' = any(placement)
                and (requested_machine_id is null
                     or requested_machine_id = (select cloud_machine_id from cloud_budget
                                                  where singleton))
              order by created_at, id for share"
    } else {
        "select * from jobs
              where state = 'waiting_runner' and carrier_id = $1 and labels <@ $2
                and 'cloud' = any(placement)
                and (requested_machine_id is null
                     or requested_machine_id = (select cloud_machine_id from cloud_budget
                                                  where singleton))
              order by created_at, id"
    };
    let jobs: Vec<Job> = sqlx::query_as(query)
        .bind(env.carrier)
        .bind(&cloud.labels)
        .fetch_all(&mut *conn)
        .await?;
    let mut demand = crate::cloud::budget::CloudDemand::default();
    let mut down: std::collections::HashMap<Uuid, bool> = std::collections::HashMap::new();
    for job in &jobs {
        let runners: Vec<Uuid> = env.static_runners(job).map(|runner| runner.id).collect();
        let gate = job.lease == LEASE_GATE;
        let served = if gate {
            decide(conn, env, job, hold).await? == Verdict::Cloud
        } else {
            let mut all_down = true;
            for runner in &runners {
                let is_down = match down.get(runner) {
                    Some(is_down) => *is_down,
                    None => {
                        let is_down = crate::cloud::budget::runner_is_down(
                            conn,
                            env.registry,
                            *runner,
                            env.now,
                        )
                        .await?;
                        down.insert(*runner, is_down);
                        is_down
                    }
                };
                if !is_down {
                    all_down = false;
                    break;
                }
            }
            all_down
        };
        if served {
            demand.minutes += i64::from(job.expected_minutes);
            demand.gate_jobs += i64::from(gate);
            for runner in runners {
                if !demand.static_runners.contains(&runner) {
                    demand.static_runners.push(runner);
                }
            }
        }
    }
    Ok(demand)
}

/// Профиль идущего окна, записанный в него при создании: не зависит от свежести цены.
async fn coming_spec(
    conn: &mut PgConnection,
    carrier: Uuid,
) -> Result<Option<CloudSpec>, sqlx::Error> {
    let row: Option<(i32, Vec<String>)> = sqlx::query_as(
        "select cloud_rank, cloud_labels from cloud_windows
          where state = any($1) and cloud_carrier = $2 and cloud_labels is not null
          order by created_at limit 1",
    )
    .bind(crate::cloud::windows::coming_states())
    .bind(carrier)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(rank, labels)| CloudSpec { rank, labels }))
}

/// Ждут ли задачи под гейт облако в этом проходе расстановки. Идущее окно ждут и без свежей
/// цены; новое окно — только по свежему снимку и тем же условиям, что у службы.
async fn pass_hold(
    conn: &mut PgConnection,
    env: &Env<'_>,
    quote: Option<&crate::cloud::budget::Quote>,
) -> Result<Hold, sqlx::Error> {
    use crate::cloud::budget;
    if budget::has_window_coming(conn).await? {
        return Ok(Hold::Window);
    }
    let Some(quote) = quote else {
        return Ok(Hold::No);
    };
    if !budget::auto_start_clear(conn).await? {
        return Ok(Hold::No);
    }
    let demand = demand_in(conn, env, Hold::Auto, false).await?;
    Ok(if budget::auto_start_allowed(conn, quote, &demand).await? {
        Hold::Auto
    } else {
        Hold::No
    })
}

async fn candidates(conn: &mut PgConnection, carrier: Uuid) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(
        "select m.id, m.rank, m.labels, m.root_dir, m.accepts_remote_work, m.capabilities,
                exists(select 1 from cloud_budget b where b.cloud_machine_id = m.id) as is_cloud
         from machines m
         where m.id = $1
            or (m.parent_machine_id = $1 and m.role = 'runner'
                and exists(select 1 from machine_credentials c
                            where c.machine_id = m.id and c.revoked_at is null))
         order by m.id",
    )
    .bind(carrier)
    .fetch_all(conn)
    .await
}

/// Замки машин несущей и её раннеров: все сразу и по возрастанию идентификатора. Заявка `auto`
/// берёт их до допуска заказчика (`lock_admission`), как диспетчер машины
/// (`dispatch_machine_in_tx`: замок машины, потом допуск), поэтому пути не замыкают цикл.
/// Замок транзакционный и повторяемый: расстановка после этого берёт те же замки снова.
pub(crate) async fn lock_candidates(
    conn: &mut PgConnection,
    carrier: Uuid,
) -> Result<Vec<Candidate>, sqlx::Error> {
    let all = candidates(conn, carrier).await?;
    for candidate in &all {
        lock_machine(conn, candidate.id).await?;
    }
    Ok(all)
}

/// Сортированный машинный допуск для сноса облачного окна и выпуска ждущих повтора:
/// несущая, текущие кандидаты и старый cloud id (даже если раннер уже отозван).
/// Возвращает false, если состав или cloud id изменились, пока ждали замки; новые
/// машины после этого не добираются.
pub(crate) async fn lock_cleanup_admission_in_tx(
    conn: &mut PgConnection,
    carrier: Uuid,
    old_cloud: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let mut ids: Vec<Uuid> = candidates(conn, carrier)
        .await?
        .into_iter()
        .map(|candidate| candidate.id)
        .collect();
    if let Some(cloud) = old_cloud {
        ids.push(cloud);
    }
    ids.sort_unstable();
    ids.dedup();
    for id in &ids {
        lock_machine(conn, *id).await?;
    }
    let mut after: Vec<Uuid> = candidates(conn, carrier)
        .await?
        .into_iter()
        .map(|candidate| candidate.id)
        .collect();
    let current_cloud: Option<Uuid> =
        sqlx::query_scalar("select cloud_machine_id from cloud_budget where singleton")
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    if let Some(cloud) = current_cloud {
        after.push(cloud);
    }
    after.sort_unstable();
    after.dedup();
    Ok(ids == after)
}

/// Задача, которую можно когда-нибудь разместить: есть настроенное место с её метками среди
/// разрешённых видов. Включённость, связь и свободные места не считаются: это отказ при
/// подаче, а не ожидание. Настроенный облачный профиль — тоже место (`cloud`): его строка
/// появляется только с первым окном, поэтому ожидание допустимо и без неё.
pub async fn satisfiable(
    conn: &mut PgConnection,
    carrier: Uuid,
    labels: &[String],
    placement: &[String],
    repo: &str,
    domain: &str,
    cloud_labels: Option<&[String]>,
) -> Result<bool, sqlx::Error> {
    // Несущая подходит, только если её рабочий каталог остаётся в домене исходников.
    let local_ok = carrier_workdir_in_domain(conn, carrier, repo, domain).await?;
    let by_machine = candidates(conn, carrier).await?.iter().any(|candidate| {
        candidate.capable()
            && candidate.allowed_by(carrier, placement)
            && candidate.has_labels(labels)
            && (local_ok || !candidate.is_carrier(carrier))
    });
    if by_machine {
        return Ok(true);
    }
    Ok(cloud_labels.is_some_and(|cloud| {
        placement.iter().any(|kind| kind == PLACEMENT_CLOUD)
            && labels.iter().all(|label| cloud.contains(label))
    }))
}

/// Ключ голого репозитория: имя каталога и 12 первых шестнадцатеричных знаков sha256 от
/// абсолютного пути. Одинаковые имена в разных местах не делят хранилище объектов.
///
/// Имя в ключе сводится к `[A-Za-z0-9._-]`: другие знаки (пробел, `+`, юникод) заменяются на
/// `-`, а точки и пустое имя (`.`, `..`, ``) дают `repo`. Хеш считается от настоящего пути, так
/// что разные пути с одинаково сведённым именем ключей не делят. Несущая принимает ровно этот
/// алфавит (`valid_key`), поэтому задача не доходит до подготовки и не падает на имени.
pub fn repo_key(repo: &str) -> String {
    let digest = Sha256::digest(repo.as_bytes());
    let hash: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name: String = repo_dir_name(repo)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = if name.chars().all(|c| c == '.') {
        "repo".to_owned()
    } else {
        name
    };
    format!("{name}-{hash}")
}

/// Имя каталога попытки: `<id>` у первой и `<id>-<попытка>` у повтора. Повтор не делит каталог
/// с прежней попыткой, а несущая сверяет имя с попыткой из команды.
pub fn job_dir_name(job: Uuid, attempt: i32) -> String {
    if attempt <= 1 {
        job.to_string()
    } else {
        format!("{job}-{attempt}")
    }
}

/// Рабочий каталог задачи на самой несущей:
/// `<каталог над репозиторием>/.canterlot-jobs/<имя репозитория>/<каталог попытки>`.
pub fn carrier_workdir(repo: &str, job: Uuid, attempt: i32) -> String {
    let trimmed = repo.trim_end_matches('/');
    let parent = trimmed.rsplit_once('/').map_or("", |(parent, _)| parent);
    format!(
        "{parent}/.canterlot-jobs/{}/{}",
        repo_dir_name(repo),
        job_dir_name(job, attempt)
    )
}

/// Рабочий каталог на несущей остаётся в домене исходников? Он лежит над репозиторием, и если
/// сам репозиторий — рабочий корень, то каталог над ним уже по пути «личный». Такой задаче на
/// несущей места нет: она отказывается (`domain_mismatch`) или идёт только на раннер.
/// Проще, чем класть каталог внутрь репозитория и прятать его в `.git/info/exclude`.
pub async fn carrier_workdir_in_domain(
    conn: &mut PgConnection,
    carrier: Uuid,
    repo: &str,
    domain: &str,
) -> Result<bool, sqlx::Error> {
    let workdir = carrier_workdir(repo, Uuid::nil(), 1);
    let found = crate::memory::path_domain(conn, carrier, &workdir).await?;
    Ok(found.map(crate::memory::MemoryDomain::as_str) == Some(domain))
}

/// Рабочий каталог задачи: на раннере `<root>/jobs/<домен>/<каталог попытки>`, на самой
/// несущей `carrier_workdir`.
pub fn workdir_for(job: &Job, root_dir: Option<&str>, on_carrier: bool) -> Option<String> {
    let repo = job.source_repo.as_deref()?;
    let domain = job.source_domain.as_deref()?;
    if on_carrier {
        Some(carrier_workdir(repo, job.id, job.attempt))
    } else {
        Some(format!(
            "{}/jobs/{domain}/{}",
            root_dir?.trim_end_matches('/'),
            job_dir_name(job.id, job.attempt)
        ))
    }
}

/// Привязка: машина, рабочий каталог, команда подготовки несущей. Под замками машины и строки.
async fn bind_in_tx(
    conn: &mut PgConnection,
    job: &Job,
    carrier: Uuid,
    target: &Candidate,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    bind_target_in_tx(
        conn,
        job,
        carrier,
        target.id,
        target.root_dir.as_deref(),
        correlation_id,
    )
    .await
}

/// Метки задачи — подмножество меток машины. Для названной машины это условие допуска: имя
/// не отменяет требования к раннеру (например, ядро для проверки).
pub async fn machine_has_labels(
    conn: &mut PgConnection,
    machine: Uuid,
    labels: &[String],
) -> Result<bool, sqlx::Error> {
    let have: Option<Vec<String>> = sqlx::query_scalar("select labels from machines where id=$1")
        .bind(machine)
        .fetch_optional(conn)
        .await?;
    Ok(have.is_some_and(|have| labels.iter().all(|label| have.contains(label))))
}

/// Привязка к названной машине без выбора (`machine` назван в заявке). Есть свободное место —
/// задача идёт на подготовку; места нет — она остаётся в `waiting_runner` с названной машиной
/// и ждёт её, а не встаёт в очередь машины мимо проверки места. Возвращает, привязана ли.
/// Под замком машины.
pub async fn bind_explicit_in_tx(
    conn: &mut PgConnection,
    job: &Job,
    carrier: Uuid,
    target: Uuid,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if let Some(block) = crate::maintenance::active_block_in_tx(conn, target).await? {
        tracing::info!(
            kind = "job_bind_held",
            carrier_id = %carrier,
            target_id = %target,
            round = block.round,
            operation_id = %block.operation_id,
            reason = %block.reason,
            "job binding held by maintenance fence"
        );
        sqlx::query(
            "update jobs set requested_machine_id=$2, updated_at=clock_timestamp() where id=$1",
        )
        .bind(job.id)
        .bind(target)
        .execute(&mut *conn)
        .await?;
        return Ok(false);
    }
    if occupied_in_tx(conn, target).await? >= max_running_in_tx(conn, target).await? {
        sqlx::query(
            "update jobs set requested_machine_id=$2, updated_at=clock_timestamp() where id=$1",
        )
        .bind(job.id)
        .bind(target)
        .execute(&mut *conn)
        .await?;
        return Ok(false);
    }
    let root: Option<String> = sqlx::query_scalar("select root_dir from machines where id=$1")
        .bind(target)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    bind_target_in_tx(conn, job, carrier, target, root.as_deref(), correlation_id).await?;
    Ok(true)
}

async fn bind_target_in_tx(
    conn: &mut PgConnection,
    job: &Job,
    carrier: Uuid,
    target: Uuid,
    root_dir: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let on_carrier = target == carrier;
    let Some(workdir) = workdir_for(job, root_dir, on_carrier) else {
        // Раннер без корня не бывает (проверка строки), задача без исходников сюда не идёт.
        return Ok(());
    };
    let generation: Option<i64> = if on_carrier {
        None
    } else {
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(target)
            .fetch_optional(&mut *conn)
            .await?
    };
    sqlx::query(
        "update jobs set machine_id=$2, workdir=$3, remote=$4, admission_generation=$5,
                state='staging', last_fact_at=clock_timestamp(), updated_at=clock_timestamp()
         where id=$1",
    )
    .bind(job.id)
    .bind(target)
    .bind(&workdir)
    .bind(!on_carrier)
    .bind(generation)
    .execute(&mut *conn)
    .await?;
    let moved = super::load(conn, job.id)
        .await?
        .expect("job row just updated");
    super::carrier::send_stage_in_tx(conn, &moved, root_dir.filter(|_| !on_carrier)).await?;
    emit_changed(conn, &moved, correlation_id).await?;
    notify_outbox(conn, carrier).await?;
    Ok(())
}

/// Расставляет ожидающие задачи одной несущей по порядку подачи. Возвращает, сколько привязано.
/// Свободное место — `occupied_in_tx < jobs_max_running`, кандидат на связи по реестру;
/// побеждает больший ранг, при равенстве меньший идентификатор машины.
pub async fn place_waiting_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    carrier: Uuid,
    correlation_id: Uuid,
) -> Result<usize, sqlx::Error> {
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "select id from jobs where carrier_id=$1 and state='waiting_runner'
         order by created_at, id",
    )
    .bind(carrier)
    .fetch_all(&mut *conn)
    .await?;
    if waiting.is_empty() {
        return Ok(0);
    }
    let mut all = lock_candidates(conn, carrier).await?;
    if let Some(block) = crate::maintenance::active_block_in_tx(conn, carrier).await? {
        tracing::info!(
            kind = "job_place_held",
            carrier_id = %carrier,
            round = block.round,
            operation_id = %block.operation_id,
            reason = %block.reason,
            "job placement held by maintenance fence"
        );
        return Ok(0);
    }
    let quote = crate::cloud::budget::fresh_quote(conn, carrier).await?;
    // Профиль облака: из свежего снимка, а без него из идущего окна, где он записан.
    let spec = match &quote {
        Some(quote) => Some(CloudSpec::from(quote)),
        None => coming_spec(conn, carrier).await?,
    };
    order(&mut all, spec.as_ref());
    let env = Env {
        registry,
        carrier,
        all: &all,
        cloud: spec.as_ref(),
        now: Utc::now(),
    };
    // Облако задач под гейт: решается один раз за проход, когда такая задача встретилась.
    let mut hold: Option<Hold> = None;
    let mut placed = 0;
    for id in waiting {
        let Some(job) = lock_row(conn, id).await? else {
            continue;
        };
        if job.state() != State::WaitingRunner {
            continue;
        }
        let job_hold = match hold {
            Some(hold) => hold,
            None if job.lease == LEASE_GATE && env.cloud.is_some() => {
                let decided = pass_hold(conn, &env, quote.as_ref()).await?;
                hold = Some(decided);
                decided
            }
            None => Hold::No,
        };
        if let Verdict::Place(index) = decide(conn, &env, &job, job_hold).await? {
            let target = all[index].id;
            if let Some(block) = crate::maintenance::active_block_in_tx(conn, target).await? {
                tracing::info!(
                    kind = "job_place_target_held",
                    carrier_id = %carrier,
                    target_id = %target,
                    round = block.round,
                    reason = %block.reason,
                    "job placement target held by maintenance fence"
                );
                continue;
            }
            bind_in_tx(conn, &job, carrier, &all[index], correlation_id).await?;
            placed += 1;
        }
    }
    Ok(placed)
}

/// Расстановка для несущей машины в своей транзакции: триггеры вне транзакции задач.
pub async fn place_carrier(
    pool: &sqlx::PgPool,
    registry: &Registry,
    carrier: Uuid,
) -> Result<usize, sqlx::Error> {
    let registry = registry.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move { place_waiting_in_tx(conn, &registry, carrier, Uuid::now_v7()).await })
    })
    .await
}

/// Несущие, у которых есть ожидающие раннер задачи.
pub async fn carriers_with_waiting(pool: &sqlx::PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select distinct carrier_id from jobs where state='waiting_runner' and carrier_id is not null",
    )
    .fetch_all(pool)
    .await
}

/// Несущая машины: она сама, если у неё есть ожидающие задачи, или родитель раннера. Нужна
/// триггерам по машине (подключение, выключатель).
pub async fn carrier_of(pool: &sqlx::PgPool, machine: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select case when role='runner' then parent_machine_id else id end
         from machines where id=$1",
    )
    .bind(machine)
    .fetch_optional(pool)
    .await
    .map(Option::flatten)
}
