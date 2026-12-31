#!/usr/bin/env python3
"""Подготовка обслуживания установщика: статус, один шаг PBS, безопасная отмена.

Helper вызывает только фиксированную команду `canterlot-hub maintenance-rpc` на
узле через ssh и передаёт запрос JSON в stdin (без `ssh -n` и без подстановки
значений запроса в командную строку). Ответ проверяется как строгий JSON и
сверяется с запросом, версией, исходом и точной привязкой; сырые stdout, stderr
и JSON наружу не печатаются. Только проверенный положительный ответ меняет
локальное состояние. Автоматического повтора при обрыве или негодном ответе и
перехода на прежний путь нет.

Входы (доверенные, независимо проверенные вызывающим):
  общие для всех команд:
    --hub-ssh HOST        ssh-адрес хаба установщика (не начинается с '-')
    --compose PATH        абсолютный путь compose-файла на узле
    --config PATH         абсолютный путь hub.toml на узле
  status:
    --installation-id UUID --restore-generation UUID
  prepare, abort, release, snapshot, verify:
    --session-dir DIR     частный каталог сеанса (0700, владелец euid), вне
                          откатываемого состояния хаба
    --installation-id UUID --restore-generation UUID
    --carrier-id UUID --version X.Y.Z --build-identity <40 hex>
  snapshot и verify дополнительно требуют доверенные настройки PBS:
    --proxmox-ssh HOST --proxmox-node NODE --ct-id ID
    --pbs-storage STORAGE --max-age-hours N
    --snapshot-wait-seconds N --snapshot-poll-seconds N
  Все UUID — канонические строчные, не nil. Версия и полная сборка сверяются
  без нормализации. Каталог сеанса должен быть создан вызывающим заранее;
  node/ct/storage/host и числовые границы проверяются до любых RPC, команды
  pvesh/vzdump фиксированы. При первом запуске snapshot durable сохраняет
  привязку PBS (host/node/CT/storage/max_age_hours) до ожидания и внешних
  действий; последующие snapshot/verify требуют её точного совпадения (менять
  можно только wait/poll). Возобновляемый snapshot-origin prepare_waiting
  допускает явный повтор только с теми же входами/привязкой, без готового
  архива/файла и после свежего status; повторяется ровно один шаг подготовки,
  и бэкап начинается только по свежему prepared в этом же вызове. Время
  повторно сверяется после возврата PBS content; verified_unix фиксирует
  фактическое наблюдение после ответа PBS.

Команды и исходы (stdout — только строки key=value, stderr — `error: КОД`):
  status (код 0): outcome=status, installation_match=yes, maximum_round=N,
    active=yes|no, active_phase=..., last_aborted=yes|no, last_aborted_round=N.
    Это только чтение; статус не доказывает тишину и не даёт разрешения.
  prepare — один шаг подготовки:
    * без локальной записи: status (выделяет следующий раунд от maximum_round
      только при active=null), затем атомарно сохраняет новую операцию и
      координаторов до open, затем open, затем ровно один prepare_pbs_snapshot;
    * с записью: продолжает только ту же операцию; ожидание можно явно
      перепроверить тем же вызовом;
    * outcome=prepared, attempt_id=UUID, issued_unix=N (код 0) — однократный
      свежий результат; он сохраняется до вывода и больше никогда не выдаётся;
    * outcome=waiting, blockers=код,код (код 3) — операция ждёт, разрешения нет;
    * outcome=pending (код 3) — уже есть ожидающая попытка, новый снимок не
      разрешён и её идентификатор намеренно не печатается;
    * outcome=refused, code=Код (код 1) — определённый отказ хаба;
    * outcome=uncertain, code=Код (код 4) — неизвестность; повтор и новая
      операция запрещены до ручной сверки.
  abort — отмена только точной известной привязки до намерения передачи:
    * outcome=aborted, released=yes (код 0) или released=no, blockers=... (код
      3); результат сохраняется;
    * отказ/неизвестность как выше; автоматической отмены после неизвестности
      нет.
  release — только для сохранённой отмены с released=no и только после
    status, где active=null и last_aborted точно равен сохранённой привязке:
    * outcome=released, released=yes (код 0) или outcome=release, released=no,
      blockers=... (код 3); при блокерах явный повтор release разрешён;
    * иначе отказ/неизвестность как выше, состояние не подменяется.
  snapshot — захват единственного PBS-снимка и его закрепление:
    * без записи сначала выполняет свежую подготовку in-process под тем же
      замком (status->open->prepare), и только свежий prepared в этом же вызове
      (не из сохранённого результата prepare) допускает один vzdump;
      slot-busy/отказы подготовки/старый snapshot.json/неизвестность бэкап не
      запускают; перед vzdump атомарно сохраняется одноразовое намерение с
      точной попыткой и notes pre-<12 hex сборки>-<attempt>;
    * notes, volid, started (>= issued_unix), точный sha256 файла snapshot.json
      и неизменность его байтов проверяются; PBS content сверяет архив, storage,
      CT, notes, ctime/start, verification и возраст, отвергая конфликты,
      будущее/просроченное время и чужие тома;
    * outcome=verified, snapshot=VOLID, attempt_id=UUID, snapshot_sha256=hex
      (код 0): независимая проверка PBS пройдена, record_pbs_receipt принят,
      точный pinned.pin сверен и durable сохранён в состоянии до вывода;
    * outcome=pending, snapshot=VOLID, attempt_id, snapshot_sha256 (код 3):
      архив уже снят и записан, проверка PBS ещё не завершена; повторный
      snapshot продолжает только проверку этого архива, никогда не второй
      vzdump; иной исход подготовки выводится как у prepare, без бэкапа;
    * определённый отказ PBS/слотов/записи — outcome=refused, code=Код (код 1);
      обрыв/неизвестность операции/записи — outcome=uncertain, code=Код (код 4).
  verify — только повторная проверка уже закреплённого снимка:
    * требует состояние snapshot_pinned с тем же точным входом, неизменные
      байты snapshot.json и точный сохранённый pin; заново проверяет время,
      фактический PBS content и возраст, status активной операции (точные
      binding, phase=pbs_verified, attempt), затем fresh verify_pbs_continuity
      с точным expected_pin и сверяет verified(binding, attempt_id);
    * outcome=verified с теми же полями (код 0) — только разрешение на
      повторное использование в рамках той же проверки, не dispatch-решение;
      статус/сохранённый успех сами по себе не разрешают использование;
    * иначе outcome=refused/uncertain или локальная ошибка; состояние и
      snapshot.json не меняются, повторной подготовки/бэкапа нет.
  Локальные ошибки входа/состояния/замка: `error: КОД` на stderr, код 2, без
  изменений на хабе и без stdout. Занятый замок — state_busy.

Состояние лежит в DIR/maintenance-prepare.json (0600, обычный файл, владелец
euid, без ссылок), замок — DIR/.maintenance-prepare.lock (0600, неблокирующий
flock на всю команду), временный файл — DIR/.maintenance-prepare.tmp; запись
атомарна (fsync файла, rename, fsync каталога), прежняя запись сохраняется при
сбое. Терминальную запись нельзя очистить или заменить новым раундом в том же
каталоге: следующий раунд требует нового каталога сеанса. Статус хаба никогда
не усыновляет чужую операцию.

Перед продолжением сохранённых opened/prepare_waiting и перед явным abort
helper делает отдельный read-only status и требует точного совпадения
сохранённой привязки, а для известной фазы/попытки — и их точного значения;
чужой, пропавший, сменившийся или intent-статус отвергается до мутации, а
статус никогда не сохраняется и не доказывает тишину. Для потерянного prepare
(этапы preparing/prepare_uncertain с неизвестной попыткой) явный abort
разрешён при той же точной привязке и pre-intent фазе (bound, pbs_pending,
pbs_verified); неизвестный attempt_id из статуса не усыновляется, а сам
неопределённый prepare не повторяется. Журнал этапов сжимает только
повторяющиеся циклы ожидания (preparing/prepare_waiting) и выпуска
(releasing/aborted_blocked), сохраняя смысловые этапы и прерванное последнее
состояние; digest области проверяется по ролям, machine_id и поколениям
допуска, а вложенная привязка попытки сверяется целиком. Ответ ограничен теми
же 256 КиБ (плюс точный финальный перевод строки), локальное состояние и
временные файлы открываются неблокирующе без перехода по ссылкам.

Ручная сверка (manual reconciliation): этапы opening/preparing/aborting/releasing,
capture_intent/capture_uncertain, pinning/pin_uncertain и uncertain-записи
(open_uncertain, prepare_uncertain, abort_uncertain, release_uncertain),
оставшиеся после обрыва или негодного ответа, helper не повторяет и не
отменяет сам; второй vzdump и второй record_pbs_receipt после неизвестности не
запускаются. Свежий prepared сохраняется до вывода, поэтому обрыв после записи
до получения stdout тоже не повторяется. Оператор обязан внешне сверить
состояние хаба и внешнюю запись операции (без доверия одному status), сохранить
исходный файл сеанса и snapshot.json как свидетельство и только после
подтверждённой сверки использовать новый каталог сеанса. Удалять или править
запись сеанса и snapshot.json вручную нельзя. После передачи только явная
команда reconcile (updated или proven rolled_back) снимает удержание; старые
abort/release остаются до-намеренными.

Контракт следующего шага: prepare по-прежнему только готовит одну попытку и
никогда не запускает по ней бэкап на следующем вызове. snapshot — отдельная
внутренняя точка входа для installer.sh window: она сама проводит свежую
подготовку и ровно один PBS-снимок, а при pending продолжает проверку того же
архива. snapshot-prepare и snapshot-capture разделяют закрытие допуска и
ожидание тишины от самого vzdump, чтобы установщик мог проверить локальный
процесс ровно перед снимком. verify — отдельная точка входа для повторного
использования: только она после всех локальных, PBS- и свежих hub-проверок
печатает verified; это не dispatch_handoff. dispatch_handoff — одноразовая
передача после точной проверки; обновление установщика, восстановление и
rollout helper не выполняет.
  reconcile — явная сверка после передачи с точной operation, исходным expected_pin
    и исходом updated|rolled_back; перед RPC проверяет неизменный snapshot.json,
    pin и status с точной привязкой/терминальной историей, сохраняет точный запрос
    и не допускает успех из waiting/отказа/неизвестности; успех требует
    released=yes и совпадающего last_reconciled в свежем status, затем сохраняется
    как reconciled_updated|reconciled_rolled_back. Точный повтор продолжает только
    сверку и не повторяет prepare, снимок, receipt, open или dispatch.
  check-reconciled — только чтение локального состояния: успех лишь для
    подтверждённого reconciled_updated; откат и незавершённая сверка отвергаются.
"""
import argparse
import errno
import fcntl
import hashlib
import json
import math
import os
import re
import selectors
import signal
import stat
import subprocess
import sys
import time
import uuid

PROTOCOL_VERSION = 1
MAX_REQUEST_BYTES = 128 * 1024
MAX_RESPONSE_BYTES = 256 * 1024
MAX_STATE_BYTES = 64 * 1024
RPC_DEADLINE_SECONDS = 170.0

STATE_FILE = "maintenance-prepare.json"
LOCK_FILE = ".maintenance-prepare.lock"
TEMP_FILE = ".maintenance-prepare.tmp"
SNAPSHOT_FILE = "snapshot.json"
SNAPSHOT_TEMP = ".snapshot.json.tmp"
MAX_SNAPSHOT_BYTES = 16 * 1024
PROBE_MAX_BYTES = 2 * 1024 * 1024
SLOT_MAX_BYTES = 256 * 1024
VZDUMP_MAX_BYTES = 2 * 1024 * 1024
PROBE_DEADLINE_SECONDS = 30.0
VZDUMP_DEADLINE_SECONDS = 1800.0

I64_MAX = 9_223_372_036_854_775_807
MAX_UNIX = 9_999_999_999
NIL_UUID = "00000000-0000-0000-0000-000000000000"
UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
HOST_RE = re.compile(r"[A-Za-z0-9._@:%\[\]-]+")
NODE_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")
STORAGE_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")
CTID_RE = re.compile(r"[1-9][0-9]{0,8}")
PBS_TIME_RE = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?Z")
HEX = set("0123456789abcdef")

BLOCKERS = {
    "coordinator_pending_start_parked",
    "coordinator_pending_starts",
    "coordinator_unresolved_attempts",
    "coordinator_missing_session",
    "coordinator_missing_capability",
    "coordinator_missing_announcement",
    "coordinator_request_failed",
    "coordinator_worker_reply_rejected",
    "coordinator_worker_not_quiet",
    "coordinator_generation_mismatch",
    "coordinator_journal_not_committed",
    "coordinator_journal_stopped",
    "coordinator_journal_invalid",
    "coordinator_journal_not_current",
    "coordinator_evidence_changed",
    "coordinator_scope_changed",
    "coordinator_fence_not_held",
    "coordinator_handoff_unknown",
    "coordinator_handoff_not_unknown",
    "coordinator_not_aborted",
    "coordinator_no_active_fence",
    "coordinator_quiet_not_ready",
    "coordinator_worker_version_mismatch",
}

UNCERTAIN_CODES = {
    "transport_command_timeout",
    "transport_io",
    "transport_task_failed",
    "coordinator_handoff_post_commit_invalidated",
    "coordinator_invalid_state",
    "coordinator_store_contradiction",
    "coordinator_store_corrupt",
    "coordinator_store_io",
    "coordinator_store_task_failed",
    "maintenance_database",
    "maintenance_startup_layout_invalid",
    "maintenance_startup_store_unsafe",
    "maintenance_startup_store_io",
    "maintenance_startup_record_busy",
    "maintenance_startup_record_corrupt",
    "maintenance_startup_record_missing",
    "maintenance_startup_record_orphan",
    "maintenance_startup_db_error",
    "maintenance_startup_installation_mismatch",
    "maintenance_startup_restore_generation_mismatch",
    "maintenance_startup_installation_owner_mismatch",
    "maintenance_startup_held_fence_conflict",
    "maintenance_startup_owner_mismatch",
    "maintenance_startup_round_mismatch",
    "maintenance_startup_record_superseded",
    "maintenance_startup_membership_mismatch",
    "maintenance_startup_scope_mismatch",
    "maintenance_startup_history_mismatch",
    "maintenance_startup_state_mismatch",
    "maintenance_startup_intent_held_none",
}

REFUSED_CODES = {
    "protocol_unsupported_version",
    "protocol_unknown_command",
    "protocol_unexpected_field",
    "protocol_invalid_request",
    "transport_unsupported_deployment",
    "transport_layout_invalid",
    "transport_store_unsafe",
    "transport_dir_unsafe",
    "transport_lock_unsafe",
    "transport_socket_unsafe",
    "transport_busy",
    "transport_unavailable",
    "transport_peer_rejected",
    "transport_protocol_invalid",
    "transport_protocol_too_large",
    "transport_shutting_down",
    "coordinator_invalid_input",
    "coordinator_unsupported_deployment",
    "coordinator_identity_mismatch",
    "coordinator_restore_generation_mismatch",
    "coordinator_target_mismatch",
    "coordinator_binding_mismatch",
    "coordinator_round_not_newer",
    "coordinator_release_not_matched",
    "coordinator_no_active_operation",
    "coordinator_already_verified",
    "coordinator_handoff_intent_recorded",
    "coordinator_pending_attempt",
    "coordinator_not_owner",
    "coordinator_store_missing",
    "coordinator_store_busy",
    "coordinator_store_unsafe",
    "coordinator_quiet_blocked",
    "coordinator_handoff_stale_proof",
    "coordinator_handoff_blocked",
    "coordinator_handoff_already_consumed",
    "coordinator_receipt_rejected",
    "coordinator_reconcile_not_allowed",
    "coordinator_reconcile_conflict",
    "coordinator_outcome_mismatch",
    "maintenance_invalid_request",
    "maintenance_installation_mismatch",
    "maintenance_coordinator_conflict",
    "maintenance_stale_round",
    "maintenance_not_owner",
    "maintenance_scope_mismatch",
    "maintenance_generation_changed",
    "maintenance_membership_changed",
    "maintenance_active_hold",
    "maintenance_handoff_unknown",
    "maintenance_not_reconcilable",
    "maintenance_reconcile_conflict",
    "maintenance_already_reconciled",
    "maintenance_unresolved_work",
    "maintenance_carrier_not_carrier",
    "maintenance_carrier_not_found",
    "maintenance_not_found",
    "maintenance_not_withdrawable",
    "maintenance_withdrawal_conflict",
}

