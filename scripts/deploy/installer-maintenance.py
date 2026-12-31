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
  prepare, abort, release:
    --session-dir DIR     частный каталог сеанса (0700, владелец euid), вне
                          откатываемого состояния хаба
    --installation-id UUID --restore-generation UUID
    --carrier-id UUID --version X.Y.Z --build-identity <40 hex>
  Все UUID — канонические строчные, не nil. Версия и полная сборка сверяются
  без нормализации. Каталог сеанса должен быть создан вызывающим заранее.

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

Ручная сверка (manual reconciliation): этапы opening/preparing/aborting/releasing
и uncertain-записи (open_uncertain, prepare_uncertain, abort_uncertain,
release_uncertain), оставшиеся после обрыва или негодного ответа, helper не
повторяет и не отменяет сам. Свежий prepared сохраняется до вывода, поэтому
обрыв после записи до получения stdout тоже не повторяется. Оператор обязан
внешне сверить состояние хаба и внешнюю запись операции (без доверия одному
status), сохранить исходный файл сеанса как свидетельство и только после
подтверждённой сверки использовать новый каталог сеанса. Удалять или править
запись сеанса вручную нельзя.

Контракт следующего шага: после outcome=prepared вызывающий использует
attempt_id/issued_unix из этого единственного вывода для PBS; позднее
свидетельство PBS записывается отдельно. Повторный prepare, pending,
pbs_pending/pbs_verified, handoff_intent и потерянный ответ не дают нового
разрешения на резервную копию или передачу. dispatch_handoff и verify в этом
helper не вызываются.
"""
import argparse
import errno
import fcntl
import hashlib
import json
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

I64_MAX = 9_223_372_036_854_775_807
MAX_UNIX = 9_999_999_999
NIL_UUID = "00000000-0000-0000-0000-000000000000"
UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
HOST_RE = re.compile(r"[A-Za-z0-9._@:%\[\]-]+")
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
}
TRANSITIONS = {
    "opening": {"opened", "open_refused", "open_uncertain"},
    "opened": {"preparing", "aborting"},
    "preparing": {"prepare_waiting", "prepared", "pending", "prepare_refused",
                  "prepare_uncertain", "aborting"},
    "prepare_waiting": {"preparing", "aborting"},
    "prepared": {"aborting"},
    "pending": {"aborting"},
    "prepare_uncertain": {"aborting"},
    "aborting": {"aborted_released", "aborted_blocked", "abort_refused", "abort_uncertain"},
    "aborted_blocked": {"releasing"},
    "releasing": {"released", "aborted_blocked", "release_refused", "release_uncertain"},
}
REFUSAL_STAGES = {"open_refused", "prepare_refused", "abort_refused", "release_refused"}

STATE_KEYS = {
    "format", "installation_id", "restore_generation", "carrier_id", "target",
    "operation", "stage", "phase", "binding", "attempt_id", "attempt",
    "waiting_blockers", "abort", "release", "refusal_code", "history",
}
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


def p_status_payload(value):
    if type(value) is not dict:
        raise ValueError("status")
    expected = {"installation_id", "restore_generation", "maximum_round", "active", "last_aborted"}
    if set(value.keys()) != expected:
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
        elif last["round"] != maximum:
            raise ValueError("last round")
    if active is None and last is None and maximum != 0:
        raise ValueError("maximum")
    return {
        "installation_id": installation,
        "restore_generation": restore,
        "maximum_round": maximum,
        "active": active,
        "last_aborted": last,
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


def rpc_call(conn, command, operation, validator):
    request_id = str(uuid.uuid4())
    request = {"version": PROTOCOL_VERSION, "request_id": request_id, "command": command}
    if operation is not None:
        request["operation"] = operation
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
        "abort": {"aborted"},
        "release_after_abort": {"release_result"},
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
    elif outcome in ("aborted", "release_result") and payload.get("released") is False:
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
    if type(value) is not dict or set(value.keys()) != STATE_KEYS:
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
            if phase == "pbs_verified":
                raise LocalFailure("state_corrupt")
        else:
            phase = None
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
            phase, binding, attempt_id, attempt, waiting, abort, release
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
    elif stage == "prepared":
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

    if attempt is not None:
        need(stage in {
            "prepared", "aborting", "aborted_released", "aborted_blocked",
            "abort_refused", "abort_uncertain", "releasing", "released",
            "release_refused", "release_uncertain",
        })
        if binding is None or attempt["binding"] != binding:
            raise LocalFailure("state_corrupt")

    has_prepared = "prepared" in history
    has_pending = "pending" in history
    if phase is None:
        need(not has_prepared and not has_pending)
        need(attempt_id is None and attempt is None)
    elif phase == "bound":
        need(attempt_id is None and attempt is None)
        need(not has_prepared and not has_pending)
    elif phase == "pbs_pending":
        need(attempt_id is not None)
        need(has_prepared != has_pending)
        if has_prepared:
            need(attempt is not None)
        else:
            need(attempt is None)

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


def make_opening_state(inputs, round_no):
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


def do_prepare_step(session, conn, state):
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
            return emit_uncertain("state_write_failed")
        return emit_refused(err.code)
    except (HubUncertain, ResponseFailure) as err:
        new_state = transition(preparing, "prepare_uncertain", refusal_code=None)
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        return emit_uncertain(err.code)

    kind, data = result
    if kind == "prepared":
        attempt = data
        new_state = transition(
            preparing,
            "prepared",
            phase="pbs_pending",
            attempt_id=attempt["attempt_id"],
            attempt=attempt,
            refusal_code=None,
        )
        if not save_after_rpc(session, new_state):
            return emit_uncertain("state_write_failed")
        emit_lines("prepared", [
            ("attempt_id", attempt["attempt_id"]),
            ("issued_unix", attempt["issued_unix"]),
        ])
        return 0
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
            return emit_uncertain("state_write_failed")
        emit_lines("pending")
        return 3
    blockers = data
    new_state = transition(
        preparing,
        "prepare_waiting",
        waiting_blockers=blockers,
        refusal_code=None,
    )
    if not save_after_rpc(session, new_state):
        return emit_uncertain("state_write_failed")
    emit_lines("waiting", [("blockers", ",".join(blockers))])
    return 3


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
                return do_prepare_step(session, conn, state)
            if stage in {"opening", "preparing", "open_uncertain", "prepare_uncertain"}:
                return emit_uncertain("state_uncertain")
            if stage == "prepared":
                raise LocalFailure("state_prepared")
            if stage == "pending":
                raise LocalFailure("state_pending")
            if stage in REFUSAL_STAGES:
                raise LocalFailure("state_refused")
            raise LocalFailure("state_terminal")

        try:
            status = call_status(
                conn, inputs["installation_id"], inputs["restore_generation"]
            )
        except (HubRefused, HubUncertain, ResponseFailure) as err:
            return emit_hub_failure(err)
        if status["active"] is not None:
            raise LocalFailure("status_active_operation")
        maximum = status["maximum_round"]
        if maximum >= I64_MAX:
            raise LocalFailure("round_overflow")
        state = make_opening_state(inputs, maximum + 1)
        session.save_state(state)
        operation = operation_request_from_state(state)

        def open_validator(payload, _outcome):
            return p_opened_payload(payload, operation)

        try:
            opened = rpc_call(conn, "open", operation, open_validator)
        except HubRefused as err:
            new_state = transition(state, "open_refused", refusal_code=err.code)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_refused(err.code)
        except (HubUncertain, ResponseFailure) as err:
            new_state = transition(state, "open_uncertain", refusal_code=None)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain(err.code)
        if (
            opened["replayed"] is not False
            or opened["phase"] != "bound"
            or opened["attempt_id"] is not None
        ):
            new_state = transition(state, "open_uncertain", refusal_code=None)
            if not save_after_rpc(session, new_state):
                return emit_uncertain("state_write_failed")
            return emit_uncertain("response_mismatch")
        opened_state = transition(
            state,
            "opened",
            phase="bound",
            binding=opened["binding"],
            attempt_id=None,
            refusal_code=None,
        )
        if not save_after_rpc(session, opened_state):
            return emit_uncertain("state_write_failed")
        return do_prepare_step(session, conn, opened_state)


def cmd_abort(conn, args):
    inputs = parse_prepare_inputs(args)
    with Session(args.session_dir) as session:
        state = session.load_state()
        if state is None:
            raise LocalFailure("state_missing")
        check_state_inputs(state, inputs)
        stage = state["stage"]
        if stage in {"aborting", "abort_uncertain"}:
            return emit_uncertain("state_uncertain")
        if stage in {"opening", "open_uncertain"}:
            raise LocalFailure("state_uncertain")
        if stage in REFUSAL_STAGES:
            raise LocalFailure("state_refused")
        if stage in {"aborted_released", "aborted_blocked", "releasing", "released",
                     "release_refused", "release_uncertain"}:
            raise LocalFailure("state_terminal")
        if stage not in {"opened", "preparing", "prepare_waiting", "prepared",
                         "pending", "prepare_uncertain"}:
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