PHASES = {"bound", "pbs_pending", "pbs_verified", "handoff_intent"}
STAGES = {
    "opening",
    "open_refused",
    "open_uncertain",
    "opened",
    "preparing",
    "prepare_waiting",
    "prepared",
    "snapshot_prepared",
    "pending",
    "prepare_refused",
    "prepare_uncertain",
    "aborting",
    "aborted_released",
    "aborted_blocked",
    "abort_refused",
    "abort_uncertain",
    "releasing",
    "released",
    "release_refused",
    "release_uncertain",
    "capture_intent",
    "capture_uncertain",
    "snapshot_captured",
    "snapshot_failed",
    "pinning",
    "pin_refused",
    "pin_uncertain",
    "snapshot_pinned",
    "dispatch_intent",
    "handoff_dispatched",
    "reconcile_intent",
    "reconcile_waiting",
    "reconcile_refused",
    "reconcile_uncertain",
    "reconciled_updated",
    "reconciled_rolled_back",
}
TRANSITIONS = {
    "opening": {"opened", "open_refused", "open_uncertain"},
    "opened": {"preparing", "aborting"},
    "preparing": {"prepare_waiting", "prepared", "snapshot_prepared", "pending",
                  "prepare_refused", "prepare_uncertain", "aborting"},
    "prepare_waiting": {"preparing", "aborting"},
    "prepared": {"aborting", "capture_intent"},
    "snapshot_prepared": {"aborting", "capture_intent"},
    "pending": {"aborting"},
    "prepare_uncertain": {"aborting"},
    "aborting": {"aborted_released", "aborted_blocked", "abort_refused", "abort_uncertain"},
    "aborted_blocked": {"releasing"},
    "releasing": {"released", "aborted_blocked", "release_refused", "release_uncertain"},
    "capture_intent": {"snapshot_captured", "capture_uncertain"},
    "snapshot_captured": {"pinning", "snapshot_failed", "aborting"},
    "snapshot_failed": {"aborting"},
    "pinning": {"snapshot_pinned", "pin_refused", "pin_uncertain"},
    "pin_refused": {"aborting"},
    "pin_uncertain": {"aborting"},
    "snapshot_pinned": {"aborting", "dispatch_intent"},
    "dispatch_intent": {"handoff_dispatched"},
    "handoff_dispatched": {"reconcile_intent"},
    "reconcile_intent": {
        "reconcile_waiting", "reconcile_refused", "reconcile_uncertain",
        "reconciled_updated", "reconciled_rolled_back",
    },
    "reconcile_waiting": {"reconcile_intent"},
    "reconcile_refused": {"reconcile_intent"},
    "reconcile_uncertain": {"reconcile_intent"},
    "reconciled_updated": set(),
    "reconciled_rolled_back": set(),
}
REFUSAL_STAGES = {
    "open_refused", "prepare_refused", "abort_refused", "release_refused",
    "pin_refused", "reconcile_refused",
}
HANDOFF_AMBIGUOUS_REFUSALS = {
    "coordinator_handoff_intent_recorded",
    "coordinator_handoff_already_consumed",
    "maintenance_handoff_unknown",
}

STATE_KEYS = {
    "format", "installation_id", "restore_generation", "carrier_id", "target",
    "operation", "stage", "phase", "binding", "attempt_id", "attempt",
    "waiting_blockers", "abort", "release", "refusal_code", "history", "snapshot",
    "pbs", "reconcile",
}
RECONCILE_KEYS = {"outcome", "rollback", "released", "blockers"}
ROLLBACK_EVIDENCE_KEYS = {
    "record_id", "record_target", "record_previous", "record_result",
    "record_phase", "database_oid",
}
RECONCILED_KEYS = {"outcome", "binding", "attempt_id", "issued_unix", "receipt"}
SNAPSHOT_KEYS = {"intent", "archive", "receipt", "pin"}
SNAPSHOT_INTENT_KEYS = {"attempt_id", "issued_unix", "notes", "started_unix"}
SNAPSHOT_ARCHIVE_KEYS = {"volid", "notes", "started_unix", "snapshot_record_sha256"}
RECEIPT_KEYS = {"attempt_id", "snapshot_record_sha256", "identity"}
IDENTITY_KEYS = {"volid", "notes", "started_unix", "verified_unix"}
PIN_KEYS = {"binding", "attempt_id", "issued_unix", "receipt"}
PBS_BINDING_KEYS = {"proxmox_ssh", "node", "ct_id", "storage", "max_age_hours"}
OPERATION_KEYS = {"operation_id", "round", "coordinator_id", "coordinator_generation"}
TARGET_KEYS = {"version", "build_identity"}
BINDING_KEYS = {
    "installation_id", "operation_id", "round", "coordinator_id",
    "coordinator_generation", "carrier_id", "restore_generation", "members",
    "scope_digest", "target",
}
MEMBER_KEYS = {"machine_id", "role", "admission_generation"}
ATTEMPT_KEYS = {"attempt_id", "binding", "issued_unix"}
RESULT_KEYS = {"released", "blockers"}


class LocalFailure(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class ResponseFailure(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class HubRefused(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class HubUncertain(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class ProbeFailure(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class SnapshotRefusal(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


def p_uuid(value):
    if type(value) is not str or UUID_RE.fullmatch(value) is None or value == NIL_UUID:
        raise ValueError("uuid")
    return value


def p_int(value, low, high):
    if type(value) is not int or value < low or value > high:
        raise ValueError("int")
    return value


def p_bool(value):
    if type(value) is not bool:
        raise ValueError("bool")
    return value


def valid_version(text):
    if type(text) is not str:
        return False
    parts = text.split(".")
    if len(parts) != 3:
        return False
    for part in parts:
        if not part or len(part) > 6 or not part.isascii() or not part.isdigit():
            return False
        if len(part) > 1 and part[0] == "0":
            return False
    return True


def valid_hex(text, chars):
    return type(text) is str and len(text) == chars and all(ch in HEX for ch in text)


def p_target(value):
    if type(value) is not dict or set(value.keys()) != TARGET_KEYS:
        raise ValueError("target")
    version = value["version"]
    build = value["build_identity"]
    if not valid_version(version) or not valid_hex(build, 40):
        raise ValueError("target")
    return {"version": version, "build_identity": build}


def p_operation_request(value):
    if type(value) is not dict:
        raise ValueError("operation")
    expected = {
        "installation_id", "restore_generation", "operation_id", "round",
        "coordinator_id", "coordinator_generation", "carrier_id", "target",
    }
    if set(value.keys()) != expected:
        raise ValueError("operation")
    return {
        "installation_id": p_uuid(value["installation_id"]),
        "restore_generation": p_uuid(value["restore_generation"]),
        "operation_id": p_uuid(value["operation_id"]),
        "round": p_int(value["round"], 1, I64_MAX),
        "coordinator_id": p_uuid(value["coordinator_id"]),
        "coordinator_generation": p_uuid(value["coordinator_generation"]),
        "carrier_id": p_uuid(value["carrier_id"]),
        "target": p_target(value["target"]),
    }


def p_binding(value):
    if type(value) is not dict or set(value.keys()) != BINDING_KEYS:
        raise ValueError("binding")
    installation = p_uuid(value["installation_id"])
    operation_id = p_uuid(value["operation_id"])
    round_no = p_int(value["round"], 1, I64_MAX)
    coordinator = p_uuid(value["coordinator_id"])
    coordinator_generation = p_uuid(value["coordinator_generation"])
    carrier_id = p_uuid(value["carrier_id"])
    restore = p_uuid(value["restore_generation"])
    target = p_target(value["target"])
    scope = value["scope_digest"]
    if not valid_hex(scope, 64):
        raise ValueError("scope")
    members = value["members"]
    if type(members) is not list or not members:
        raise ValueError("members")
    parsed_members = []
    previous = None
    carrier_count = 0
    for member in members:
        if type(member) is not dict or set(member.keys()) != MEMBER_KEYS:
            raise ValueError("member")
        machine = p_uuid(member["machine_id"])
        role = member["role"]
        if type(role) is not str or role not in ("carrier", "runner"):
            raise ValueError("role")
        generation = p_int(member["admission_generation"], 0, I64_MAX)
        if previous is not None and machine <= previous:
            raise ValueError("order")
        previous = machine
        if role == "carrier":
            carrier_count += 1
            if machine != carrier_id:
                raise ValueError("carrier")
        parsed_members.append({
            "machine_id": machine,
            "role": role,
            "admission_generation": generation,
        })
    if carrier_count != 1:
        raise ValueError("carrier")
    if scope != scope_digest_hex(parsed_members):
        raise ValueError("scope digest")
    return {
        "installation_id": installation,
        "operation_id": operation_id,
        "round": round_no,
        "coordinator_id": coordinator,
        "coordinator_generation": coordinator_generation,
        "carrier_id": carrier_id,
        "restore_generation": restore,
        "members": parsed_members,
        "scope_digest": scope,
        "target": target,
    }


def scope_digest_hex(members):
    ordered = sorted(
        members,
        key=lambda member: (uuid.UUID(member["machine_id"]).bytes, member["role"]),
    )
    hasher = hashlib.sha256()
    hasher.update(b"canterlot-maintenance-scope-v1\n")
    for member in ordered:
        hasher.update(member["role"].encode("ascii"))
        hasher.update(b"\x00")
        hasher.update(uuid.UUID(member["machine_id"]).bytes)
        hasher.update(member["admission_generation"].to_bytes(8, "big", signed=True))
        hasher.update(b"\x00")
    return hasher.hexdigest()


def binding_matches_operation(binding, operation):
    return (
        binding["installation_id"] == operation["installation_id"]
        and binding["restore_generation"] == operation["restore_generation"]
        and binding["operation_id"] == operation["operation_id"]
        and binding["round"] == operation["round"]
        and binding["coordinator_id"] == operation["coordinator_id"]
        and binding["coordinator_generation"] == operation["coordinator_generation"]
        and binding["carrier_id"] == operation["carrier_id"]
        and binding["target"] == operation["target"]
    )


def p_phase(value):
    if type(value) is not str or value not in PHASES:
        raise ValueError("phase")
    return value


def p_blockers(value, nonempty=False):
    if type(value) is not list or len(value) > 32:
        raise ValueError("blockers")
    if nonempty and not value:
        raise ValueError("blockers")
    result = []
    for item in value:
        if type(item) is not str or item not in BLOCKERS:
            raise ValueError("blocker")
        result.append(item)
    return result


def p_attempt(value):
    if type(value) is not dict or set(value.keys()) != ATTEMPT_KEYS:
        raise ValueError("attempt")
    return {
        "attempt_id": p_uuid(value["attempt_id"]),
        "binding": p_binding(value["binding"]),
        "issued_unix": p_int(value["issued_unix"], 1, MAX_UNIX),
    }


def p_result(value):
    if type(value) is not dict or set(value.keys()) != RESULT_KEYS:
        raise ValueError("result")
    released = p_bool(value["released"])
    blockers = p_blockers(value["blockers"])
    if released != (len(blockers) == 0):
        raise ValueError("result")
    return {"released": released, "blockers": blockers}


def p_reconciled_payload(value, expected_outcome):
    if type(value) is not dict or set(value.keys()) != {"outcome", "released", "blockers"}:
        raise ValueError("reconciled")
    outcome = value["outcome"]
    if type(outcome) is not str or outcome not in ("updated", "rolled_back"):
        raise ValueError("reconciled outcome")
    if outcome != expected_outcome:
        raise ResponseFailure("response_mismatch")
    released = p_bool(value["released"])
    blockers = p_blockers(value["blockers"])
    if released != (len(blockers) == 0):
        raise ValueError("reconciled release")
    return {"outcome": outcome, "released": released, "blockers": blockers}


def p_rollback_evidence(value):
    if type(value) is not dict or set(value.keys()) != ROLLBACK_EVIDENCE_KEYS:
        raise ValueError("rollback")
    record_id = p_uuid(value["record_id"])
    target = value["record_target"]
    previous = value["record_previous"]
    if not valid_version(target) or not valid_version(previous) or target == previous:
        raise ValueError("rollback version")
    if value["record_result"] != "RolledBack" or value["record_phase"] != "done":
        raise ValueError("rollback terminal")
    oid = p_int(value["database_oid"], 1, 4294967295)
    return {
        "record_id": record_id,
        "record_target": target,
        "record_previous": previous,
        "record_result": "RolledBack",
        "record_phase": "done",
        "database_oid": oid,
    }


def check_rollback_for_binding(rollback, binding):
    if rollback is None:
        return
    if rollback["record_target"] != binding["target"]["version"]:
        raise ValueError("rollback target")
    if rollback["record_previous"] == rollback["record_target"]:
        raise ValueError("rollback previous")


def p_reconcile_state(value):
    if type(value) is not dict or set(value) - {"evidence_sha256"} != RECONCILE_KEYS:
        raise ValueError("reconcile")
    outcome = value["outcome"]
    if type(outcome) is not str or outcome not in ("updated", "rolled_back"):
        raise ValueError("reconcile outcome")
    rollback_value = value["rollback"]
    rollback = None if rollback_value is None else p_rollback_evidence(rollback_value)
    if outcome == "updated" and rollback is not None:
        raise ValueError("reconcile rollback")
    if outcome == "rolled_back" and rollback is None:
        raise ValueError("reconcile rollback")
    released_value = value["released"]
    if released_value is None:
        released = None
    else:
        released = p_bool(released_value)
    blockers = p_blockers(value["blockers"])
    if released is True and blockers:
        raise ValueError("reconcile release")
    if released is False and not blockers:
        raise ValueError("reconcile release")
    if released is None and blockers:
        raise ValueError("reconcile release")
    extra = {}
    if "evidence_sha256" in value:
        if rollback is None or not valid_hex(value["evidence_sha256"], 64):
            raise ValueError("rollback evidence digest")
        extra["evidence_sha256"] = value["evidence_sha256"]
    return {
        **extra,
        "outcome": outcome,
        "rollback": rollback,
        "released": released,
        "blockers": blockers,
    }


def p_reconciled_record(value):
    if type(value) is not dict:
        raise ValueError("reconciled")
    allowed = RECONCILED_KEYS | {"rollback"}
    if not set(value.keys()) <= allowed or not RECONCILED_KEYS <= set(value.keys()):
        raise ValueError("reconciled")
    outcome = value["outcome"]
    if type(outcome) is not str or outcome not in ("updated", "rolled_back"):
        raise ValueError("reconciled outcome")
    binding = p_binding(value["binding"])
    attempt_id = p_uuid(value["attempt_id"])
    issued = p_int(value["issued_unix"], 1, MAX_UNIX)
    receipt = p_receipt(value["receipt"])
    check_receipt_for_attempt(receipt, binding, attempt_id, issued)
    rollback_value = value.get("rollback")
    rollback = None if rollback_value is None else p_rollback_evidence(rollback_value)
    if outcome == "updated" and rollback is not None:
        raise ValueError("reconciled rollback")
    if outcome == "rolled_back":
        if rollback is None:
            raise ValueError("reconciled rollback")
        check_rollback_for_binding(rollback, binding)
    return {
        "outcome": outcome,
        "binding": binding,
        "attempt_id": attempt_id,
        "issued_unix": issued,
        "receipt": receipt,
        "rollback": rollback,
    }


def p_volid(value):
    if (
        type(value) is not str
        or not value
        or len(value) > 512
        or any(not (ch.isascii() and (ch.isalnum() or ch in "/:._-")) for ch in value)
    ):
        raise ValueError("volid")
    return value


def p_notes(value):
    if (
        type(value) is not str
        or not value
        or len(value) > 256
        or any(not (ch.isascii() and (ch.isalnum() or ch in "-_.:+")) for ch in value)
    ):
        raise ValueError("notes")
    return value


def p_receipt(value):
    if type(value) is not dict or set(value.keys()) != RECEIPT_KEYS:
        raise ValueError("receipt")
    attempt_id = p_uuid(value["attempt_id"])
    digest = value["snapshot_record_sha256"]
    if not valid_hex(digest, 64):
        raise ValueError("receipt digest")
    ident_value = value["identity"]
    if type(ident_value) is not dict or set(ident_value.keys()) != IDENTITY_KEYS:
        raise ValueError("identity")
    volid = p_volid(ident_value["volid"])
    notes = p_notes(ident_value["notes"])
    started = p_int(ident_value["started_unix"], 1, MAX_UNIX)
    verified = p_int(ident_value["verified_unix"], started, MAX_UNIX)
    return {
        "attempt_id": attempt_id,
        "snapshot_record_sha256": digest,
        "identity": {
            "volid": volid,
            "notes": notes,
            "started_unix": started,
            "verified_unix": verified,
        },
    }


def p_pin(value):
    if type(value) is not dict or set(value.keys()) != PIN_KEYS:
        raise ValueError("pin")
    binding = p_binding(value["binding"])
    attempt_id = p_uuid(value["attempt_id"])
    issued = p_int(value["issued_unix"], 1, MAX_UNIX)
    receipt = p_receipt(value["receipt"])
    check_receipt_for_attempt(receipt, binding, attempt_id, issued)
    return {
        "binding": binding,
        "attempt_id": attempt_id,
        "issued_unix": issued,
        "receipt": receipt,
    }


def expected_snapshot_notes(target, attempt_id):
    return "pre-" + target["build_identity"][:12] + "-" + attempt_id


def check_receipt_for_attempt(receipt, binding, attempt_id, issued_unix):
    if receipt["attempt_id"] != attempt_id:
        raise ValueError("receipt attempt")
    if receipt["identity"]["notes"] != expected_snapshot_notes(binding["target"], attempt_id):
        raise ValueError("receipt notes")
    if receipt["identity"]["started_unix"] < issued_unix:
        raise ValueError("receipt started")


def p_snapshot_intent(value):
    if type(value) is not dict or set(value.keys()) != SNAPSHOT_INTENT_KEYS:
        raise ValueError("intent")
    attempt_id = p_uuid(value["attempt_id"])
    issued = p_int(value["issued_unix"], 1, MAX_UNIX)
    notes = p_notes(value["notes"])
    started = p_int(value["started_unix"], issued, MAX_UNIX)
    return {
        "attempt_id": attempt_id,
        "issued_unix": issued,
        "notes": notes,
        "started_unix": started,
    }


def p_snapshot_archive(value):
    if type(value) is not dict or set(value.keys()) != SNAPSHOT_ARCHIVE_KEYS:
        raise ValueError("archive")
    volid = p_volid(value["volid"])
    notes = p_notes(value["notes"])
    started = p_int(value["started_unix"], 1, MAX_UNIX)
    digest = value["snapshot_record_sha256"]
    if not valid_hex(digest, 64):
        raise ValueError("archive digest")
    return {
        "volid": volid,
        "notes": notes,
        "started_unix": started,
        "snapshot_record_sha256": digest,
    }


def p_snapshot(value):
    if type(value) is not dict or set(value.keys()) != SNAPSHOT_KEYS:
        raise ValueError("snapshot")
    intent_value = value["intent"]
    archive_value = value["archive"]
    receipt_value = value["receipt"]
    pin_value = value["pin"]
    return {
        "intent": None if intent_value is None else p_snapshot_intent(intent_value),
        "archive": None if archive_value is None else p_snapshot_archive(archive_value),
        "receipt": None if receipt_value is None else p_receipt(receipt_value),
        "pin": None if pin_value is None else p_pin(pin_value),
    }


def p_status_payload(value):
    if type(value) is not dict:
        raise ValueError("status")
    expected = {"installation_id", "restore_generation", "maximum_round", "active", "last_aborted"}
    optional = {"last_reconciled"}
    if not expected <= set(value.keys()) or not set(value.keys()) <= expected | optional:
        raise ValueError("status")
    installation = p_uuid(value["installation_id"])
    restore = p_uuid(value["restore_generation"])
    maximum = p_int(value["maximum_round"], 0, I64_MAX)
    active_value = value["active"]
    active = None
    if active_value is not None:
        if type(active_value) is not dict or set(active_value.keys()) != {"binding", "phase", "attempt_id"}:
            raise ValueError("active")
        binding = p_binding(active_value["binding"])
        phase = p_phase(active_value["phase"])
        attempt_id = active_value["attempt_id"]
        if attempt_id is not None:
            attempt_id = p_uuid(attempt_id)
        if binding["installation_id"] != installation or binding["restore_generation"] != restore:
            raise ValueError("active identity")
        if binding["round"] != maximum:
            raise ValueError("active round")
        if phase == "bound":
            if attempt_id is not None:
                raise ValueError("active attempt")
        elif attempt_id is None:
            raise ValueError("active attempt")
        active = {"binding": binding, "phase": phase, "attempt_id": attempt_id}
    last_value = value["last_aborted"]
    last = None
    if last_value is not None:
        last = p_binding(last_value)
        if last["installation_id"] != installation or last["restore_generation"] != restore:
            raise ValueError("last identity")
        if active is not None:
            if not last["round"] < active["binding"]["round"]:
                raise ValueError("last round")
        elif last["round"] > maximum:
            raise ValueError("last round")
    reconciled = None
    if "last_reconciled" in value:
        reconciled = p_reconciled_record(value["last_reconciled"])
        if (
            reconciled["binding"]["installation_id"] != installation
            or reconciled["binding"]["restore_generation"] != restore
        ):
            raise ValueError("reconciled identity")
        if active is not None:
            if not reconciled["binding"]["round"] < active["binding"]["round"]:
                raise ValueError("reconciled round")
        elif reconciled["binding"]["round"] > maximum:
            raise ValueError("reconciled round")
    history_rounds = []
    if last is not None:
        history_rounds.append(last["round"])
    if reconciled is not None:
        history_rounds.append(reconciled["binding"]["round"])
    history_max = max(history_rounds) if history_rounds else 0
    if active is None and not history_rounds and maximum != 0:
        raise ValueError("maximum")
    if active is None and history_rounds and maximum != history_max:
        raise ValueError("maximum")
    return {
        "installation_id": installation,
        "restore_generation": restore,
        "maximum_round": maximum,
        "active": active,
        "last_aborted": last,
        "last_reconciled": reconciled,
    }


def p_opened_payload(value, operation):
    if type(value) is not dict:
        raise ValueError("opened")
    if set(value.keys()) != {"binding", "phase", "attempt_id", "replayed"}:
        raise ValueError("opened")
    binding = p_binding(value["binding"])
    phase = p_phase(value["phase"])
    attempt_id = value["attempt_id"]
    if attempt_id is not None:
        attempt_id = p_uuid(attempt_id)
    replayed = p_bool(value["replayed"])
    if phase == "bound":
        if attempt_id is not None:
            raise ValueError("opened attempt")
    elif attempt_id is None:
        raise ValueError("opened attempt")
    if not binding_matches_operation(binding, operation):
        raise ResponseFailure("response_mismatch")
    return {"binding": binding, "phase": phase, "attempt_id": attempt_id, "replayed": replayed}


def p_prepared_payload(value, expected_binding):
    if type(value) is not dict or set(value.keys()) != {"attempt"}:
        raise ValueError("prepared")
    attempt = p_attempt(value["attempt"])
    if attempt["binding"] != expected_binding:
        raise ResponseFailure("response_mismatch")
    return attempt


def p_pending_payload(value):
    if type(value) is not dict or set(value.keys()) != {"attempt_id"}:
        raise ValueError("pending")
    return p_uuid(value["attempt_id"])


def p_waiting_payload(value):
    if type(value) is not dict or set(value.keys()) != {"blockers"}:
        raise ValueError("waiting")
    return p_blockers(value["blockers"], nonempty=True)


def p_aborted_payload(value, expected_binding):
    if type(value) is not dict or set(value.keys()) != {"binding", "released", "blockers"}:
        raise ValueError("aborted")
    binding = p_binding(value["binding"])
    if binding != expected_binding:
        raise ResponseFailure("response_mismatch")
    released = p_bool(value["released"])
    blockers = p_blockers(value["blockers"])
    if released != (len(blockers) == 0):
        raise ValueError("aborted")
    return {"released": released, "blockers": blockers}


def p_pinned_payload(value, expected_pin):
    if type(value) is not dict or set(value.keys()) != {"pin"}:
        raise ValueError("pinned")
    pin = p_pin(value["pin"])
    if pin != expected_pin:
        raise ResponseFailure("response_mismatch")
    return pin


def p_verified_payload(value, expected_pin):
    if type(value) is not dict or set(value.keys()) != {"binding", "attempt_id"}:
        raise ValueError("verified")
    binding = p_binding(value["binding"])
    attempt_id = p_uuid(value["attempt_id"])
    if binding != expected_pin["binding"] or attempt_id != expected_pin["attempt_id"]:
        raise ResponseFailure("response_mismatch")
    return {"binding": binding, "attempt_id": attempt_id}


def strict_json(text):
    def pairs(items):
        obj = {}
        for key, value in items:
            if key in obj:
                raise ValueError("duplicate")
            obj[key] = value
        return obj

    def constant(_value):
        raise ValueError("constant")

    try:
        return json.loads(text, object_pairs_hook=pairs, parse_constant=constant)
    except RecursionError:
        raise ValueError("recursion")


def parse_snapshot_record(raw):
    try:
        text = raw.decode("utf-8")
        value = strict_json(text)
    except (UnicodeDecodeError, ValueError):
        raise LocalFailure("snapshot_record_mismatch")
    if type(value) is not dict or set(value.keys()) != {"volid", "notes", "started"}:
        raise LocalFailure("snapshot_record_mismatch")
    try:
        volid = p_volid(value["volid"])
        notes = p_notes(value["notes"])
        started = p_int(value["started"], 1, MAX_UNIX)
    except ValueError:
        raise LocalFailure("snapshot_record_mismatch")
    return {"volid": volid, "notes": notes, "started": started}


def shq(value):
    return "'" + value.replace("'", "'\\''") + "'"


class Connection:
    def __init__(self, host, compose, config):
        self.host = host
        self.compose = compose
        self.config = config

    def remote_command(self):
        return (
            "docker compose -f " + shq(self.compose)
            + " exec -T hub /opt/canterlot/hub/current/bin/canterlot-hub maintenance-rpc"
            + " --config " + shq(self.config)
        )


def parse_connection(args):
    host = args.hub_ssh
    if type(host) is not str or not host or host.startswith("-") or HOST_RE.fullmatch(host) is None:
        raise LocalFailure("invalid_host")
    paths = []
    for value in (args.compose, args.config):
        if (
            type(value) is not str
            or not value.startswith("/")
            or len(value) > 4096
            or any(ord(ch) < 32 or ord(ch) == 127 for ch in value)
        ):
            raise LocalFailure("invalid_path")
        paths.append(value)
    return Connection(host, paths[0], paths[1])


def parse_identity(args):
    try:
        installation = p_uuid(args.installation_id)
    except ValueError:
        raise LocalFailure("invalid_installation_id")
    try:
        restore = p_uuid(args.restore_generation)
    except ValueError:
        raise LocalFailure("invalid_restore_generation")
    return installation, restore


def parse_prepare_inputs(args):
    installation, restore = parse_identity(args)
    try:
        carrier = p_uuid(args.carrier_id)
    except ValueError:
        raise LocalFailure("invalid_carrier_id")
    version = args.version
    build = args.build_identity
    if not valid_version(version):
        raise LocalFailure("invalid_version")
    if not valid_hex(build, 40):
        raise LocalFailure("invalid_build_identity")
    return {
        "installation_id": installation,
        "restore_generation": restore,
        "carrier_id": carrier,
        "target": {"version": version, "build_identity": build},
    }


def _kill_process_group(proc):
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
        except OSError:
            pass
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass


def run_ssh(conn, payload):
    argv = [
        "ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=30",
        conn.host, conn.remote_command(),
    ]
    try:
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            close_fds=True,
            start_new_session=True,
            shell=False,
        )
    except OSError:
        return {"spawn_error": True}

    deadline = time.monotonic() + RPC_DEADLINE_SECONDS
    selector = selectors.DefaultSelector()
    stdout_data = bytearray()
    stdout_fd = proc.stdout.fileno()
    stderr_fd = proc.stderr.fileno()
    stdin_fd = proc.stdin.fileno()
    for fd in (stdin_fd, stdout_fd, stderr_fd):
        os.set_blocking(fd, False)
    selector.register(stdin_fd, selectors.EVENT_WRITE, "stdin")
    selector.register(stdout_fd, selectors.EVENT_READ, "stdout")
    selector.register(stderr_fd, selectors.EVENT_READ, "stderr")
    sent = 0
    stdin_open = True
    stdout_open = True
    stderr_open = True
    stdin_complete = False
    stdin_failed = False
    read_error = False
    timed_out = False
    too_large = False

    def close_stdin():
        nonlocal stdin_open
        if stdin_open:
            try:
                selector.unregister(stdin_fd)
            except Exception:
                pass
            try:
                proc.stdin.close()
            except OSError:
                pass
            stdin_open = False

    try:
        while True:
            if not (stdin_open or stdout_open or stderr_open):
                break
            now = time.monotonic()
            if now >= deadline:
                timed_out = True
                break
            events = selector.select(max(0.0, deadline - now))
            if not events:
                if time.monotonic() >= deadline:
                    timed_out = True
                    break
                continue
            for key, _mask in events:
                tag = key.data
                fd = key.fd
                if tag == "stdin":
                    try:
                        written = os.write(fd, payload[sent:sent + 4096])
                    except BlockingIOError:
                        continue
                    except OSError:
                        if sent < len(payload):
                            stdin_failed = True
                        close_stdin()
                        continue
                    if written <= 0:
                        if sent < len(payload):
                            stdin_failed = True
                        close_stdin()
                        continue
                    sent += written
                    if sent >= len(payload):
                        if sent == len(payload):
                            stdin_complete = True
                        close_stdin()
                elif tag == "stdout":
                    try:
                        chunk = os.read(fd, 4096)
                    except BlockingIOError:
                        continue
                    except OSError:
                        read_error = True
                        break
                    if not chunk:
                        try:
                            selector.unregister(fd)
                        except Exception:
                            pass
                        stdout_open = False
                        continue
                    stdout_data.extend(chunk)
                    if len(stdout_data) > MAX_RESPONSE_BYTES + 1:
                        too_large = True
                        break
                else:
                    try:
                        chunk = os.read(fd, 4096)
                    except BlockingIOError:
                        continue
                    except OSError:
                        read_error = True
                        break
                    if not chunk:
                        try:
                            selector.unregister(fd)
                        except Exception:
                            pass
                        stderr_open = False
            if read_error or too_large:
                break
        if read_error:
            _kill_process_group(proc)
            return {"read_error": True}
        if timed_out or too_large:
            _kill_process_group(proc)
            return {"timed_out": timed_out, "too_large": too_large}
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            _kill_process_group(proc)
            return {"timed_out": True}
        try:
            returncode = proc.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            _kill_process_group(proc)
            return {"timed_out": True}
        if stdin_failed or not stdin_complete:
            return {"returncode": returncode, "stdin_incomplete": True}
        return {"returncode": returncode, "stdout": bytes(stdout_data)}
    finally:
        try:
            selector.close()
        except Exception:
            pass
        for handle in (proc.stdin, proc.stdout, proc.stderr):
            try:
                handle.close()
            except Exception:
                pass
        if proc.poll() is None:
            _kill_process_group(proc)


def now_unix():
    return int(time.time())


def run_ssh_probe(host, remote, max_bytes, deadline_seconds):
    argv = [
        "ssh", "-n", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
        host, remote,
    ]
    try:
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            close_fds=True,
            start_new_session=True,
            shell=False,
        )
    except OSError:
        return {"spawn_error": True}
    deadline = time.monotonic() + deadline_seconds
    selector = selectors.DefaultSelector()
    stdout_data = bytearray()
    stdout_fd = proc.stdout.fileno()
    stderr_fd = proc.stderr.fileno()
    for fd in (stdout_fd, stderr_fd):
        os.set_blocking(fd, False)
    selector.register(stdout_fd, selectors.EVENT_READ, "stdout")
    selector.register(stderr_fd, selectors.EVENT_READ, "stderr")
    stdout_open = True
    stderr_open = True
    timed_out = False
    too_large = False
    read_error = False
    try:
        while stdout_open or stderr_open:
            now = time.monotonic()
            if now >= deadline:
                timed_out = True
                break
            events = selector.select(max(0.0, deadline - now))
            if not events:
                if time.monotonic() >= deadline:
                    timed_out = True
                    break
                continue
            for key, _mask in events:
                fd = key.fd
                tag = key.data
                try:
                    chunk = os.read(fd, 4096)
                except BlockingIOError:
                    continue
                except OSError:
                    read_error = True
                    break
                if not chunk:
                    try:
                        selector.unregister(fd)
                    except Exception:
                        pass
                    if tag == "stdout":
                        stdout_open = False
                    else:
                        stderr_open = False
                    continue
                if tag == "stdout":
                    stdout_data.extend(chunk)
                    if len(stdout_data) > max_bytes:
                        too_large = True
                        break
            if read_error or too_large:
                break
        if read_error or timed_out or too_large:
            _kill_process_group(proc)
            return {"read_error": read_error, "timed_out": timed_out, "too_large": too_large}
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            _kill_process_group(proc)
            return {"timed_out": True}
        try:
            returncode = proc.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            _kill_process_group(proc)
            return {"timed_out": True}
        return {"returncode": returncode, "stdout": bytes(stdout_data)}
    finally:
        try:
            selector.close()
        except Exception:
            pass
        for handle in (proc.stdout, proc.stderr):
            try:
                handle.close()
            except Exception:
                pass
        if proc.poll() is None:
            _kill_process_group(proc)


def parse_pbs_settings(args):
    host = args.proxmox_ssh
    if type(host) is not str or not host or host.startswith("-") or HOST_RE.fullmatch(host) is None:
        raise LocalFailure("invalid_proxmox_host")
    node = args.proxmox_node
    if type(node) is not str or NODE_RE.fullmatch(node) is None:
        raise LocalFailure("invalid_proxmox_node")
    ctid = args.ct_id
    if type(ctid) is not str or CTID_RE.fullmatch(ctid) is None:
        raise LocalFailure("invalid_ct_id")
    storage = args.pbs_storage
    if type(storage) is not str or STORAGE_RE.fullmatch(storage) is None:
        raise LocalFailure("invalid_pbs_storage")

    def number(value, code, low, high):
        if type(value) is not str or not value.isascii() or not value.isdigit() or len(value) > 6:
            raise LocalFailure(code)
        parsed = int(value)
        if parsed < low or parsed > high:
            raise LocalFailure(code)
        return parsed

    max_age = number(args.max_age_hours, "invalid_max_age_hours", 1, 8760)
    wait = number(args.snapshot_wait_seconds, "invalid_snapshot_wait", 0, 86400)
    poll = number(args.snapshot_poll_seconds, "invalid_snapshot_poll", 0, 3600)
    return {
        "proxmox_ssh": host,
        "node": node,
        "ct_id": ctid,
        "storage": storage,
        "max_age_hours": max_age,
        "wait": wait,
        "poll": poll,
    }


def p_pbs_binding(value):
    if type(value) is not dict or set(value.keys()) != PBS_BINDING_KEYS:
        raise ValueError("pbs binding")
    host = value["proxmox_ssh"]
    if type(host) is not str or not host or host.startswith("-") or HOST_RE.fullmatch(host) is None:
        raise ValueError("pbs host")
    node = value["node"]
    if type(node) is not str or NODE_RE.fullmatch(node) is None:
        raise ValueError("pbs node")
    ctid = value["ct_id"]
    if type(ctid) is not str or CTID_RE.fullmatch(ctid) is None:
        raise ValueError("pbs ct")
    storage = value["storage"]
    if type(storage) is not str or STORAGE_RE.fullmatch(storage) is None:
        raise ValueError("pbs storage")
    age = p_int(value["max_age_hours"], 1, 8760)
    return {
        "proxmox_ssh": host,
        "node": node,
        "ct_id": ctid,
        "storage": storage,
        "max_age_hours": age,
    }


def pbs_binding_from_settings(settings):
    return {
        "proxmox_ssh": settings["proxmox_ssh"],
        "node": settings["node"],
        "ct_id": settings["ct_id"],
        "storage": settings["storage"],
        "max_age_hours": settings["max_age_hours"],
    }


def check_pbs_binding(state, settings):
    stored = state.get("pbs")
    if stored is None or stored != pbs_binding_from_settings(settings):
        raise LocalFailure("pbs_binding_mismatch")


def canonical_pbs_volid(value, storage, ctid):
    if type(value) is not str:
        return ""
    try:
        p_volid(value)
    except ValueError:
        return ""
    if value != value.strip():
        return ""
    colon = value.find(":")
    slash = value.find("/")
    if colon != -1 and (slash == -1 or colon < slash):
        prefix, rest = value.split(":", 1)
        if prefix != storage:
            return ""
        raw_parts = rest.split("/")
        if len(raw_parts) == 4 and raw_parts[0] == "backup" and raw_parts[1] == "ct":
            parts = raw_parts[1:]
        elif len(raw_parts) == 3 and raw_parts[0] == "ct":
            parts = raw_parts
        else:
            return ""
    else:
        parts = value.split("/")
        if len(parts) != 3 or parts[0] != "ct":
            return ""
    if any(not part for part in parts):
        return ""
    if parts[1] != str(ctid) or PBS_TIME_RE.fullmatch(parts[2]) is None:
        return ""
    return "ct/" + parts[1] + "/" + parts[2]


def run_probe_ok(settings, remote, max_bytes, deadline_seconds, failure_code):
    result = run_ssh_probe(settings["proxmox_ssh"], remote, max_bytes, deadline_seconds)
    if result.get("spawn_error") or result.get("timed_out") or result.get("too_large") or result.get("read_error"):
        raise ProbeFailure(failure_code)
    if result.get("returncode") != 0:
        raise ProbeFailure(failure_code)
    return result.get("stdout", b"")


def check_snapshot_slot(settings):
    remote = (
        "pvesh get /nodes/" + settings["node"] + "/lxc/" + settings["ct_id"]
        + "/status/current --output-format json"
    )
    raw = run_probe_ok(settings, remote, SLOT_MAX_BYTES, PROBE_DEADLINE_SECONDS,
                       "snapshot_slot_failed")
    try:
        value = strict_json(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise ProbeFailure("snapshot_slot_failed")
    if type(value) is not dict:
        raise ProbeFailure("snapshot_slot_failed")
    lock = value.get("lock")
    if lock is None or lock == "":
        return
    if type(lock) is not str:
        raise ProbeFailure("snapshot_slot_failed")
    raise SnapshotRefusal("snapshot_slot_busy")


def parse_vzdump_output(raw, settings):
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise ProbeFailure("snapshot_capture_invalid")
    if "Backup job finished successfully" not in text:
        raise ProbeFailure("snapshot_capture_invalid")
    archive_names = re.findall(
        r"creating (?:vzdump archive|Proxmox Backup Server archive) '([^']+)'", text
    )
    token_boundary = r"[A-Za-z0-9_.:/\-+]"
    fallback_re = re.compile(
        r"(?<!"
        + token_boundary
        + r")((?:[A-Za-z0-9_.-]+:(?:backup/)?)?ct/"
        + re.escape(settings["ct_id"])
        + r"/"
        + PBS_TIME_RE.pattern
        + r")(?!"
        + token_boundary
        + r")"
    )
    fallback_names = [match.group(1) for match in fallback_re.finditer(text)]
    candidates = archive_names if archive_names else fallback_names
    if not candidates:
        raise ProbeFailure("snapshot_capture_invalid")
    unique = sorted(set(candidates))
    if len(unique) != 1:
        raise ProbeFailure("snapshot_capture_invalid")
    volid = unique[0]
    if not canonical_pbs_volid(volid, settings["storage"], settings["ct_id"]):
        raise ProbeFailure("snapshot_capture_invalid")
    return volid


def run_vzdump(settings, notes):
    remote = (
        "vzdump " + settings["ct_id"] + " --mode snapshot --storage "
        + settings["storage"] + " --notes-template " + shq(notes) + " 2>&1"
    )
    raw = run_probe_ok(settings, remote, VZDUMP_MAX_BYTES, VZDUMP_DEADLINE_SECONDS,
                       "vzdump_failed")
    return parse_vzdump_output(raw, settings)


def query_pbs_content(settings):
    remote = (
        "pvesh get /nodes/" + settings["node"] + "/storage/" + settings["storage"]
        + "/content --output-format json"
    )
    raw = run_probe_ok(settings, remote, PROBE_MAX_BYTES, PROBE_DEADLINE_SECONDS,
                       "pbs_content_failed")
    try:
        rows = strict_json(raw.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        raise ProbeFailure("pbs_content_failed")
    if type(rows) is not list:
        raise ProbeFailure("pbs_content_failed")
    return rows


def check_snapshot_time(snapshot, settings, now):
    started = snapshot["started_unix"]
    if started > now:
        raise SnapshotRefusal("snapshot_time_invalid")
    if now - started > settings["max_age_hours"] * 3600:
        raise SnapshotRefusal("snapshot_expired")


def evaluate_pbs_evidence(rows, settings, snapshot, now):
    expected_volid = canonical_pbs_volid(
        snapshot["volid"], settings["storage"], settings["ct_id"]
    )
    if not expected_volid:
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    expected_notes = snapshot["notes"]
    started = snapshot["started_unix"]
    matches = []
    for row in rows:
        if type(row) is not dict:
            raise ProbeFailure("pbs_content_failed")
        row_vol = row.get("volid")
        if row_vol is not None and type(row_vol) is not str:
            raise ProbeFailure("pbs_content_failed")
        row_notes = row.get("notes")
        if row_notes is None:
            row_notes = ""
        if type(row_notes) is not str:
            raise ProbeFailure("pbs_content_failed")
        row_canonical = (
            canonical_pbs_volid(row_vol, settings["storage"], settings["ct_id"])
            if type(row_vol) is str else ""
        )
        if row_canonical == expected_volid or row_notes == expected_notes:
            matches.append((row, row_canonical, row_notes))
    if not matches:
        return "missing"
    if len(matches) != 1:
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    row, row_canonical, row_notes = matches[0]
    if row_canonical != expected_volid or row_notes != expected_notes:
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    if "storage" in row and row["storage"] is not None:
        if type(row["storage"]) is not str or row["storage"] != settings["storage"]:
            raise SnapshotRefusal("snapshot_evidence_mismatch")
    vmid = row.get("vmid")
    if type(vmid) is bool or type(vmid) not in (int, str):
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    if str(vmid) != settings["ct_id"]:
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    ctime = row.get("ctime")
    if type(ctime) is bool or type(ctime) not in (int, float) or not math.isfinite(ctime):
        raise ProbeFailure("pbs_content_failed")
    if ctime > now:
        raise SnapshotRefusal("snapshot_time_invalid")
    if ctime + 60 < started:
        raise SnapshotRefusal("snapshot_evidence_mismatch")
    verification = row.get("verification")
    if verification is None:
        return "pending"
    if type(verification) is not dict:
        raise ProbeFailure("pbs_content_failed")
    state_value = verification.get("state")
    if state_value is None:
        return "pending"
    if type(state_value) is not str:
        raise ProbeFailure("pbs_content_failed")
    state_value = state_value.lower()
    if state_value == "ok":
        return "ok"
    if state_value in ("failed", "error"):
        return "failed"
    return "pending"


def wait_pbs_verification(settings, snapshot):
    deadline = time.monotonic() + settings["wait"]
    while True:
        before = now_unix()
        check_snapshot_time(snapshot, settings, before)
        rows = query_pbs_content(settings)
        observed = now_unix()
        check_snapshot_time(snapshot, settings, observed)
        state_value = evaluate_pbs_evidence(rows, settings, snapshot, observed)
        if state_value == "ok":
            return observed
        if state_value == "failed":
            raise SnapshotRefusal("snapshot_verification_failed")
        if settings["poll"] <= 0:
            return None
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return None
        time.sleep(min(settings["poll"], remaining))


def validate_response_error(value):
    if type(value) is not dict or set(value.keys()) != {"kind", "code"}:
        raise ValueError("error")
    kind = value["kind"]
    code = value["code"]
    if type(kind) is not str or type(code) is not str:
        raise ValueError("error")
    if kind == "refused":
        if code not in REFUSED_CODES:
            raise ValueError("error code")
    elif kind == "uncertain":
        if code not in UNCERTAIN_CODES:
            raise ValueError("error code")
    else:
        raise ValueError("error kind")
    return kind, code


def rpc_call(conn, command, operation, validator, expected_attempt=None,
             receipt=None, expected_pin=None, reconcile=None):
    request_id = str(uuid.uuid4())
    request = {"version": PROTOCOL_VERSION, "request_id": request_id, "command": command}
    if operation is not None:
        request["operation"] = operation
    if expected_attempt is not None:
        request["expected_attempt"] = expected_attempt
    if receipt is not None:
        request["receipt"] = receipt
    if expected_pin is not None:
        request["expected_pin"] = expected_pin
    if reconcile is not None:
        request["reconcile"] = reconcile
    try:
        payload_bytes = json.dumps(request, separators=(",", ":"), ensure_ascii=True).encode("utf-8")
    except (TypeError, ValueError, RecursionError):
        raise LocalFailure("request_invalid")
    if len(payload_bytes) > MAX_REQUEST_BYTES:
        raise LocalFailure("request_too_large")
    transport = run_ssh(conn, payload_bytes)
    if transport.get("spawn_error"):
        raise ResponseFailure("transport_failed")
    if transport.get("read_error"):
        raise ResponseFailure("transport_failed")
    if transport.get("stdin_incomplete"):
        raise ResponseFailure("transport_failed")
    if transport.get("timed_out"):
        raise ResponseFailure("rpc_timeout")
    if transport.get("too_large"):
        raise ResponseFailure("response_too_large")
    returncode = transport.get("returncode")
    raw = transport.get("stdout", b"")
    if len(raw) > MAX_RESPONSE_BYTES:
        if not (len(raw) == MAX_RESPONSE_BYTES + 1 and raw.endswith(b"\n")):
            raise ResponseFailure("response_too_large")
    if not raw:
        if returncode == 2:
            raise ResponseFailure("client_error")
        if returncode == 255 or (returncode is not None and returncode < 0):
            raise ResponseFailure("transport_failed")
        raise ResponseFailure("response_invalid")
    try:
        text = raw.decode("utf-8")
        reply = strict_json(text)
    except (UnicodeDecodeError, ValueError):
        if returncode == 2:
            raise ResponseFailure("client_error")
        if returncode == 255:
            raise ResponseFailure("transport_failed")
        raise ResponseFailure("response_invalid")
    if type(reply) is not dict:
        raise ResponseFailure("response_invalid")
    if "ok" not in reply or type(reply.get("ok")) is not bool:
        raise ResponseFailure("response_invalid")
    ok = reply["ok"]
    expected_keys = {"version", "request_id", "ok", "result"} if ok else {"version", "request_id", "ok", "error"}
    if set(reply.keys()) != expected_keys:
        raise ResponseFailure("response_invalid")
    version = reply["version"]
    if type(version) is not int or type(version) is bool:
        raise ResponseFailure("response_invalid")
    if version != PROTOCOL_VERSION:
        raise ResponseFailure("response_mismatch")
    reply_request_id = reply["request_id"]
    if type(reply_request_id) is not str:
        raise ResponseFailure("response_invalid")
    if reply_request_id != request_id:
        raise ResponseFailure("response_mismatch")
    if not ok:
        try:
            kind, code = validate_response_error(reply["error"])
        except ValueError:
            raise ResponseFailure("response_invalid")
        expected_exit = 1 if kind == "refused" else 4
        if returncode != expected_exit:
            raise ResponseFailure("response_exit_mismatch")
        if kind == "refused":
            raise HubRefused(code)
        raise HubUncertain(code)
    result = reply["result"]
    if type(result) is not dict or set(result.keys()) != {"outcome", "payload"}:
        raise ResponseFailure("response_invalid")
    outcome = result["outcome"]
    payload = result["payload"]
    if type(outcome) is not str or type(payload) is not dict:
        raise ResponseFailure("response_invalid")
    allowed = {
        "status": {"status"},
        "open": {"opened"},
        "prepare_pbs_snapshot": {"prepared", "pending", "waiting"},
        "record_pbs_receipt": {"pinned"},
        "verify_pbs_continuity": {"verified"},
        "dispatch_handoff": {"dispatched"},
        "abort": {"aborted"},
        "release_after_abort": {"release_result"},
        "reconcile_handoff": {"reconciled"},
    }[command]
    if outcome not in allowed:
        raise ResponseFailure("response_mismatch")
    try:
        parsed = validator(payload, outcome)
    except ResponseFailure:
        raise
    except ValueError:
        raise ResponseFailure("response_invalid")
    if outcome == "waiting":
        expected_exit = 3
    elif outcome in ("aborted", "release_result", "reconciled") and payload.get("released") is False:
        expected_exit = 3
    else:
        expected_exit = 0
    if returncode != expected_exit:
        raise ResponseFailure("response_exit_mismatch")
    return parsed


def call_status(conn, installation, restore):
    def validator(payload, _outcome):
        parsed = p_status_payload(payload)
        if parsed["installation_id"] != installation or parsed["restore_generation"] != restore:
            raise LocalFailure("status_identity_mismatch")
        return parsed

    return rpc_call(conn, "status", None, validator)


class Session:
    def __init__(self, path):
        self.path = path
        self.dir_fd = None
        self.lock_fd = None

    def __enter__(self):
        path = self.path
        if (
            type(path) is not str
            or not path.startswith("/")
            or "\x00" in path
        ):
            raise LocalFailure("invalid_session_dir")
        parts = [part for part in path.split("/") if part]
        if any(part in (".", "..") for part in parts):
            raise LocalFailure("invalid_session_dir")
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC
        fd = None
        try:
            fd = os.open("/", flags)
            for part in parts:
                try:
                    child = os.open(
                        part,
                        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                        dir_fd=fd,
                    )
                except OSError as err:
                    if err.errno in (errno.ELOOP, errno.ENOTDIR):
                        raise LocalFailure("session_unsafe")
                    raise LocalFailure("invalid_session_dir")
                os.close(fd)
                fd = child
            self.dir_fd = fd
            fd = None
            info = os.fstat(self.dir_fd)
            if (
                not stat.S_ISDIR(info.st_mode)
                or info.st_uid != os.geteuid()
                or stat.S_IMODE(info.st_mode) != 0o700
            ):
                raise LocalFailure("session_unsafe")
            self._open_lock()
            return self
        except Exception:
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
            self.__exit__(None, None, None)
            raise

    def _open_lock(self):
        created = False
        try:
            self.lock_fd = os.open(
                LOCK_FILE,
                os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_NONBLOCK,
                0o600,
                dir_fd=self.dir_fd,
            )
            created = True
        except FileExistsError:
            try:
                self.lock_fd = os.open(
                    LOCK_FILE,
                    os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK,
                    dir_fd=self.dir_fd,
                )
            except OSError:
                raise LocalFailure("state_unsafe")
        except OSError:
            raise LocalFailure("state_unsafe")
        try:
            info = os.fstat(self.lock_fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
                or stat.S_IMODE(info.st_mode) != 0o600
            ):
                raise LocalFailure("state_unsafe")
            if created:
                os.fsync(self.dir_fd)
            try:
                fcntl.flock(self.lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as err:
                if err.errno in (errno.EAGAIN, errno.EACCES, errno.EWOULDBLOCK):
                    raise LocalFailure("state_busy")
                raise LocalFailure("state_busy")
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("state_unsafe")

    def __exit__(self, _exc_type, _exc, _tb):
        if self.lock_fd is not None:
            try:
                fcntl.flock(self.lock_fd, fcntl.LOCK_UN)
            except OSError:
                pass
            try:
                os.close(self.lock_fd)
            except OSError:
                pass
            self.lock_fd = None
        if self.dir_fd is not None:
            try:
                os.close(self.dir_fd)
            except OSError:
                pass
            self.dir_fd = None
        return False

    def _read_state_bytes(self):
        try:
            fd = os.open(
                STATE_FILE,
                os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                dir_fd=self.dir_fd,
            )
        except FileNotFoundError:
            return None
        except OSError:
            raise LocalFailure("state_unsafe")
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
                or stat.S_IMODE(info.st_mode) != 0o600
            ):
                raise LocalFailure("state_unsafe")
            if info.st_size <= 0 or info.st_size > MAX_STATE_BYTES:
                raise LocalFailure("state_corrupt")
            chunks = []
            total = 0
            while True:
                chunk = os.read(fd, 4096)
                if not chunk:
                    break
                total += len(chunk)
                if total > MAX_STATE_BYTES:
                    raise LocalFailure("state_corrupt")
                chunks.append(chunk)
            if total != info.st_size:
                raise LocalFailure("state_corrupt")
            return b"".join(chunks)
        finally:
            os.close(fd)

    def snapshot_exists(self):
        try:
            os.stat(SNAPSHOT_FILE, dir_fd=self.dir_fd, follow_symlinks=False)
            return True
        except FileNotFoundError:
            return False
        except OSError:
            raise LocalFailure("snapshot_unsafe")

    def read_snapshot_raw(self):
        try:
            fd = os.open(
                SNAPSHOT_FILE,
                os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                dir_fd=self.dir_fd,
            )
        except FileNotFoundError:
            raise LocalFailure("snapshot_missing")
        except OSError:
            raise LocalFailure("snapshot_unsafe")
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
                or stat.S_IMODE(info.st_mode) & 0o077
            ):
                raise LocalFailure("snapshot_unsafe")
            if info.st_size <= 0 or info.st_size > MAX_SNAPSHOT_BYTES:
                raise LocalFailure("snapshot_unsafe")
            chunks = []
            total = 0
            while True:
                chunk = os.read(fd, 4096)
                if not chunk:
                    break
                total += len(chunk)
                if total > MAX_SNAPSHOT_BYTES:
                    raise LocalFailure("snapshot_unsafe")
                chunks.append(chunk)
            if total != info.st_size:
                raise LocalFailure("snapshot_unsafe")
            return b"".join(chunks)
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("snapshot_unsafe")
        finally:
            os.close(fd)

    def write_snapshot_raw(self, raw):
        if len(raw) <= 0 or len(raw) > MAX_SNAPSHOT_BYTES:
            raise LocalFailure("snapshot_write_failed")
        try:
            os.stat(SNAPSHOT_FILE, dir_fd=self.dir_fd, follow_symlinks=False)
            raise LocalFailure("snapshot_present")
        except FileNotFoundError:
            pass
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("snapshot_unsafe")
        try:
            os.stat(SNAPSHOT_TEMP, dir_fd=self.dir_fd, follow_symlinks=False)
            raise LocalFailure("snapshot_unsafe")
        except FileNotFoundError:
            pass
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("snapshot_unsafe")
        try:
            fd = os.open(
                SNAPSHOT_TEMP,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_NONBLOCK,
                0o600,
                dir_fd=self.dir_fd,
            )
        except OSError:
            raise LocalFailure("snapshot_write_failed")
        linked = False
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
            ):
                raise LocalFailure("snapshot_unsafe")
            os.fchmod(fd, 0o600)
            view = memoryview(raw)
            offset = 0
            while offset < len(view):
                written = os.write(fd, view[offset:])
                if written <= 0:
                    raise LocalFailure("snapshot_write_failed")
                offset += written
            os.fsync(fd)
            os.close(fd)
            fd = None
            try:
                os.link(
                    SNAPSHOT_TEMP,
                    SNAPSHOT_FILE,
                    src_dir_fd=self.dir_fd,
                    dst_dir_fd=self.dir_fd,
                    follow_symlinks=False,
                )
            except FileExistsError:
                raise LocalFailure("snapshot_present")
            except OSError:
                raise LocalFailure("snapshot_write_failed")
            linked = True
            try:
                os.unlink(SNAPSHOT_TEMP, dir_fd=self.dir_fd)
            except OSError:
                pass
            os.fsync(self.dir_fd)
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("snapshot_write_failed")
        finally:
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
            if not linked:
                try:
                    info = os.stat(SNAPSHOT_TEMP, dir_fd=self.dir_fd, follow_symlinks=False)
                    if stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid():
                        os.unlink(SNAPSHOT_TEMP, dir_fd=self.dir_fd)
                except OSError:
                    pass

    def load_state(self):
        raw = self._read_state_bytes()
        if raw is None:
            return None
        try:
            text = raw.decode("utf-8")
            value = strict_json(text)
        except (UnicodeDecodeError, ValueError):
            raise LocalFailure("state_corrupt")
        return parse_state(value)

    def save_state(self, state):
        try:
            body = json.dumps(state, separators=(",", ":"), ensure_ascii=True).encode("utf-8") + b"\n"
        except (TypeError, ValueError, RecursionError):
            raise LocalFailure("state_write_failed")
        if len(body) > MAX_STATE_BYTES:
            raise LocalFailure("state_write_failed")
        # Проверяем временный путь до открытия: чужой файл и ссылка не трогаются.
        try:
            info = os.stat(TEMP_FILE, dir_fd=self.dir_fd, follow_symlinks=False)
        except FileNotFoundError:
            info = None
        except OSError:
            raise LocalFailure("state_unsafe")
        if info is not None:
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
                or stat.S_IMODE(info.st_mode) != 0o600
            ):
                raise LocalFailure("state_unsafe")
        try:
            fd = os.open(
                TEMP_FILE,
                os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW | os.O_NONBLOCK,
                0o600,
                dir_fd=self.dir_fd,
            )
        except OSError as err:
            if err.errno in (errno.ELOOP, errno.ENXIO):
                raise LocalFailure("state_unsafe")
            raise LocalFailure("state_write_failed")
        succeeded = False
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or info.st_nlink != 1
            ):
                raise LocalFailure("state_unsafe")
            os.fchmod(fd, 0o600)
            view = memoryview(body)
            offset = 0
            while offset < len(view):
                written = os.write(fd, view[offset:])
                if written <= 0:
                    raise LocalFailure("state_write_failed")
                offset += written
            os.fsync(fd)
            os.close(fd)
            fd = None
            os.replace(
                TEMP_FILE,
                STATE_FILE,
                src_dir_fd=self.dir_fd,
                dst_dir_fd=self.dir_fd,
            )
            os.fsync(self.dir_fd)
            succeeded = True
        except LocalFailure:
            raise
        except OSError:
            raise LocalFailure("state_write_failed")
        finally:
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
            if not succeeded:
                try:
                    info = os.stat(TEMP_FILE, dir_fd=self.dir_fd, follow_symlinks=False)
                    if stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid():
                        os.unlink(TEMP_FILE, dir_fd=self.dir_fd)
                except OSError:
                    pass


def normalize_history(history):
    result = []
    index = 0
    total = len(history)
    while index < total:
        stage = history[index]
        if stage in ("preparing", "prepare_waiting"):
            start = index
            while (
                index < total
                and history[index] in ("preparing", "prepare_waiting")
                and (index == start or history[index] != history[index - 1])
            ):
                index += 1
            run = history[start:index]
            if len(run) >= 4:
                if run[-1] == "prepare_waiting":
                    result.extend(["preparing", "prepare_waiting"])
                else:
                    result.extend(["preparing", "prepare_waiting", "preparing"])
            else:
                result.extend(run)
            continue
        if stage == "releasing":
            start = index
            while (
                index < total
                and history[index] in ("releasing", "aborted_blocked")
                and (index == start or history[index] != history[index - 1])
            ):
                index += 1
            run = history[start:index]
            if len(run) >= 4:
                if run[-1] == "aborted_blocked":
                    result.extend(["releasing", "aborted_blocked"])
                else:
                    result.extend(["releasing", "aborted_blocked", "releasing"])
            else:
                result.extend(run)
            continue
        result.append(stage)
        index += 1
    return result


def parse_state(value):
    if type(value) is not dict:
        raise LocalFailure("state_corrupt")
    incoming_keys = set(value.keys())
    required_keys = STATE_KEYS - {"snapshot", "pbs", "reconcile"}
    if not required_keys <= incoming_keys or not incoming_keys <= STATE_KEYS:
        raise LocalFailure("state_corrupt")
    try:
        if type(value["format"]) is not int or value["format"] != 1:
            raise ValueError
        installation = p_uuid(value["installation_id"])
        restore = p_uuid(value["restore_generation"])
        carrier = p_uuid(value["carrier_id"])
        target = p_target(value["target"])
        op_value = value["operation"]
        if type(op_value) is not dict or set(op_value.keys()) != OPERATION_KEYS:
            raise ValueError
        operation = {
            "operation_id": p_uuid(op_value["operation_id"]),
            "round": p_int(op_value["round"], 1, I64_MAX),
            "coordinator_id": p_uuid(op_value["coordinator_id"]),
            "coordinator_generation": p_uuid(op_value["coordinator_generation"]),
        }
        stage = value["stage"]
        if type(stage) is not str or stage not in STAGES:
            raise ValueError
        phase_value = value["phase"]
        if phase_value is not None:
            phase = p_phase(phase_value)
            if phase == "handoff_intent":
                raise LocalFailure("state_phase_intent")
        else:
            phase = None
        snapshot_value = value.get("snapshot")
        snapshot = None if snapshot_value is None else p_snapshot(snapshot_value)
        pbs_value = value.get("pbs")
        pbs = None if pbs_value is None else p_pbs_binding(pbs_value)
        reconcile_value = value.get("reconcile")
        reconcile = None if reconcile_value is None else p_reconcile_state(reconcile_value)
        binding_value = value["binding"]
        binding = None if binding_value is None else p_binding(binding_value)
        attempt_id_value = value["attempt_id"]
        attempt_id = None if attempt_id_value is None else p_uuid(attempt_id_value)
        attempt_value = value["attempt"]
        attempt = None if attempt_value is None else p_attempt(attempt_value)
        waiting_value = value["waiting_blockers"]
        waiting = None
        if waiting_value is not None:
            waiting = p_blockers(waiting_value, nonempty=True)
        abort_value = value["abort"]
        abort = None if abort_value is None else p_result(abort_value)
        release_value = value["release"]
        release = None if release_value is None else p_result(release_value)
        refusal_value = value["refusal_code"]
        if refusal_value is not None:
            if type(refusal_value) is not str or refusal_value not in REFUSED_CODES:
                raise ValueError
            refusal = refusal_value
        else:
            refusal = None
        history = value["history"]
        if (
            type(history) is not list
            or not history
            or any(type(item) is not str or item not in STAGES for item in history)
        ):
            raise ValueError
        if history[0] != "opening" or history[-1] != stage:
            raise ValueError
        for left, right in zip(history, history[1:]):
            if right not in TRANSITIONS.get(left, set()):
                raise ValueError
        history = normalize_history(history)
        if history[0] != "opening" or history[-1] != stage:
            raise ValueError
        for left, right in zip(history, history[1:]):
            if right not in TRANSITIONS.get(left, set()):
                raise ValueError
    except LocalFailure:
        raise
    except ValueError:
        raise LocalFailure("state_corrupt")

    # Общие инварианты привязки и фазы.
    if stage in {"opening", "open_refused", "open_uncertain"}:
        if any(item is not None for item in (
            phase, binding, attempt_id, attempt, waiting, abort, release, reconcile
        )):
            raise LocalFailure("state_corrupt")
    else:
        if binding is None or phase is None:
            raise LocalFailure("state_corrupt")
        expected_operation = {
            "installation_id": installation,
            "restore_generation": restore,
            "operation_id": operation["operation_id"],
            "round": operation["round"],
            "coordinator_id": operation["coordinator_id"],
            "coordinator_generation": operation["coordinator_generation"],
            "carrier_id": carrier,
            "target": target,
        }
        if not binding_matches_operation(binding, expected_operation):
            raise LocalFailure("state_corrupt")
        if phase == "bound":
            if attempt_id is not None or attempt is not None:
                raise LocalFailure("state_corrupt")
        else:
            if attempt_id is None:
                raise LocalFailure("state_corrupt")
            if attempt is not None and attempt["attempt_id"] != attempt_id:
                raise LocalFailure("state_corrupt")

    if refusal is not None and stage not in REFUSAL_STAGES:
        raise LocalFailure("state_corrupt")
    if stage in REFUSAL_STAGES and refusal is None:
        raise LocalFailure("state_corrupt")

    def need(condition):
        if not condition:
            raise LocalFailure("state_corrupt")

    if stage in {"opening", "open_refused", "open_uncertain"}:
        need(refusal is not None if stage == "open_refused" else refusal is None)
    elif stage == "opened":
        need(phase == "bound" and refusal is None and waiting is None and abort is None and release is None)
    elif stage == "preparing":
        need(phase == "bound" and refusal is None and abort is None and release is None and attempt is None)
        need(attempt_id is None)
    elif stage == "prepare_waiting":
        need(phase == "bound" and waiting is not None and refusal is None and abort is None and release is None)
        need(attempt is None and attempt_id is None)
    elif stage in {"prepared", "snapshot_prepared"}:
        need(phase == "pbs_pending" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage == "pending":
        need(phase == "pbs_pending" and attempt is None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage == "prepare_refused":
        need(phase == "bound" and attempt is None and attempt_id is None)
        need(abort is None and release is None)
    elif stage == "prepare_uncertain":
        need(phase == "bound" and attempt is None and attempt_id is None)
        need(abort is None and release is None)
    elif stage in {"aborting", "abort_refused", "abort_uncertain"}:
        need(abort is None and release is None)
        need(phase in {"bound", "pbs_pending", "pbs_verified"})
    elif stage == "aborted_released":
        need(abort is not None and abort["released"] is True and release is None)
    elif stage == "aborted_blocked":
        need(abort is not None and abort["released"] is False)
        need(release is None or release["released"] is False)
    elif stage == "releasing":
        need(abort is not None and abort["released"] is False)
        need(release is None or release["released"] is False)
    elif stage == "released":
        need(abort is not None and abort["released"] is False)
        need(release is not None and release["released"] is True)
    elif stage == "release_refused":
        need(abort is not None and abort["released"] is False)
        need(release is None or release["released"] is False)
    elif stage == "release_uncertain":
        need(abort is not None and abort["released"] is False)
        need(release is None or release["released"] is False)
    elif stage in {"capture_intent", "capture_uncertain"}:
        need(phase == "pbs_pending" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage in {"snapshot_captured", "snapshot_failed"}:
        need(phase == "pbs_pending" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage in {"pinning", "pin_uncertain"}:
        need(phase == "pbs_pending" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage == "pin_refused":
        need(phase == "pbs_pending" and attempt is not None and attempt_id is not None)
        need(abort is None and release is None)
    elif stage == "snapshot_pinned":
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
    elif stage in {"dispatch_intent", "handoff_dispatched"}:
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None and reconcile is None)
        need(snapshot is not None and snapshot["pin"] is not None)
    elif stage == "reconcile_intent":
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
        need(snapshot is not None and snapshot["pin"] is not None)
        need(reconcile is not None and reconcile["released"] is None)
        need(reconcile["blockers"] == [])
        if reconcile["rollback"] is not None:
            try:
                check_rollback_for_binding(reconcile["rollback"], binding)
            except ValueError:
                raise LocalFailure("state_corrupt")
    elif stage == "reconcile_waiting":
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
        need(snapshot is not None and snapshot["pin"] is not None)
        need(reconcile is not None and reconcile["released"] is False)
        need(reconcile["blockers"])
        if reconcile["rollback"] is not None:
            try:
                check_rollback_for_binding(reconcile["rollback"], binding)
            except ValueError:
                raise LocalFailure("state_corrupt")
    elif stage == "reconcile_refused":
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(abort is None and release is None)
        need(snapshot is not None and snapshot["pin"] is not None)
        need(reconcile is not None and reconcile["released"] is None)
        if reconcile["rollback"] is not None:
            try:
                check_rollback_for_binding(reconcile["rollback"], binding)
            except ValueError:
                raise LocalFailure("state_corrupt")
    elif stage == "reconcile_uncertain":
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(abort is None and release is None)
        need(snapshot is not None and snapshot["pin"] is not None)
        need(reconcile is not None and reconcile["released"] is None)
        if reconcile["rollback"] is not None:
            try:
                check_rollback_for_binding(reconcile["rollback"], binding)
            except ValueError:
                raise LocalFailure("state_corrupt")
    elif stage in {"reconciled_updated", "reconciled_rolled_back"}:
        need(phase == "pbs_verified" and attempt is not None and attempt_id is not None)
        need(refusal is None and abort is None and release is None)
        need(snapshot is not None and snapshot["pin"] is not None)
        need(reconcile is not None and reconcile["released"] is True)
        need(reconcile["blockers"] == [])
        if stage == "reconciled_updated":
            need(reconcile["outcome"] == "updated" and reconcile["rollback"] is None)
        else:
            need(reconcile["outcome"] == "rolled_back" and reconcile["rollback"] is not None)
            try:
                check_rollback_for_binding(reconcile["rollback"], binding)
            except ValueError:
                raise LocalFailure("state_corrupt")

    if attempt is not None:
        need(stage in {
            "prepared", "snapshot_prepared", "aborting", "aborted_released", "aborted_blocked",
            "abort_refused", "abort_uncertain", "releasing", "released",
            "release_refused", "release_uncertain", "capture_intent",
            "capture_uncertain", "snapshot_captured", "snapshot_failed",
            "pinning", "pin_refused", "pin_uncertain", "snapshot_pinned",
            "dispatch_intent", "handoff_dispatched",
            "reconcile_intent", "reconcile_waiting", "reconcile_refused",
            "reconcile_uncertain", "reconciled_updated", "reconciled_rolled_back",
        })
        if binding is None or attempt["binding"] != binding:
            raise LocalFailure("state_corrupt")

    snapshot_anchor = any(item in history for item in (
        "capture_intent", "capture_uncertain", "snapshot_captured",
        "snapshot_failed", "pinning", "pin_refused", "pin_uncertain",
        "snapshot_pinned",
    ))
    if not snapshot_anchor:
        need(snapshot is None)
    else:
        need(snapshot is not None)
        need(pbs is not None)
        need(binding is not None and attempt is not None and attempt_id is not None)
        intent = snapshot["intent"]
        archive = snapshot["archive"]
        receipt = snapshot["receipt"]
        pin = snapshot["pin"]
        need(intent is not None)
        need(intent["attempt_id"] == attempt_id)
        need(intent["issued_unix"] == attempt["issued_unix"])
        need(intent["notes"] == expected_snapshot_notes(binding["target"], attempt_id))
        need(intent["started_unix"] >= intent["issued_unix"])
        has_archive = any(item in history for item in (
            "snapshot_captured", "snapshot_failed", "pinning", "pin_refused",
            "pin_uncertain", "snapshot_pinned",
        ))
        has_receipt = any(item in history for item in (
            "pinning", "pin_refused", "pin_uncertain", "snapshot_pinned",
        ))
        has_pin = "snapshot_pinned" in history
        need((archive is not None) == has_archive)
        need((receipt is not None) == has_receipt)
        need((pin is not None) == has_pin)
        if archive is not None:
            need(archive["notes"] == intent["notes"])
            need(archive["started_unix"] == intent["started_unix"])
        if receipt is not None:
            need(archive is not None)
            try:
                check_receipt_for_attempt(
                    receipt, binding, attempt_id, attempt["issued_unix"]
                )
            except ValueError:
                raise LocalFailure("state_corrupt")
            need(receipt["snapshot_record_sha256"] == archive["snapshot_record_sha256"])
            identity = receipt["identity"]
            need(identity["volid"] == archive["volid"])
            need(identity["notes"] == archive["notes"])
            need(identity["started_unix"] == archive["started_unix"])
        if pin is not None:
            need(receipt is not None)
            need(pin["binding"] == binding)
            need(pin["attempt_id"] == attempt_id)
            need(pin["issued_unix"] == attempt["issued_unix"])
            need(pin["receipt"] == receipt)

    has_prepared = "prepared" in history or "snapshot_prepared" in history
    has_pending = "pending" in history
    has_snapshot_pinned = "snapshot_pinned" in history
    if phase is None:
        need(not has_prepared and not has_pending and not snapshot_anchor)
        need(attempt_id is None and attempt is None)
    elif phase == "bound":
        need(attempt_id is None and attempt is None)
        need(not has_prepared and not has_pending and not snapshot_anchor)
    elif phase in {"pbs_pending", "pbs_verified"}:
        need(attempt_id is not None)
        need(has_prepared != has_pending)
        if has_prepared:
            need(attempt is not None)
        else:
            need(attempt is None and not snapshot_anchor)
        if phase == "pbs_verified":
            need(has_snapshot_pinned and snapshot is not None and snapshot["pin"] is not None)
        else:
            need(not has_snapshot_pinned)
            need(snapshot is None or snapshot["pin"] is None)

    reconcile_stages = {
        "reconcile_intent", "reconcile_waiting", "reconcile_refused",
        "reconcile_uncertain", "reconciled_updated", "reconciled_rolled_back",
    }
    if stage in reconcile_stages:
        need(reconcile is not None)
    else:
        need(reconcile is None)

    return {
        "format": 1,
        "installation_id": installation,
        "restore_generation": restore,
        "carrier_id": carrier,
        "target": target,
        "operation": operation,
        "stage": stage,
        "phase": phase,
        "binding": binding,
        "attempt_id": attempt_id,
        "attempt": attempt,
        "waiting_blockers": waiting,
        "abort": abort,
        "release": release,
        "refusal_code": refusal,
        "history": list(history),
        "snapshot": snapshot,
        "pbs": pbs,
        "reconcile": reconcile,
    }


def operation_request_from_state(state):
    return {
        "installation_id": state["installation_id"],
        "restore_generation": state["restore_generation"],
        "operation_id": state["operation"]["operation_id"],
        "round": state["operation"]["round"],
        "coordinator_id": state["operation"]["coordinator_id"],
        "coordinator_generation": state["operation"]["coordinator_generation"],
        "carrier_id": state["carrier_id"],
        "target": dict(state["target"]),
    }


def transition(state, new_stage, **updates):
    if new_stage not in TRANSITIONS.get(state["stage"], set()):
        raise LocalFailure("state_corrupt")
    result = dict(state)
    result["history"] = normalize_history(list(state["history"]) + [new_stage])
    result["stage"] = new_stage
    result.update(updates)
    return result


def check_state_inputs(state, inputs):
    if (
        state["installation_id"] != inputs["installation_id"]
        or state["restore_generation"] != inputs["restore_generation"]
        or state["carrier_id"] != inputs["carrier_id"]
        or state["target"] != inputs["target"]
    ):
        raise LocalFailure("state_input_mismatch")


def verify_status_for_state(conn, state):
    status = call_status(conn, state["installation_id"], state["restore_generation"])
    active = status["active"]
    if active is None:
        raise LocalFailure("status_no_active_operation")
    if active["binding"] != state["binding"]:
        raise LocalFailure("status_binding_mismatch")
    status_phase = active["phase"]
    if status_phase == "handoff_intent":
        raise LocalFailure("status_phase_intent")
    saved_phase = state["phase"]
    saved_attempt = state["attempt_id"]
    if saved_attempt is not None:
        if active["attempt_id"] != saved_attempt:
            raise LocalFailure("status_attempt_mismatch")
        if status_phase != saved_phase:
            raise LocalFailure("status_phase_mismatch")
        return status
    if state["stage"] in {"preparing", "prepare_uncertain"}:
        if status_phase == "bound":
            if active["attempt_id"] is not None:
                raise LocalFailure("status_attempt_mismatch")
        elif status_phase in {"pbs_pending", "pbs_verified"}:
            if active["attempt_id"] is None:
                raise LocalFailure("status_attempt_mismatch")
        else:
            raise LocalFailure("status_phase_mismatch")
        return status
    if status_phase != "bound" or active["attempt_id"] is not None:
        raise LocalFailure("status_phase_mismatch")
    return status


def emit_lines(outcome, fields=None):
    print("outcome=" + outcome)
    for key, value in (fields or []):
        print(key + "=" + str(value))


def emit_refused(code):
    emit_lines("refused", [("code", code)])
    return 1


def emit_uncertain(code):
    emit_lines("uncertain", [("code", code)])
    return 4


def emit_hub_failure(err):
    if isinstance(err, HubRefused):
        return emit_refused(err.code)
    if isinstance(err, HubUncertain):
        return emit_uncertain(err.code)
    if isinstance(err, ResponseFailure):
        return emit_uncertain(err.code)
    raise err


def save_after_rpc(session, state):
    try:
        session.save_state(state)
        return True
    except LocalFailure:
        return False


def make_opening_state(inputs, round_no, pbs_binding=None):
    return {
        "format": 1,
        "installation_id": inputs["installation_id"],
        "restore_generation": inputs["restore_generation"],
        "carrier_id": inputs["carrier_id"],
        "target": dict(inputs["target"]),
        "operation": {
            "operation_id": str(uuid.uuid4()),
            "round": round_no,
            "coordinator_id": str(uuid.uuid4()),
            "coordinator_generation": str(uuid.uuid4()),
        },
        "stage": "opening",
        "phase": None,
        "binding": None,
        "attempt_id": None,
        "attempt": None,
        "waiting_blockers": None,
        "abort": None,
        "release": None,
        "refusal_code": None,
        "history": ["opening"],
        "snapshot": None,
        "pbs": pbs_binding,
        "reconcile": None,
    }


def cmd_status(conn, args):
    installation, restore = parse_identity(args)
    try:
        status = call_status(conn, installation, restore)
    except (HubRefused, HubUncertain, ResponseFailure) as err:
        return emit_hub_failure(err)
    active = status["active"]
    last = status["last_aborted"]
    emit_lines("status", [
        ("installation_match", "yes"),
        ("maximum_round", status["maximum_round"]),
        ("active", "yes" if active is not None else "no"),
        ("active_phase", active["phase"] if active is not None else "none"),
        ("last_aborted", "yes" if last is not None else "no"),
        ("last_aborted_round", last["round"] if last is not None else 0),
    ])
    return 0


def make_prepare_result(outcome, exit_code, fields=None, code=None, state=None, attempt=None):
    return {
        "outcome": outcome,
        "exit": exit_code,
        "fields": fields or [],
        "code": code,
        "state": state,
        "attempt": attempt,
    }


def emit_prepare_result(result):
    outcome = result["outcome"]
    if outcome == "prepared":
        emit_lines("prepared", [
            ("attempt_id", result["fields"][0][1]),
            ("issued_unix", result["fields"][1][1]),
        ])
        return 0
    if outcome == "pending":
        emit_lines("pending")
        return 3
    if outcome == "waiting":
        emit_lines("waiting", result["fields"])
        return 3
    if outcome == "refused":
        return emit_refused(result["code"])
    if outcome == "uncertain":
        return emit_uncertain(result["code"])
    raise LocalFailure("state_corrupt")


def do_prepare_step(session, conn, state, prepared_stage="prepared"):
    operation = operation_request_from_state(state)
    preparing = transition(state, "preparing")
    # Запись preparing идёт до RPC: обрыв после отправки не позволит повторить шаг.
    session.save_state(preparing)

    def validator(payload, outcome):
        if outcome == "prepared":
            return ("prepared", p_prepared_payload(payload, state["binding"]))
        if outcome == "pending":
            return ("pending", p_pending_payload(payload))
        if outcome == "waiting":
            return ("waiting", p_waiting_payload(payload))
        raise ResponseFailure("response_mismatch")

    try:
        result = rpc_call(conn, "prepare_pbs_snapshot", operation, validator)
    except HubRefused as err:
        new_state = transition(preparing, "prepare_refused", refusal_code=err.code)
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("refused", 1, code=err.code)
    except (HubUncertain, ResponseFailure) as err:
        new_state = transition(preparing, "prepare_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("uncertain", 4, code=err.code)

    kind, data = result
    if kind == "prepared":
        attempt = data
        new_state = transition(
            preparing,
            prepared_stage,
            phase="pbs_pending",
            attempt_id=attempt["attempt_id"],
            attempt=attempt,
            refusal_code=None,
        )
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result(
            "prepared", 0,
            fields=[("attempt_id", attempt["attempt_id"]), ("issued_unix", attempt["issued_unix"])],
            state=new_state, attempt=attempt,
        )
    if kind == "pending":
        new_state = transition(
            preparing,
            "pending",
            phase="pbs_pending",
            attempt_id=data,
            attempt=None,
            refusal_code=None,
        )
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("pending", 3, state=new_state)
    blockers = data
    new_state = transition(
        preparing,
        "prepare_waiting",
        waiting_blockers=blockers,
        refusal_code=None,
    )
    if not save_after_rpc(session, new_state):
        return make_prepare_result("uncertain", 4, code="state_write_failed")
    return make_prepare_result(
        "waiting", 3, fields=[("blockers", ",".join(blockers))], state=new_state
    )


def fresh_prepare_locked(session, conn, inputs, pbs_binding=None,
                         prepared_stage="prepared"):
    try:
        status = call_status(
            conn, inputs["installation_id"], inputs["restore_generation"]
        )
    except HubRefused as err:
        return make_prepare_result("refused", 1, code=err.code)
    except (HubUncertain, ResponseFailure) as err:
        return make_prepare_result("uncertain", 4, code=err.code)
    if status["active"] is not None:
        raise LocalFailure("status_active_operation")
    maximum = status["maximum_round"]
    if maximum >= I64_MAX:
        raise LocalFailure("round_overflow")
    state = make_opening_state(inputs, maximum + 1, pbs_binding=pbs_binding)
    session.save_state(state)
    operation = operation_request_from_state(state)

    def open_validator(payload, _outcome):
        return p_opened_payload(payload, operation)

    try:
        opened = rpc_call(conn, "open", operation, open_validator)
    except HubRefused as err:
        new_state = transition(state, "open_refused", refusal_code=err.code)
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("refused", 1, code=err.code)
    except (HubUncertain, ResponseFailure) as err:
        new_state = transition(state, "open_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("uncertain", 4, code=err.code)
    if (
        opened["replayed"] is not False
        or opened["phase"] != "bound"
        or opened["attempt_id"] is not None
    ):
        new_state = transition(state, "open_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return make_prepare_result("uncertain", 4, code="state_write_failed")
        return make_prepare_result("uncertain", 4, code="response_mismatch")
    opened_state = transition(
        state,
        "opened",
        phase="bound",
        binding=opened["binding"],
        attempt_id=None,
        refusal_code=None,
    )
    if not save_after_rpc(session, opened_state):
        return make_prepare_result("uncertain", 4, code="state_write_failed")
    return do_prepare_step(session, conn, opened_state,
                           prepared_stage=prepared_stage)


def cmd_prepare(conn, args):
    inputs = parse_prepare_inputs(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is not None:
            check_state_inputs(state, inputs)
            stage = state["stage"]
            if stage in {"opened", "prepare_waiting"}:
                try:
                    verify_status_for_state(conn, state)
                except (HubRefused, HubUncertain, ResponseFailure) as err:
                    return emit_hub_failure(err)
                return emit_prepare_result(do_prepare_step(session, conn, state))
            if stage in {"opening", "preparing", "open_uncertain", "prepare_uncertain"}:
                return emit_uncertain("state_uncertain")
            if stage == "prepared":
                raise LocalFailure("state_prepared")
            if stage == "pending":
                raise LocalFailure("state_pending")
            if stage in REFUSAL_STAGES:
                raise LocalFailure("state_refused")
            raise LocalFailure("state_terminal")
        return emit_prepare_result(fresh_prepare_locked(session, conn, inputs))


def make_snapshot_value(intent=None, archive=None, receipt=None, pin=None):
    return {
        "intent": intent,
        "archive": archive,
        "receipt": receipt,
        "pin": pin,
    }


def snapshot_record_bytes(volid, notes, started):
    data = {"volid": volid, "notes": notes, "started": int(started)}
    return (json.dumps(data) + "\n").encode("utf-8")


def validate_snapshot_file(session, state):
    snapshot = state.get("snapshot")
    if snapshot is None or snapshot.get("archive") is None:
        raise LocalFailure("snapshot_missing")
    archive = snapshot["archive"]
    raw = session.read_snapshot_raw()
    record = parse_snapshot_record(raw)
    digest = hashlib.sha256(raw).hexdigest()
    expected = {
        "volid": archive["volid"],
        "notes": archive["notes"],
        "started": archive["started_unix"],
    }
    if digest != archive["snapshot_record_sha256"] or record != expected:
        raise LocalFailure("snapshot_record_mismatch")
    return raw, digest, record


def emit_snapshot_state(outcome, state):
    archive = state["snapshot"]["archive"]
    fields = [
        ("snapshot", archive["volid"]),
        ("attempt_id", state["attempt_id"]),
        ("snapshot_sha256", archive["snapshot_record_sha256"]),
    ]
    emit_lines(outcome, fields)
    return 0 if outcome == "verified" else 3


def snapshot_continue_verify(session, conn, state, settings):
    snapshot_value = state["snapshot"]
    archive = snapshot_value["archive"]
    intent = snapshot_value["intent"]
    validate_snapshot_file(session, state)
    try:
        verified_unix = wait_pbs_verification(settings, archive)
    except ProbeFailure as err:
        return emit_uncertain(err.code)
    except SnapshotRefusal as err:
        new_state = transition(state, "snapshot_failed", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        return emit_refused(err.code)
    if verified_unix is None:
        return emit_snapshot_state("pending", state)
    try:
        verify_status_for_state(conn, state)
    except (HubRefused, HubUncertain, ResponseFailure) as err:
        return emit_hub_failure(err)
    receipt = {
        "attempt_id": state["attempt_id"],
        "snapshot_record_sha256": archive["snapshot_record_sha256"],
        "identity": {
            "volid": archive["volid"],
            "notes": archive["notes"],
            "started_unix": archive["started_unix"],
            "verified_unix": verified_unix,
        },
    }
    pinning_snapshot = make_snapshot_value(
        intent=intent, archive=archive, receipt=receipt, pin=None
    )
    pinning_state = transition(state, "pinning", snapshot=pinning_snapshot)
    session.save_state(pinning_state)
    expected_pin = {
        "binding": pinning_state["binding"],
        "attempt_id": pinning_state["attempt_id"],
        "issued_unix": pinning_state["attempt"]["issued_unix"],
        "receipt": receipt,
    }

    def pin_validator(payload, _outcome):
        return p_pinned_payload(payload, expected_pin)

    try:
        returned_pin = rpc_call(
            conn,
            "record_pbs_receipt",
            operation_request_from_state(pinning_state),
            pin_validator,
            expected_attempt=pinning_state["attempt"],
            receipt=receipt,
        )
    except HubRefused as err:
        new_state = transition(pinning_state, "pin_refused", refusal_code=err.code)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        return emit_refused(err.code)
    except (HubUncertain, ResponseFailure) as err:
        new_state = transition(pinning_state, "pin_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        return emit_uncertain(err.code)
    pinned_snapshot = make_snapshot_value(
        intent=intent, archive=archive, receipt=receipt, pin=returned_pin
    )
    pinned_state = transition(
        pinning_state,
        "snapshot_pinned",
        phase="pbs_verified",
        snapshot=pinned_snapshot,
        refusal_code=None,
    )
    if not save_after_rpc(session, pinned_state):
        return emit_uncertain("state_write_failed")
    return emit_snapshot_state("verified", pinned_state)


def capture_fresh_attempt(session, conn, state, settings):
    attempt = state["attempt"]
    if attempt is None or state["stage"] not in {"prepared", "snapshot_prepared"}:
        raise LocalFailure("state_corrupt")
    if state.get("snapshot") is not None:
        raise LocalFailure("state_corrupt")
    if session.snapshot_exists():
        raise LocalFailure("snapshot_present")
    now = now_unix()
    started = max(now, attempt["issued_unix"])
    if started > now:
        return emit_refused("snapshot_time_invalid")
    notes = expected_snapshot_notes(state["target"], attempt["attempt_id"])
    try:
        check_snapshot_slot(settings)
    except ProbeFailure as err:
        return emit_uncertain(err.code)
    except SnapshotRefusal as err:
        return emit_refused(err.code)
    intent = {
        "attempt_id": attempt["attempt_id"],
        "issued_unix": attempt["issued_unix"],
        "notes": notes,
        "started_unix": started,
    }
    intent_state = transition(
        state, "capture_intent",
        snapshot=make_snapshot_value(intent=intent),
    )
    session.save_state(intent_state)
    try:
        volid = run_vzdump(settings, notes)
    except ProbeFailure as err:
        new_state = transition(intent_state, "capture_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        return emit_uncertain(err.code)
    raw = snapshot_record_bytes(volid, notes, started)
    digest = hashlib.sha256(raw).hexdigest()
    try:
        session.write_snapshot_raw(raw)
    except LocalFailure as err:
        new_state = transition(intent_state, "capture_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        if err.code == "snapshot_present":
            return emit_uncertain("snapshot_present")
        return emit_uncertain("snapshot_write_failed")
    archive = {
        "volid": volid,
        "notes": notes,
        "started_unix": started,
        "snapshot_record_sha256": digest,
    }
    captured_state = transition(
        intent_state, "snapshot_captured",
        snapshot=make_snapshot_value(intent=intent, archive=archive),
    )
    if not save_after_rpc(session, captured_state):
        return emit_uncertain("state_write_failed")
    return snapshot_continue_verify(session, conn, captured_state, settings)


def resume_snapshot_waiting(session, conn, state, settings,
                            prepared_stage="prepared", capture=True):
    if state.get("snapshot") is not None:
        raise LocalFailure("state_corrupt")
    if state.get("pbs") is None:
        raise LocalFailure("state_terminal")
    check_pbs_binding(state, settings)
    if session.snapshot_exists():
        raise LocalFailure("snapshot_present")
    try:
        verify_status_for_state(conn, state)
    except (HubRefused, HubUncertain, ResponseFailure) as err:
        return emit_hub_failure(err)
    result = do_prepare_step(session, conn, state, prepared_stage=prepared_stage)
    if result["outcome"] == "prepared":
        if capture:
            return capture_fresh_attempt(session, conn, result["state"], settings)
        return emit_prepare_result(result)
    return emit_prepare_result(result)


def cmd_snapshot(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            if session.snapshot_exists():
                raise LocalFailure("snapshot_present")
            binding = pbs_binding_from_settings(settings)
            result = fresh_prepare_locked(session, conn, inputs, pbs_binding=binding)
            if result["outcome"] != "prepared":
                return emit_prepare_result(result)
            return capture_fresh_attempt(session, conn, result["state"], settings)

        check_state_inputs(state, inputs)
        if state.get("pbs") is not None:
            check_pbs_binding(state, settings)
        stage = state["stage"]
        if stage == "snapshot_pinned":
            raise LocalFailure("state_pinned")
        if stage == "snapshot_captured":
            return snapshot_continue_verify(session, conn, state, settings)
        if stage == "prepare_waiting":
            return resume_snapshot_waiting(session, conn, state, settings)
        if stage in {
            "opening", "preparing", "open_uncertain", "prepare_uncertain",
            "capture_intent", "capture_uncertain", "pinning", "pin_uncertain",
        }:
            return emit_uncertain("state_uncertain")
        if stage in {"prepared", "snapshot_prepared"}:
            raise LocalFailure("state_prepared")
        if stage == "pending":
            raise LocalFailure("state_pending")
        if stage == "snapshot_failed":
            raise LocalFailure("state_failed")
        if stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        raise LocalFailure("state_terminal")


def managed_verify_checks(session, conn, state, settings):
    snapshot_value = state["snapshot"]
    archive = snapshot_value["archive"]
    receipt = snapshot_value["receipt"]
    pin = snapshot_value["pin"]
    if archive is None or receipt is None or pin is None:
        raise LocalFailure("state_corrupt")
    raw, digest, _record = validate_snapshot_file(session, state)
    if (
        receipt["snapshot_record_sha256"] != digest
        or receipt["identity"]["volid"] != archive["volid"]
        or receipt["identity"]["notes"] != archive["notes"]
        or receipt["identity"]["started_unix"] != archive["started_unix"]
    ):
        raise LocalFailure("snapshot_record_mismatch")
    now = now_unix()
    check_snapshot_time(archive, settings, now)
    if receipt["identity"]["verified_unix"] > now:
        raise SnapshotRefusal("snapshot_time_invalid")
    rows = query_pbs_content(settings)
    observed = now_unix()
    check_snapshot_time(archive, settings, observed)
    if receipt["identity"]["verified_unix"] > observed:
        raise SnapshotRefusal("snapshot_time_invalid")
    pbs_state = evaluate_pbs_evidence(rows, settings, archive, observed)
    if pbs_state == "failed":
        raise SnapshotRefusal("snapshot_verification_failed")
    if pbs_state in {"pending", "missing"}:
        raise SnapshotRefusal("snapshot_not_verified")
    verify_status_for_state(conn, state)

    def verify_validator(payload, _outcome):
        return p_verified_payload(payload, pin)

    rpc_call(
        conn,
        "verify_pbs_continuity",
        operation_request_from_state(state),
        verify_validator,
        expected_pin=pin,
    )
    return pin


def cmd_snapshot_prepare(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            if session.snapshot_exists():
                raise LocalFailure("snapshot_present")
            binding = pbs_binding_from_settings(settings)
            result = fresh_prepare_locked(
                session, conn, inputs, pbs_binding=binding,
                prepared_stage="snapshot_prepared")
            return emit_prepare_result(result)
        check_state_inputs(state, inputs)
        if state.get("pbs") is not None:
            check_pbs_binding(state, settings)
        stage = state["stage"]
        if stage == "snapshot_pinned":
            raise LocalFailure("state_pinned")
        if stage == "prepare_waiting":
            return resume_snapshot_waiting(
                session, conn, state, settings,
                prepared_stage="snapshot_prepared", capture=False)
        if stage in {
            "opening", "preparing", "open_uncertain", "prepare_uncertain",
            "capture_intent", "capture_uncertain", "pinning", "pin_uncertain",
            "dispatch_intent", "handoff_dispatched",
        }:
            return emit_uncertain("state_uncertain")
        if stage in {"prepared", "snapshot_prepared"}:
            raise LocalFailure("state_prepared")
        if stage == "pending":
            raise LocalFailure("state_pending")
        if stage == "snapshot_failed":
            raise LocalFailure("state_failed")
        if stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        raise LocalFailure("state_terminal")


def cmd_snapshot_capture(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        if state.get("pbs") is not None:
            check_pbs_binding(state, settings)
        stage = state["stage"]
        if stage == "snapshot_pinned":
            raise LocalFailure("state_pinned")
        if stage == "prepared":
            raise LocalFailure("state_prepared")
        if stage == "snapshot_captured":
            return snapshot_continue_verify(session, conn, state, settings)
        if stage in {
            "opening", "preparing", "prepare_waiting", "open_uncertain",
            "prepare_uncertain", "capture_intent", "capture_uncertain",
            "pinning", "pin_uncertain", "dispatch_intent", "handoff_dispatched",
        }:
            return emit_uncertain("state_uncertain")
        if stage == "pending":
            raise LocalFailure("state_pending")
        if stage == "snapshot_failed":
            raise LocalFailure("state_failed")
        if stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        if stage != "snapshot_prepared":
            raise LocalFailure("state_terminal")
        try:
            verify_status_for_state(conn, state)
        except LocalFailure as err:
            if err.code == "status_phase_intent":
                return emit_uncertain("state_handoff_intent")
            raise
        except HubRefused as err:
            if err.code in HANDOFF_AMBIGUOUS_REFUSALS:
                return emit_uncertain(err.code)
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            return emit_uncertain(err.code)
        return capture_fresh_attempt(session, conn, state, settings)


def cmd_verify(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        if stage in {
            "aborting", "abort_refused", "abort_uncertain", "aborted_released",
            "aborted_blocked", "releasing", "released", "release_refused",
            "release_uncertain", "opening", "open_refused", "opened",
            "preparing", "prepare_waiting", "prepared", "pending",
            "prepare_refused", "prepare_uncertain", "snapshot_failed",
            "pin_refused", "dispatch_intent", "handoff_dispatched",
        }:
            raise LocalFailure("state_terminal")
        if stage in {"open_uncertain", "capture_intent", "capture_uncertain",
                     "pinning", "pin_uncertain"}:
            raise LocalFailure("state_uncertain")
        if stage != "snapshot_pinned":
            raise LocalFailure("state_not_pinned")
        check_pbs_binding(state, settings)
        try:
            managed_verify_checks(session, conn, state, settings)
        except ProbeFailure as err:
            return emit_uncertain(err.code)
        except SnapshotRefusal as err:
            return emit_refused(err.code)
        except HubRefused as err:
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            return emit_uncertain(err.code)
        return emit_snapshot_state("verified", state)


def cmd_handoff(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        try:
            state = session.load_state()
        except LocalFailure as err:
            if err.code == "state_phase_intent":
                return emit_uncertain("state_handoff_intent")
            raise
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        if stage in {"dispatch_intent", "handoff_dispatched"}:
            return emit_uncertain("state_handoff_intent")
        if stage in {
            "aborting", "abort_refused", "abort_uncertain", "aborted_released",
            "aborted_blocked", "releasing", "released", "release_refused",
            "release_uncertain", "opening", "open_refused", "opened",
            "preparing", "prepare_waiting", "prepared", "snapshot_prepared",
            "pending", "prepare_refused", "prepare_uncertain", "snapshot_failed",
            "pin_refused",
        }:
            raise LocalFailure("state_terminal")
        if stage in {"open_uncertain", "capture_intent", "capture_uncertain",
                     "pinning", "pin_uncertain"}:
            raise LocalFailure("state_uncertain")
        if stage != "snapshot_pinned":
            raise LocalFailure("state_not_pinned")
        check_pbs_binding(state, settings)
        try:
            pin = managed_verify_checks(session, conn, state, settings)
        except ProbeFailure as err:
            return emit_uncertain(err.code)
        except SnapshotRefusal as err:
            return emit_refused(err.code)
        except LocalFailure as err:
            if err.code == "status_phase_intent":
                return emit_uncertain("state_handoff_intent")
            raise
        except HubRefused as err:
            if err.code in HANDOFF_AMBIGUOUS_REFUSALS:
                return emit_uncertain(err.code)
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            return emit_uncertain(err.code)
        try:
            intent_state = transition(state, "dispatch_intent")
            session.save_state(intent_state)
        except Exception:
            return emit_uncertain("state_write_failed")

        def dispatch_validator(payload, _outcome):
            return p_verified_payload(payload, pin)

        try:
            try:
                rpc_call(
                    conn,
                    "dispatch_handoff",
                    operation_request_from_state(intent_state),
                    dispatch_validator,
                    expected_pin=pin,
                )
            except HubRefused as err:
                return emit_uncertain(err.code)
            except (HubUncertain, ResponseFailure) as err:
                return emit_uncertain(err.code)
            try:
                final_state = transition(intent_state, "handoff_dispatched")
                session.save_state(final_state)
            except LocalFailure:
                return emit_uncertain("state_write_failed")
            emit_lines("dispatched", [
                ("attempt_id", state["attempt_id"]),
                ("snapshot", state["snapshot"]["archive"]["volid"]),
            ])
            return 0
        except Exception:
            return emit_uncertain("state_write_failed")

def parse_rollback_args(args):
    outcome = args.outcome
    if outcome not in ("updated", "rolled_back"):
        raise LocalFailure("invalid_outcome")
    flags = {
        "record_id": args.rollback_record_id,
        "record_target": args.rollback_record_target,
        "record_previous": args.rollback_record_previous,
        "record_result": args.rollback_record_result,
        "record_phase": args.rollback_record_phase,
        "database_oid": args.rollback_database_oid,
    }
    supplied = [value for value in flags.values() if value not in (None, "")]
    if outcome == "updated":
        if supplied:
            raise LocalFailure("unexpected_rollback_evidence")
        return None
    if len(supplied) != len(flags):
        raise LocalFailure("incomplete_rollback_evidence")
    oid = flags["database_oid"]
    if type(oid) is not str or not oid.isascii() or not oid.isdigit() or len(oid) > 10:
        raise LocalFailure("invalid_rollback_evidence")
    value = dict(flags)
    value["database_oid"] = int(oid)
    try:
        return p_rollback_evidence(value)
    except ValueError:
        raise LocalFailure("invalid_rollback_evidence")


def reconcile_matches_state(saved, outcome, rollback):
    return (
        saved is not None
        and saved["outcome"] == outcome
        and saved["rollback"] == rollback
    )


def validate_reconcile_pin(session, state, settings):
    snapshot = state.get("snapshot")
    if snapshot is None or snapshot.get("archive") is None or snapshot.get("receipt") is None or snapshot.get("pin") is None:
        raise LocalFailure("state_corrupt")
    check_pbs_binding(state, settings)
    validate_snapshot_file(session, state)
    pin = snapshot["pin"]
    if (
        pin["binding"] != state["binding"]
        or pin["attempt_id"] != state["attempt_id"]
        or pin["issued_unix"] != state["attempt"]["issued_unix"]
        or pin["receipt"] != snapshot["receipt"]
    ):
        raise LocalFailure("state_corrupt")
    return pin


def check_reconcile_pre_status(status, state, outcome, rollback):
    round_no = state["operation"]["round"]
    binding = state["binding"]
    pin = state["snapshot"]["pin"]
    if status["maximum_round"] < round_no:
        raise LocalFailure("status_round_mismatch")
    last = status["last_aborted"]
    if last is not None and last["round"] >= round_no:
        raise LocalFailure("status_abort_conflict")
    terminal_match = False
    reconciled = status["last_reconciled"]
    if reconciled is not None:
        same_pin = (
            reconciled["binding"] == binding
            and reconciled["attempt_id"] == pin["attempt_id"]
            and reconciled["issued_unix"] == pin["issued_unix"]
            and reconciled["receipt"] == pin["receipt"]
        )
        if same_pin:
            if reconciled["outcome"] != outcome or reconciled.get("rollback") != rollback:
                raise LocalFailure("reconcile_history_conflict")
            terminal_match = True
        elif reconciled["binding"]["round"] >= round_no:
            raise LocalFailure("reconcile_history_conflict")
    active = status["active"]
    if active is not None:
        if terminal_match:
            raise LocalFailure("reconcile_history_conflict")
        if active["binding"] != binding:
            raise LocalFailure("status_binding_mismatch")
        if active["attempt_id"] != state["attempt_id"]:
            raise LocalFailure("status_attempt_mismatch")
        if active["phase"] != "handoff_intent":
            raise LocalFailure("status_phase_mismatch")
        return terminal_match
    if terminal_match:
        return terminal_match
    raise LocalFailure("status_no_active_operation")


def verify_reconciled_status(status, state, outcome, rollback):
    binding = state["binding"]
    pin = state["snapshot"]["pin"]
    if status["active"] is not None:
        raise ResponseFailure("reconcile_conflict")
    reconciled = status["last_reconciled"]
    if reconciled is None:
        raise ResponseFailure("reconcile_conflict")
    if (
        reconciled["binding"] != binding
        or reconciled["attempt_id"] != pin["attempt_id"]
        or reconciled["issued_unix"] != pin["issued_unix"]
        or reconciled["receipt"] != pin["receipt"]
        or reconciled["outcome"] != outcome
        or reconciled.get("rollback") != rollback
    ):
        raise ResponseFailure("reconcile_conflict")


def emit_reconciled(outcome):
    emit_lines("reconciled", [("update_outcome", outcome), ("released", "yes")])
    return 0


def cmd_reconcile(conn, args):
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    rollback = parse_rollback_args(args)
    outcome = args.outcome
    wire_reconcile = {"outcome": outcome}
    if rollback is not None:
        wire_reconcile["rollback"] = rollback
    with Session(args.session_dir) as session:
        try:
            state = session.load_state()
        except LocalFailure as err:
            if err.code == "state_phase_intent":
                return emit_uncertain("state_handoff_intent")
            raise
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        terminal = stage in {"reconciled_updated", "reconciled_rolled_back"}
        fence = args.rollback_terminal_fence
        digest = args.rollback_evidence_sha256
        if digest and (rollback is None or not valid_hex(digest, 64)):
            raise LocalFailure("invalid_rollback_evidence")
        if fence and (not digest or stage not in {
            "reconcile_intent", "reconcile_uncertain", "reconciled_rolled_back",
        }):
            raise LocalFailure("state_reconcile_mismatch")
        if stage == "dispatch_intent":
            return emit_uncertain("state_uncertain")
        if stage == "handoff_dispatched":
            pass
        elif terminal or stage in {
            "reconcile_intent", "reconcile_waiting", "reconcile_refused",
            "reconcile_uncertain",
        }:
            if not reconcile_matches_state(state["reconcile"], outcome, rollback):
                raise LocalFailure("state_reconcile_mismatch")
        elif stage in {
            "opening", "open_uncertain", "preparing", "prepare_uncertain",
            "capturing", "capture_intent", "capture_uncertain", "pinning",
            "pin_uncertain",
        }:
            return emit_uncertain("state_uncertain")
        else:
            raise LocalFailure("state_terminal")
        pin = validate_reconcile_pin(session, state, settings)
        # В запрос хабу входят только поля протокола. Локально связываем
        # намерение также со всей записью отката, окном и точной квитанцией.
        extra = {}
        if digest:
            body = json.dumps([digest, pin], sort_keys=True, separators=(",", ":"))
            extra["evidence_sha256"] = hashlib.sha256(body.encode()).hexdigest()
        if state["reconcile"] is not None and (
            state["reconcile"].get("evidence_sha256") != extra.get("evidence_sha256")
        ):
            raise LocalFailure("state_reconcile_mismatch")
        if fence:
            fields = ("installation_id", "round", "operation_id", "coordinator_id",
                      "coordinator_generation", "carrier_id", "restore_generation", "scope_digest")
            if fence != "|".join(str(pin["binding"][key]) for key in fields):
                raise LocalFailure("rollback_fence_mismatch")
        elif terminal:
            if digest:
                raise LocalFailure("rollback_fence_missing")
            return emit_reconciled(outcome)
        try:
            status = call_status(conn, state["installation_id"], state["restore_generation"])
            history_match = check_reconcile_pre_status(status, state, outcome, rollback)
            if fence and not history_match:
                raise LocalFailure("reconcile_history_conflict")
            if terminal:
                return emit_reconciled(outcome)
        except (HubRefused, HubUncertain, ResponseFailure) as err:
            return emit_hub_failure(err)
        except LocalFailure as err:
            if err.code.startswith("status_") or err.code.startswith("reconcile_"):
                raise
            raise
        initial = {
            **extra,
            "outcome": outcome,
            "rollback": rollback,
            "released": None,
            "blockers": [],
        }
        if stage != "reconcile_intent":
            try:
                state = transition(state, "reconcile_intent", reconcile=initial, refusal_code=None)
                session.save_state(state)
            except LocalFailure:
                return emit_uncertain("state_write_failed")
        else:
            initial = state["reconcile"]

        def validator(payload, _outcome):
            return p_reconciled_payload(payload, outcome)

        try:
            result = rpc_call(
                conn,
                "reconcile_handoff",
                operation_request_from_state(state),
                validator,
                expected_pin=pin,
                reconcile=wire_reconcile,
            )
        except HubRefused as err:
            new_state = transition(state, "reconcile_refused", refusal_code=err.code)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            new_state = transition(
                state, "reconcile_uncertain", refusal_code=None,
                reconcile={**extra, "outcome": outcome, "rollback": rollback,
                           "released": None, "blockers": []},
            )
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain(err.code)
        if not result["released"]:
            saved = {
                **extra,
                "outcome": outcome,
                "rollback": rollback,
                "released": False,
                "blockers": result["blockers"],
            }
            new_state = transition(state, "reconcile_waiting", reconcile=saved)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            emit_lines("waiting", [
                ("reconcile_outcome", outcome),
                ("released", "no"),
                ("blockers", ",".join(result["blockers"])),
            ])
            return 3
        try:
            after = call_status(conn, state["installation_id"], state["restore_generation"])
            verify_reconciled_status(after, state, outcome, rollback)
        except (HubRefused, HubUncertain, ResponseFailure) as err:
            saved = {
                **extra,
                "outcome": outcome,
                "rollback": rollback,
                "released": None,
                "blockers": [],
            }
            new_state = transition(
                state, "reconcile_uncertain", refusal_code=None, reconcile=saved
            )
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain(err.code)
        final_state = "reconciled_updated" if outcome == "updated" else "reconciled_rolled_back"
        saved = {
            **extra,
            "outcome": outcome,
            "rollback": rollback,
            "released": True,
            "blockers": [],
        }
        try:
            new_state = transition(state, final_state, reconcile=saved)
            session.save_state(new_state)
        except LocalFailure:
            return emit_uncertain("state_write_failed")
        return emit_reconciled(outcome)


def cmd_check_reconciled(conn, args):
    del conn
    inputs = parse_prepare_inputs(args)
    settings = parse_pbs_settings(args)
    with Session(args.session_dir) as session:
        try:
            state = session.load_state()
        except LocalFailure as err:
            if err.code == "state_phase_intent":
                return emit_refused("coordinator_reconcile_not_allowed")
            raise
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        if stage == "reconciled_rolled_back":
            return emit_refused("maintenance_reconcile_conflict")
        if stage != "reconciled_updated":
            return emit_refused("coordinator_reconcile_not_allowed")
        reconcile = state["reconcile"]
        if (
            reconcile is None
            or reconcile["outcome"] != "updated"
            or reconcile["rollback"] is not None
            or reconcile["released"] is not True
            or reconcile["blockers"]
        ):
            raise LocalFailure("state_corrupt")
        validate_reconcile_pin(session, state, settings)
        return emit_reconciled("updated")


def cmd_abort(conn, args):
    inputs = parse_prepare_inputs(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        safe_stages = {
            "opened", "preparing", "prepare_waiting", "prepared",
            "snapshot_prepared", "pending", "prepare_uncertain", "snapshot_captured",
            "snapshot_failed", "snapshot_pinned", "pin_refused", "pin_uncertain",
        }
        if stage in {"aborting", "abort_uncertain", "capture_intent",
                     "capture_uncertain", "pinning"}:
            return emit_uncertain("state_uncertain")
        if stage in {"opening", "open_uncertain"}:
            raise LocalFailure("state_uncertain")
        if stage in safe_stages:
            pass
        elif stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        elif stage in {"aborted_released", "aborted_blocked", "releasing", "released",
                       "release_refused", "release_uncertain"}:
            raise LocalFailure("state_terminal")
        else:
            raise LocalFailure("state_terminal")
        if state["binding"] is None or state["phase"] not in {"bound", "pbs_pending", "pbs_verified"}:
            raise LocalFailure("state_phase_intent")
        try:
            verify_status_for_state(conn, state)
        except (HubRefused, HubUncertain, ResponseFailure) as err:
            return emit_hub_failure(err)
        operation = operation_request_from_state(state)
        expected_binding = state["binding"]

        def abort_validator(payload, _outcome):
            return p_aborted_payload(payload, expected_binding)

        aborting = transition(state, "aborting")
        session.save_state(aborting)
        try:
            result = rpc_call(conn, "abort", operation, abort_validator)
        except HubRefused as err:
            new_state = transition(aborting, "abort_refused", refusal_code=err.code)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            new_state = transition(aborting, "abort_uncertain", refusal_code=None)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain(err.code)
        if result["released"]:
            new_state = transition(
                aborting, "aborted_released", abort=result, refusal_code=None
            )
        else:
            new_state = transition(
                aborting, "aborted_blocked", abort=result, refusal_code=None
            )
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        if result["released"]:
            emit_lines("aborted", [("released", "yes")])
            return 0
        emit_lines("aborted", [
            ("released", "no"),
            ("blockers", ",".join(result["blockers"])),
        ])
        return 3


def cmd_release(conn, args):
    inputs = parse_prepare_inputs(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        if stage in {"releasing", "release_uncertain"}:
            return emit_uncertain("state_uncertain")
        if stage in {"aborting", "abort_uncertain"}:
            raise LocalFailure("state_terminal")
        if stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        if stage != "aborted_blocked":
            raise LocalFailure("state_terminal")
        try:
            status = call_status(
                conn, inputs["installation_id"], inputs["restore_generation"]
            )
        except (HubRefused, HubUncertain, ResponseFailure) as err:
            return emit_hub_failure(err)
        if status["active"] is not None:
            raise LocalFailure("release_active_operation")
        if status["last_aborted"] != state["binding"]:
            raise LocalFailure("release_not_aborted")
        operation = operation_request_from_state(state)

        def release_validator(payload, _outcome):
            if type(payload) is not dict or set(payload.keys()) != RESULT_KEYS:
                raise ValueError("release")
            return p_result(payload)

        releasing = transition(state, "releasing")
        session.save_state(releasing)
        try:
            result = rpc_call(conn, "release_after_abort", operation, release_validator)
        except HubRefused as err:
            new_state = transition(releasing, "release_refused", refusal_code=err.code)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            new_state = transition(releasing, "release_uncertain", refusal_code=None)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain(err.code)
        if result["released"]:
            new_state = transition(
                releasing, "released", release=result, refusal_code=None
            )
        else:
            new_state = transition(
                releasing, "aborted_blocked", release=result, refusal_code=None
            )
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        if result["released"]:
            emit_lines("released", [("released", "yes")])
            return 0
        emit_lines("release", [
            ("released", "no"),
            ("blockers", ",".join(result["blockers"])),
        ])
        return 3




class SafeArgumentParser(argparse.ArgumentParser):
    def error(self, message):
        raise LocalFailure("usage_error")


def build_parser():
    parser = SafeArgumentParser(prog="installer-maintenance.py")
    sub = parser.add_subparsers(
        dest="command", required=True, parser_class=SafeArgumentParser
    )
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--hub-ssh", required=True)
    common.add_argument("--compose", required=True)
    common.add_argument("--config", required=True)
    common.add_argument("--installation-id", required=True)
    common.add_argument("--restore-generation", required=True)

    status = sub.add_parser("status", parents=[common])
    status.set_defaults(handler=cmd_status)

    for name, handler in (("prepare", cmd_prepare), ("abort", cmd_abort), ("release", cmd_release)):
        command = sub.add_parser(name, parents=[common])
        command.add_argument("--session-dir", required=True)
        command.add_argument("--carrier-id", required=True)
        command.add_argument("--version", required=True)
        command.add_argument("--build-identity", required=True)
        command.set_defaults(handler=handler)
    for name, handler in (
        ("snapshot", cmd_snapshot), ("snapshot-prepare", cmd_snapshot_prepare),
        ("snapshot-capture", cmd_snapshot_capture), ("verify", cmd_verify),
        ("handoff", cmd_handoff),
    ):
        command = sub.add_parser(name, parents=[common])
        command.add_argument("--session-dir", required=True)
        command.add_argument("--carrier-id", required=True)
        command.add_argument("--version", required=True)
        command.add_argument("--build-identity", required=True)
        command.add_argument("--proxmox-ssh", required=True)
        command.add_argument("--proxmox-node", required=True)
        command.add_argument("--ct-id", required=True)
        command.add_argument("--pbs-storage", required=True)
        command.add_argument("--max-age-hours", required=True)
        command.add_argument("--snapshot-wait-seconds", required=True)
        command.add_argument("--snapshot-poll-seconds", required=True)
        command.set_defaults(handler=handler)
    for name, handler in (("reconcile", cmd_reconcile), ("check-reconciled", cmd_check_reconciled)):
        command = sub.add_parser(name, parents=[common])
        command.add_argument("--session-dir", required=True)
        command.add_argument("--carrier-id", required=True)
        command.add_argument("--version", required=True)
        command.add_argument("--build-identity", required=True)
        command.add_argument("--proxmox-ssh", required=True)
        command.add_argument("--proxmox-node", required=True)
        command.add_argument("--ct-id", required=True)
        command.add_argument("--pbs-storage", required=True)
        command.add_argument("--max-age-hours", required=True)
        command.add_argument("--snapshot-wait-seconds", required=True)
        command.add_argument("--snapshot-poll-seconds", required=True)
        if name == "reconcile":
            command.add_argument("--outcome", required=True)
            for flag in (
                "rollback-record-id", "rollback-record-target", "rollback-record-previous",
                "rollback-record-result", "rollback-record-phase", "rollback-database-oid",
                "rollback-evidence-sha256", "rollback-terminal-fence",
            ):
                command.add_argument("--" + flag, default="")
        command.set_defaults(handler=handler)
    return parser


def main(argv=None):
    try:
        parser = build_parser()
        args = parser.parse_args(argv)
        conn = parse_connection(args)
        return args.handler(conn, args)
    except LocalFailure as err:
        print("error: " + err.code, file=sys.stderr)
        return 2
    except Exception:
        print("error: internal_error", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
