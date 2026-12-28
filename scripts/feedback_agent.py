#!/usr/bin/env python3
"""Autonomous feedback intake and fix worker for Scoreline.

Watches `service-data/feedback/` for newly filed issue reports and feature
requests, screens every one for validity and product scope with an OpenCode
agent, queues accepted work, and runs one autonomous implementation session
at a time.

Behaviour:
  * Existing reports are baselined (ignored) on first run so historical
    feedback is not replayed; new reports are queued automatically. Use
    `enqueue <id>` to put an older report on the queue deliberately.
  * New reports arriving while an item is being worked on are picked up by
    the watcher thread, persisted into the wait list, and processed FIFO
    after the active item finishes.
  * If the model provider runs out of credits (or returns a quota / rate
    limit error), the active item and every queued item wait in
    `needs_credits_*` states while the worker probes again every
    SCORELINE_AGENT_CREDIT_RETRY_SECS (default 300 s) until a credit refresh
    succeeds. Interrupted OpenCode sessions are resumed, not restarted.
  * State and transcripts live under service-data/feedback-agent/:
      state.json                  queue, active item, credit wait, outcomes
      logs/<feedback-id>/         OpenCode JSON event and stderr logs
      verdicts/, results/         structured decisions/results from agents

Commands:
  feedback_agent.py run [--once]     run the daemon (default subcommand)
  feedback_agent.py status [--json]  print the current queue and wait list
  feedback_agent.py init             baseline all existing reports as seen
  feedback_agent.py enqueue <id>     (re)queue an existing report by id
"""

from __future__ import annotations

import argparse
import copy
import datetime as dt
import fcntl
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from urllib.parse import urlparse

REPO_DIR = Path(__file__).resolve().parent.parent

# Run states.
QUEUED_SCREEN = "queued_screen"
SCREENING = "screening"
QUEUED_WORK = "queued_work"
WORKING = "working"
NEEDS_CREDITS_SCREEN = "needs_credits_screen"
NEEDS_CREDITS_WORK = "needs_credits_work"
NEEDS_INFO = "needs_info"
DECLINED = "declined"
DONE = "done"
FAILED = "failed"
LEGACY = "legacy"

RUNNABLE_STATES = {
    QUEUED_SCREEN,
    NEEDS_CREDITS_SCREEN,
    QUEUED_WORK,
    NEEDS_CREDITS_WORK,
}
WAITING_STATES = RUNNABLE_STATES | {SCREENING, WORKING}
FINAL_STATES = {NEEDS_INFO, DECLINED, DONE, FAILED, LEGACY}

FEEDBACK_STATUSES = {"open", "reviewed", "planned", "declined", "fixed", "failed"}
ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")

# Provider error classification. Only error payloads/stderr are searched,
# never ordinary agent prose, so a report about "credits" cannot trigger a
# false wait.
CREDIT_PATTERNS = [
    r"insufficient (usd|diem|credit|credits|balance|funds|quota)",
    r"add credits",
    r"credit balance",
    r"out of credits",
    r"no credits",
    r"quota exceeded",
    r"spend limit",
    r"usage limit reached",
    r"free usage limit",
    r"payment required",
    r"\b402\b",
    r"billing",
]
RATE_LIMIT_PATTERNS = [
    r"rate limit",
    r"too many requests",
    r"\b429\b",
    r"overloaded",
    r"retry after",
]

STATE_LABELS = {
    QUEUED_SCREEN: "waiting to be screened",
    SCREENING: "screening",
    QUEUED_WORK: "waiting to be worked on",
    WORKING: "being worked on",
    NEEDS_CREDITS_SCREEN: "waiting for credits to screen",
    NEEDS_CREDITS_WORK: "waiting for credits to resume work",
    NEEDS_INFO: "needs more information",
    DECLINED: "declined",
    DONE: "done",
    FAILED: "failed (needs manual review)",
    LEGACY: "pre-existing (skipped)",
}

# Set by the process wrapper so one running subprocess can be stopped safely.
STOP_EVENT = threading.Event()
WAKE_EVENT = threading.Event()
ACTIVE_PROC_LOCK = threading.Lock()
ACTIVE_PROC: subprocess.Popen[str] | None = None


def iso_now() -> str:
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def iso_epoch(seconds: float) -> str:
    return dt.datetime.fromtimestamp(seconds, dt.timezone.utc).isoformat(timespec="seconds")


def parse_iso(value: str | None) -> float:
    if not value:
        return 0.0
    try:
        text = value.replace("Z", "+00:00")
        stamp = dt.datetime.fromisoformat(text)
        if stamp.tzinfo is None:
            stamp = stamp.replace(tzinfo=dt.timezone.utc)
        return stamp.timestamp()
    except ValueError:
        return 0.0


def log(message: str) -> None:
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    print(f"{stamp} [feedback-agent] {message}", flush=True)


def load_dotenv(path: Path) -> None:
    """Load simple KEY=VALUE lines from .env without overriding real env."""
    if not path.exists():
        return
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return
    for raw in lines:
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        if line.startswith("export "):
            line = line[len("export ") :].strip()
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1]
        if key and key not in os.environ:
            os.environ[key] = value


def env_int(name: str, default: int) -> int:
    try:
        value = os.environ.get(name)
        return int(value) if value not in (None, "") else default
    except ValueError:
        return default


def env_float(name: str, default: float) -> float:
    try:
        value = os.environ.get(name)
        return float(value) if value not in (None, "") else default
    except ValueError:
        return default


def env_bool(name: str, default: bool) -> bool:
    value = os.environ.get(name)
    if value is None or value == "":
        return default
    return value.strip().lower() not in {"0", "false", "no", "off"}


class Config:
    def __init__(self, args: argparse.Namespace) -> None:
        self.data_dir = Path(
            os.environ.get("SCORELINE_DATA_DIR", str(REPO_DIR / "service-data"))
        ).expanduser()
        if not self.data_dir.is_absolute():
            self.data_dir = (REPO_DIR / self.data_dir).resolve()
        default_feedback = self.data_dir / "feedback"
        default_state = self.data_dir / "feedback-agent"
        self.feedback_dir = Path(
            getattr(args, "feedback_dir", None) or default_feedback
        ).expanduser().resolve()
        self.state_dir = Path(
            getattr(args, "state_dir", None)
            or os.environ.get("SCORELINE_AGENT_STATE_DIR", str(default_state))
        ).expanduser().resolve()
        self.state_path = self.state_dir / "state.json"
        self.logs_dir = self.state_dir / "logs"
        self.verdicts_dir = self.state_dir / "verdicts"
        self.results_dir = self.state_dir / "results"
        self.enqueue_dir = self.state_dir / "enqueue"
        self.lock_path = self.state_dir / "agent.lock"

        self.model = (
            getattr(args, "model", None)
            or os.environ.get("SCORELINE_AGENT_MODEL", "venice/deepseek-v4-1-flash-1214")
        )
        self.opencode = (
            getattr(args, "opencode", None)
            or os.environ.get("SCORELINE_AGENT_OPENCODE_BIN", "opencode")
        )
        self.poll_secs = max(0.5, env_float("SCORELINE_AGENT_POLL_SECS", 2.0))
        self.credit_retry_secs = max(
            1.0, env_float("SCORELINE_AGENT_CREDIT_RETRY_SECS", 300.0)
        )
        self.screen_timeout_secs = max(
            30, env_int("SCORELINE_AGENT_SCREEN_TIMEOUT_SECS", 900)
        )
        self.work_timeout_secs = max(
            60, env_int("SCORELINE_AGENT_WORK_TIMEOUT_SECS", 7200)
        )
        self.max_attempts = max(1, env_int("SCORELINE_AGENT_MAX_ATTEMPTS", 3))
        self.retry_backoff_secs = max(
            1, env_int("SCORELINE_AGENT_RETRY_BACKOFF_SECS", 60)
        )
        self.deploy = env_bool("SCORELINE_AGENT_DEPLOY", True)
        self.app_url = (
            os.environ.get("SCORELINE_APP_URL") or "http://127.0.0.1:8080"
        ).rstrip("/")
        self.skip_db = env_bool("SCORELINE_AGENT_SKIP_DB", False)
        self.db_container = os.environ.get("SCORELINE_AGENT_DB_CONTAINER", "scoreline-pg")
        db_url = os.environ.get("SCORELINE_DATABASE_URL", "")
        parsed = urlparse(db_url) if db_url else None
        self.db_user = (
            os.environ.get("POSTGRES_USER")
            or (parsed.username if parsed and parsed.username else "scoreline")
        )
        self.db_name = (
            os.environ.get("POSTGRES_DB")
            or (
                parsed.path.lstrip("/")
                if parsed and parsed.path and parsed.path != "/"
                else "scoreline"
            )
        )


# ---------------------------------------------------------------------------
# State persistence


def new_state() -> dict:
    now = iso_now()
    return {
        "schema": 1,
        "created_at": now,
        "updated_at": now,
        "credit_blocked": None,
        "items": {},
    }


def make_item(meta: dict, state_name: str) -> dict:
    now = iso_now()
    return {
        "id": meta["id"],
        "created_at": meta.get("created_at") or now,
        "kind": meta.get("kind") or "issue",
        "title": meta.get("title") or "",
        "description": (meta.get("description") or "")[:1500],
        "report_dir": meta.get("dir") or "",
        "state": state_name,
        "queued_at": now,
        "updated_at": now,
        "attempts_screen": 0,
        "attempts_work": 0,
        "session_screen": None,
        "session_work": None,
        "decision": None,
        "result": None,
        "last_error": None,
        "last_event": None,
        "not_before": 0,
        "desired_status": None,
        "db_status": None,
        "work_start_head": None,
        "last_log": None,
        "history": [],
    }


def note(item: dict, event: str, detail: str = "") -> None:
    item["updated_at"] = iso_now()
    item["last_event"] = event
    if detail:
        item["last_error"] = detail if event in {"error", "retry", "blocked"} else item["last_error"]
    entry = {"at": iso_now(), "event": event}
    if detail:
        entry["detail"] = detail[:500]
    history = item.setdefault("history", [])
    history.append(entry)
    if len(history) > 25:
        del history[:-25]


class StateStore:
    """Thread-safe JSON state store with atomic replacement."""

    def __init__(self, cfg: Config) -> None:
        self.cfg = cfg
        self.lock = threading.RLock()
        self.was_new = not cfg.state_path.exists()
        if cfg.state_path.exists():
            try:
                self.state = json.loads(cfg.state_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError) as error:
                log(f"state file unreadable ({error}); starting a fresh state")
                self.state = new_state()
                self.was_new = True
        else:
            self.state = new_state()
        self.state.setdefault("schema", 1)
        self.state.setdefault("items", {})
        self.state.setdefault("credit_blocked", None)
        self._recover_inflight()
        self._save()

    def _recover_inflight(self) -> None:
        changed = False
        for item in self.state["items"].values():
            if item.get("state") == SCREENING:
                item["state"] = QUEUED_SCREEN
                note(item, "recovered", "screening interrupted by worker stop")
                changed = True
            elif item.get("state") == WORKING:
                item["state"] = QUEUED_WORK
                note(item, "recovered", "work interrupted by worker stop")
                changed = True
        if changed:
            self.state["updated_at"] = iso_now()

    def _save(self) -> None:
        self.cfg.state_dir.mkdir(parents=True, exist_ok=True)
        payload = json.dumps(self.state, indent=2, ensure_ascii=False) + "\n"
        tmp = self.cfg.state_path.with_name(
            f".state.{os.getpid()}.{threading.get_ident()}.tmp"
        )
        tmp.write_text(payload, encoding="utf-8")
        os.replace(tmp, self.cfg.state_path)

    def mutate(self, fn):
        with self.lock:
            result = fn(self.state)
            self.state["updated_at"] = iso_now()
            self._save()
            return result

    def snapshot(self) -> dict:
        with self.lock:
            return copy.deepcopy(self.state)


# ---------------------------------------------------------------------------
# Feedback discovery


def read_report_meta(directory: Path) -> dict | None:
    report_path = directory / "report.json"
    if not report_path.exists():
        return None
    try:
        data = json.loads(report_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        log(f"could not read {report_path}: {error}")
        return None
    if not isinstance(data, dict):
        return None
    report_id = str(data.get("id") or directory.name)
    if not ID_RE.fullmatch(report_id):
        log(f"ignoring report with unsafe id {report_id!r} in {directory}")
        return None
    source = data.get("source") if isinstance(data.get("source"), dict) else {}
    return {
        "id": report_id,
        "created_at": data.get("created_at"),
        "kind": data.get("kind") or "issue",
        "title": data.get("title") or "",
        "description": data.get("description") or "",
        "dir": str(directory),
        "project_id": source.get("project_id"),
    }


def discover_feedback(cfg: Config, store: StateStore, baseline: bool = False) -> list[str]:
    """Add unseen reports to the state (baseline=legacy, or queued_screen)."""
    added: list[str] = []
    if not cfg.feedback_dir.exists():
        return added

    known = set(store.snapshot()["items"].keys())
    unknown: list[dict] = []
    try:
        entries = sorted(cfg.feedback_dir.iterdir(), key=lambda p: p.name)
    except OSError as error:
        log(f"cannot list {cfg.feedback_dir}: {error}")
        return added
    for directory in entries:
        if not directory.is_dir() or directory.name in known:
            continue
        if not (directory / "report.json").exists():
            continue
        meta = read_report_meta(directory)
        if meta:
            unknown.append(meta)

    if unknown:

        def add_all(state: dict) -> list[tuple[dict, str]]:
            out = []
            for meta in unknown:
                if meta["id"] in state["items"]:
                    continue
                state_name = LEGACY if baseline else QUEUED_SCREEN
                item = make_item(meta, state_name)
                note(item, "baseline" if baseline else "queued")
                if meta.get("project_id"):
                    item["project_id"] = meta["project_id"]
                state["items"][meta["id"]] = item
                out.append((meta, state_name))
            return out

        added_meta = store.mutate(add_all)
        for meta, state_name in added_meta:
            added.append(meta["id"])
            if state_name != LEGACY:
                log(
                    f"queued {meta['id']} ({meta.get('kind')}: {meta.get('title')}) "
                    "for screening"
                )

    # Manual enqueue requests from `feedback_agent.py enqueue <id>`.
    if cfg.enqueue_dir.exists():
        for request in sorted(cfg.enqueue_dir.iterdir()):
            if not request.is_file():
                continue
            feedback_id = request.name.split(".", 1)[0].strip()
            try:
                request.unlink()
            except OSError:
                pass
            if not ID_RE.fullmatch(feedback_id):
                log(f"ignoring invalid enqueue request {feedback_id!r}")
                continue
            meta = read_report_meta(cfg.feedback_dir / feedback_id)
            if not meta:
                log(f"enqueue requested for {feedback_id}, but no report.json exists")
                continue

            def requeue(state: dict) -> bool:
                item = state["items"].get(feedback_id)
                if item is None:
                    item = make_item(meta, QUEUED_SCREEN)
                    state["items"][feedback_id] = item
                elif item.get("state") in {DONE, FAILED, DECLINED, NEEDS_INFO, LEGACY}:
                    item.update(
                        {
                            "state": QUEUED_SCREEN,
                            "attempts_screen": 0,
                            "attempts_work": 0,
                            "session_screen": None,
                            "session_work": None,
                            "decision": None,
                            "result": None,
                            "not_before": 0,
                            "desired_status": None,
                        }
                    )
                else:
                    return False
                note(item, "enqueued", "manual enqueue request")
                return True

            if store.mutate(requeue):
                added.append(feedback_id)
                log(f"manually queued {feedback_id} for screening")
    return added


def recent_feedback_context(cfg: Config, exclude_id: str, limit: int = 10) -> str:
    if not cfg.feedback_dir.exists():
        return "(none)"
    try:
        dirs = [
            d
            for d in cfg.feedback_dir.iterdir()
            if d.is_dir() and (d / "report.json").exists()
        ]
    except OSError:
        return "(none)"
    dirs.sort(key=lambda d: d.stat().st_mtime)
    lines: list[str] = []
    for directory in reversed(dirs):
        if directory.name == exclude_id:
            continue
        meta = read_report_meta(directory)
        if not meta:
            continue
        description = " ".join(str(meta.get("description") or "").split())[:300]
        lines.append(
            f"- {meta.get('created_at') or '?'} | {meta.get('kind')} | "
            f"{meta['id']} | {meta.get('title')} | {description}"
        )
        if len(lines) >= limit:
            break
    if not lines:
        return "(none)"
    return "\n".join(reversed(lines))


# ---------------------------------------------------------------------------
# OpenCode invocation


def classify_provider_limit(text: str) -> str | None:
    lowered = (text or "").lower()
    for pattern in CREDIT_PATTERNS:
        if re.search(pattern, lowered):
            return "credits"
    for pattern in RATE_LIMIT_PATTERNS:
        if re.search(pattern, lowered):
            return "rate_limit"
    return None


def terminate_process_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except (ProcessLookupError, PermissionError, OSError):
        try:
            proc.terminate()
        except OSError:
            pass
    try:
        proc.wait(timeout=8)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            try:
                proc.kill()
            except OSError:
                pass


def stop_active_process() -> None:
    with ACTIVE_PROC_LOCK:
        proc = ACTIVE_PROC
    if proc is not None and proc.poll() is None:
        terminate_process_group(proc)


def run_opencode(
    cfg: Config,
    prompt: str,
    title: str,
    log_dir: Path,
    phase: str,
    session_id: str | None,
    timeout_secs: int,
) -> dict:
    """Run one `opencode run` turn and capture its JSON events and stderr."""
    log_dir.mkdir(parents=True, exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S", time.gmtime())
    json_path = log_dir / f"{phase}-{stamp}.jsonl"
    err_path = log_dir / f"{phase}-{stamp}.stderr.log"
    cmd = [
        cfg.opencode,
        "run",
        "--standalone",
        "--format",
        "json",
        "--auto",
        "--model",
        cfg.model,
    ]
    if session_id:
        cmd += ["--session", session_id]
    else:
        cmd += ["--title", title[:120]]
    cmd.append(prompt)

    env = os.environ.copy()
    for key in (
        "OPENCODE_SESSION_ID",
        "OPENCODE_TERMINAL",
        "AI_AGENT",
        "OPENCODE",
    ):
        env.pop(key, None)

    result: dict = {
        "exit_code": None,
        "timed_out": False,
        "stopped": False,
        "session_id": session_id,
        "errors": [],
        "stderr_tail": [],
        "raw_tail": [],
        "last_texts": [],
        "json_log": str(json_path),
        "stderr_log": str(err_path),
    }
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=str(REPO_DIR),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            start_new_session=True,
        )
    except OSError as error:
        result["exit_code"] = 127
        result["errors"].append(f"could not start opencode: {error}")
        return result

    global ACTIVE_PROC
    with ACTIVE_PROC_LOCK:
        ACTIVE_PROC = proc

    def read_stdout() -> None:
        assert proc.stdout is not None
        with json_path.open("w", encoding="utf-8") as handle:
            for line in proc.stdout:
                handle.write(line)
                handle.flush()
                stripped = line.strip()
                if not stripped:
                    continue
                try:
                    event = json.loads(stripped)
                except json.JSONDecodeError:
                    result["raw_tail"].append(stripped[:1000])
                    if len(result["raw_tail"]) > 40:
                        del result["raw_tail"][:-40]
                    continue
                if not isinstance(event, dict):
                    continue
                sid = event.get("sessionID")
                if not sid and isinstance(event.get("part"), dict):
                    sid = event["part"].get("sessionID")
                if sid:
                    result["session_id"] = sid
                etype = event.get("type")
                if etype == "error":
                    err = event.get("error")
                    if isinstance(err, dict):
                        message = err.get("message") or json.dumps(err)
                    else:
                        message = str(err)
                    result["errors"].append(str(message)[:4000])
                elif etype == "text":
                    part = event.get("part") if isinstance(event.get("part"), dict) else {}
                    text = part.get("text") or event.get("text")
                    if isinstance(text, str) and text.strip():
                        result["last_texts"].append(text.strip())
                        if len(result["last_texts"]) > 10:
                            del result["last_texts"][:-10]

    def read_stderr() -> None:
        assert proc.stderr is not None
        with err_path.open("w", encoding="utf-8") as handle:
            for line in proc.stderr:
                handle.write(line)
                handle.flush()
                stripped = line.rstrip("\n")
                result["stderr_tail"].append(stripped)
                if len(result["stderr_tail"]) > 200:
                    del result["stderr_tail"][:-200]

    out_thread = threading.Thread(target=read_stdout, daemon=True)
    err_thread = threading.Thread(target=read_stderr, daemon=True)
    out_thread.start()
    err_thread.start()

    deadline = time.monotonic() + timeout_secs if timeout_secs > 0 else None
    try:
        while proc.poll() is None:
            if STOP_EVENT.is_set():
                result["stopped"] = True
                terminate_process_group(proc)
                break
            if deadline is not None and time.monotonic() > deadline:
                result["timed_out"] = True
                terminate_process_group(proc)
                break
            time.sleep(0.2)
    finally:
        try:
            out_thread.join(timeout=5)
            err_thread.join(timeout=5)
        except RuntimeError:
            pass
        with ACTIVE_PROC_LOCK:
            if ACTIVE_PROC is proc:
                ACTIVE_PROC = None
        result["exit_code"] = proc.poll()

    return result


def error_summary(run: dict) -> str:
    parts = list(run.get("errors") or [])
    if run.get("timed_out"):
        parts.append("opencode timed out")
    stderr = [line for line in (run.get("stderr_tail") or []) if line.strip()]
    if run.get("exit_code") not in (0, None) or not parts:
        parts.extend(stderr[-12:])
        parts.extend((run.get("raw_tail") or [])[-8:])
    text = "\n".join(str(p) for p in parts if p).strip()
    return text[:4000]


def extract_json_object(text: str) -> dict | None:
    """Best-effort extraction of a JSON object from an agent's final text."""
    if not text:
        return None
    candidates = [text.strip()]
    for match in re.finditer(r"```(?:json)?\s*(.*?)```", text, flags=re.S | re.I):
        candidates.append(match.group(1).strip())
    for start in [m.start() for m in re.finditer(r"\{", text)]:
        depth = 0
        in_string = False
        escaped = False
        for index in range(start, len(text)):
            char = text[index]
            if in_string:
                if escaped:
                    escaped = False
                elif char == "\\":
                    escaped = True
                elif char == '"':
                    in_string = False
                continue
            if char == '"':
                in_string = True
            elif char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
                if depth == 0:
                    candidates.append(text[start : index + 1])
                    break
    for candidate in candidates:
        try:
            value = json.loads(candidate)
        except (json.JSONDecodeError, TypeError):
            continue
        if isinstance(value, dict):
            return value
    return None


def read_json_file(path: Path) -> dict | None:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    return value if isinstance(value, dict) else None


def validate_verdict(value: dict | None) -> dict | None:
    if not isinstance(value, dict):
        return None
    decision = str(value.get("decision", "")).strip().lower()
    if decision not in {"accept", "decline", "needs_info"}:
        return None
    retracts = value.get("retracts")
    clean_retracts: list[str] = []
    if isinstance(retracts, list):
        for entry in retracts:
            text = str(entry).strip()
            if ID_RE.fullmatch(text):
                clean_retracts.append(text)
    return {
        "decision": decision,
        "valid": bool(value.get("valid", decision == "accept")),
        "in_scope": bool(value.get("in_scope", decision == "accept")),
        "reason": str(value.get("reason") or "")[:2000],
        "summary": str(value.get("summary") or "")[:1000],
        "retracts": clean_retracts,
        "screened_at": iso_now(),
    }


def validate_result(value: dict | None) -> dict | None:
    if not isinstance(value, dict):
        return None
    status = str(value.get("status", "")).strip().lower()
    if status not in {"completed", "needs_info", "invalid", "failed"}:
        return None
    return {
        "status": status,
        "summary": str(value.get("summary") or "")[:4000],
        "commit": str(value.get("commit") or "").strip()[:100],
        "deployed": bool(value.get("deployed", False)),
        "finished_at": iso_now(),
    }


# ---------------------------------------------------------------------------
# Prompts


def screen_prompt(cfg: Config, item: dict, verdict_path: Path) -> str:
    report_dir = Path(item.get("report_dir") or cfg.feedback_dir / item["id"])
    screenshot = report_dir / "screenshot.png"
    recent = recent_feedback_context(cfg, item["id"])
    return f"""You are the intake screener for the Scoreline project at {REPO_DIR}.

A new user feedback report has just been filed. Decide whether it is VALID and whether it FITS THE PROJECT SCOPE, so the worker knows whether to start work on it.

Scoreline aligns printed sheet music / MIDI to a pianist's real recording and overlays a live/rendered note visualization on the artist's video. The web app has projects, score/recording uploads, live preview/editor, exports, and feedback reporting. The codebase is Rust crates plus a Svelte frontend; read README.md and relevant code/tests when useful.

Feedback report:
- Kind: {item.get('kind')}
- Title: {item.get('title')}
- Report id: {item['id']}
- Markdown: {report_dir / 'report.md'}
- JSON: {report_dir / 'report.json'}
- Screenshot: {screenshot if screenshot.exists() else '(none)'}

Recent reports (for retraction / duplicate context; older reports may already be fixed):
{recent}

Decision rules:
- "accept": a genuine, actionable issue or feature request within Scoreline's scope, clear enough to start implementing now. Bugs in uploads/OMR/alignment/sheet strip/preview/editor/export/projects/feedback and reasonable Scoreline product features count.
- "decline": a retraction ("never mind", "ignore my last report"), spam/abuse, clearly unrelated to Scoreline, a duplicate of work already committed/fixed with no new evidence, or contradicted by the current code/tests. If this report retracts or supersedes earlier report ids, list those ids in "retracts".
- "needs_info": plausible but too vague to act on safely, asks for a product decision that cannot be made autonomously, or needs private data/credentials.

Do NOT implement anything and do NOT edit repository files or create commits. You are read-only apart from writing the verdict file below (you may inspect code, tests, git history and docs). This is a non-interactive headless run: never call the question tool or wait for user input — decide from the report and code, or choose "needs_info" when a human decision is genuinely required.

You MUST write exactly this JSON object to {verdict_path} (create the parent directory if needed):
{{
  "decision": "accept" | "decline" | "needs_info",
  "valid": true | false,
  "in_scope": true | false,
  "reason": "short explanation",
  "summary": "one-line actionable task summary if accept, otherwise a short label",
  "retracts": []
}}

Then reply with one short sentence stating the decision and why."""


def screen_resume_prompt(cfg: Config, item: dict, verdict_path: Path) -> str:
    return f"""Your previous screening run for Scoreline feedback {item['id']} was interrupted before it finished (provider limit or worker stop). Continue and finish screening the same report at {Path(item.get('report_dir') or cfg.feedback_dir / item['id']) / 'report.md'}. Do not edit repository files. This is a non-interactive headless run: never call the question tool or wait for user input; use "needs_info" if a human decision is genuinely required. Make sure the final verdict JSON object is written to {verdict_path} with one of the decisions "accept", "decline", or "needs_info", then reply with one short sentence."""


def work_prompt(cfg: Config, item: dict, result_path: Path) -> str:
    report_dir = Path(item.get("report_dir") or cfg.feedback_dir / item["id"])
    screenshot = report_dir / "screenshot.png"
    decision = item.get("decision") or {}
    if cfg.deploy:
        deploy_directive = (
            "ENABLED. When runtime code changed: rebuild/restart the affected local services "
            "(e.g. `cargo build --release -p scoreline-service` then `systemctl --user restart "
            "scoreline-api scoreline-worker` for service changes), verify "
            f"`curl -fsS {cfg.app_url}/health`, and confirm the live "
            "site serves the change. A frontend-only change needs `cd frontend && npm run build` "
            "(the built dist/ is served directly). Docs/scripts-only changes need no restart. "
            "Use temporary projects for live verification and delete them afterwards; never "
            "modify or delete real tenant rows/assets. Never restart or stop "
            "`scoreline-feedback-agent` (the worker that launched you) — just report if you changed it. "
            "Build correctness: if you build an older commit or temporary checkout for comparison, "
            "never point `CARGO_TARGET_DIR` at this repo's `target/` (use a separate target dir under "
            "/tmp); a shared target dir can silently keep the old rlib and drop your fix from the "
            "deployed binary. Before deploying after any comparison build, force the touched crates "
            "to rebuild (`cargo clean --release -p <crate>` or `touch` their sources) and verify the "
            "running service itself serves the fix (for previews, fetch or rebuild the live bundle "
            "with the new BUNDLE_VERSION and inspect the reported timestamp), not only a local probe binary."
        )
    else:
        deploy_directive = (
            "DISABLED for this worker. Do not rebuild/restart services or deploy; only edit, "
            "test and commit the repository changes."
        )
    return f"""You are the autonomous engineer for Scoreline at {REPO_DIR}. An intake screener accepted this feedback item; implement it end to end.

Feedback:
- Kind: {item.get('kind')}
- Title: {item.get('title')}
- Report id: {item['id']}
- Markdown: {report_dir / 'report.md'}
- JSON: {report_dir / 'report.json'}
- Screenshot: {screenshot if screenshot.exists() else '(none)'}
- Screener summary: {decision.get('summary') or '(none)'}
- Screener reason: {decision.get('reason') or '(none)'}

Workflow:
1. Read the report files (and screenshot if attached), README.md, and the relevant code/tests. Check `git status --short` first. Preserve any pre-existing unrelated edits; never revert work you did not make.
2. Investigate and reproduce the issue or feature, then implement a focused fix/feature matching repository conventions. Add or update regression tests. Update docs when behavior/config changes. Never handle credentials or secrets carelessly.
3. Run focused tests and the full checks for touched areas: Rust `cargo test --workspace`; frontend `cd frontend && npm run check && npm run build`. If you run `cargo fmt --all`, revert unrelated formatting churn so the commit stays scoped. Do not leave temporary files or build artifacts in the tree.
4. Commit the intended source/doc changes with a clear message. Never commit `.env`, `service-data/`, secrets, `target/`, `node_modules/`, or scratch files.
5. Deployment: {deploy_directive}
6. If after investigation the request is invalid, already fixed/duplicated, or genuinely needs user input, leave the repository clean (no new commit) and report that outcome below.
7. As your last action, write the result JSON object to {result_path} (create the parent directory if needed):
{{
  "status": "completed" | "needs_info" | "invalid" | "failed",
  "summary": "what you did or why you stopped",
  "commit": "full git commit sha if you made one, else empty string",
  "deployed": true | false
}}

Then reply concisely with the outcome. This is a non-interactive headless run: never call the question tool or wait for user input — make reasonable decisions within scope, or write needs_info with what you need. Work only inside {REPO_DIR}; never print secret values from .env."""


def work_resume_prompt(cfg: Config, item: dict, result_path: Path) -> str:
    deploy_sentence = (
        "If runtime code changed, complete the deployment and verification as originally "
        "instructed without restarting scoreline-feedback-agent."
        if cfg.deploy
        else "Do not deploy or restart services."
    )
    return f"""Your previous implementation run for Scoreline feedback {item['id']} was interrupted (provider limit or worker stop). Credits should be available again. Continue the same task from where you left off: check `git status --short` and recent commits first so you do not redo completed work, finish the implementation and tests, commit the intended changes, {deploy_sentence} Then write the final result JSON object (status completed/needs_info/invalid/failed, summary, commit, deployed) to {result_path} and reply concisely. This is a non-interactive headless run: never call the question tool or wait for user input. Stay inside {REPO_DIR} and never print secrets."""


# ---------------------------------------------------------------------------
# DB status sync


_last_db_error_log = 0.0


def update_feedback_status_db(cfg: Config, feedback_id: str, status: str) -> bool:
    if cfg.skip_db:
        return True
    if not ID_RE.fullmatch(feedback_id) or status not in FEEDBACK_STATUSES:
        return False
    sql = (
        "UPDATE feedback SET status = "
        f"'{status}' WHERE id = '{feedback_id}' RETURNING id;"
    )
    try:
        completed = subprocess.run(
            [
                "docker",
                "exec",
                cfg.db_container,
                "psql",
                "-U",
                cfg.db_user,
                "-d",
                cfg.db_name,
                "-v",
                "ON_ERROR_STOP=1",
                "-Atc",
                sql,
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        global _last_db_error_log
        now = time.time()
        if now - _last_db_error_log > 60:
            _last_db_error_log = now
            log(f"feedback status sync unavailable: {error}")
        return False
    if completed.returncode != 0:
        now = time.time()
        if now - _last_db_error_log > 60:
            _last_db_error_log = now
            log(
                "feedback status sync failed: "
                f"{(completed.stderr or completed.stdout or '').strip()[:300]}"
            )
        return False
    updated = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    return feedback_id in updated


def flush_statuses(cfg: Config, store: StateStore) -> None:
    snapshot = store.snapshot()
    for item in snapshot["items"].values():
        if item.get("state") == LEGACY:
            continue
        desired = item.get("desired_status")
        if not desired or item.get("db_status") == desired:
            continue
        if update_feedback_status_db(cfg, item["id"], desired):
            def mark(state: dict) -> None:
                current = state["items"].get(item["id"])
                if current is not None:
                    current["db_status"] = desired
                    current["updated_at"] = iso_now()

            store.mutate(mark)
            log(f"feedback {item['id']} status -> {desired}")


# ---------------------------------------------------------------------------
# Queue helpers


def waiting_items(state: dict) -> list[dict]:
    items = [
        item
        for item in state["items"].values()
        if item.get("state") in WAITING_STATES
    ]
    items.sort(key=lambda it: (parse_iso(it.get("created_at")), it["id"]))
    return items


def block_on_provider_limit(
    cfg: Config, store: StateStore, reason: str, detail: str
) -> None:
    def mutate(state: dict) -> int:
        previous = state.get("credit_blocked") or {}
        now = time.time()
        failures = int(previous.get("failures", 0)) + 1
        state["credit_blocked"] = {
            "since": previous.get("since") or iso_now(),
            "reason": reason,
            "failures": failures,
            "last_error": detail[-1200:],
            "next_check": now + cfg.credit_retry_secs,
            "next_check_at": iso_epoch(now + cfg.credit_retry_secs),
        }
        return len(waiting_items(state))

    waiting = store.mutate(mutate)
    label = "provider credits exhausted" if reason == "credits" else "provider rate limit"
    log(
        f"{label}; {waiting} item(s) waiting in the credit wait list; "
        f"next retry at {iso_epoch(time.time() + cfg.credit_retry_secs)}"
    )


def clear_credit_block(cfg: Config, store: StateStore) -> None:
    snapshot = store.snapshot()
    blocked = snapshot.get("credit_blocked")
    if not blocked:
        return
    waiting = len(waiting_items(snapshot))

    def mutate(state: dict) -> None:
        state["credit_blocked"] = None

    store.mutate(mutate)
    log(f"provider limits cleared; resuming work with {waiting} queued item(s)")


def pick_next(store: StateStore, now: float) -> dict | None:
    snapshot = store.snapshot()
    blocked = snapshot.get("credit_blocked")
    if blocked and now < float(blocked.get("next_check", 0)):
        return None
    return _pick(snapshot, now)


def _pick(state: dict, now: float) -> dict | None:
    candidates = [
        item
        for item in state["items"].values()
        if item.get("state") in RUNNABLE_STATES
        and float(item.get("not_before") or 0) <= now
    ]

    def priority(item: dict) -> int:
        state_name = item.get("state")
        # Finish an interrupted run first, then screen all pending reports
        # (so a retraction can cancel an older queued item) before starting
        # queued implementation work.
        if state_name in {NEEDS_CREDITS_SCREEN, NEEDS_CREDITS_WORK}:
            return 0
        if state_name == QUEUED_SCREEN:
            return 1
        return 2

    candidates.sort(
        key=lambda it: (priority(it), parse_iso(it.get("created_at")), it["id"])
    )
    return candidates[0] if candidates else None


def git_head(cfg: Config) -> str:
    del cfg
    try:
        out = subprocess.run(
            ["git", "rev-parse", "HEAD"],
            cwd=str(REPO_DIR),
            capture_output=True,
            text=True,
            timeout=10,
        )
        return out.stdout.strip() if out.returncode == 0 else ""
    except (OSError, subprocess.TimeoutExpired):
        return ""


def commit_exists(sha: str) -> bool:
    if not re.fullmatch(r"[0-9a-fA-F]{7,64}", sha or ""):
        return False
    try:
        out = subprocess.run(
            ["git", "cat-file", "-e", f"{sha}^{{commit}}"],
            cwd=str(REPO_DIR),
            capture_output=True,
            timeout=10,
        )
        return out.returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def retry_delay(cfg: Config, failures: int) -> float:
    return min(cfg.retry_backoff_secs * max(1, failures), 300)


# ---------------------------------------------------------------------------
# Screening and work phases


def run_screen(cfg: Config, store: StateStore, item_id: str) -> bool:
    """Screen one item. Returns True when blocked by a provider limit."""
    snapshot = store.snapshot()
    item = snapshot["items"][item_id]
    verdict_path = cfg.verdicts_dir / f"{item_id}.json"
    verdict_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        verdict_path.unlink(missing_ok=True)
    except OSError:
        pass
    session_id = item.get("session_screen")
    prompt = (
        screen_resume_prompt(cfg, item, verdict_path)
        if session_id
        else screen_prompt(cfg, item, verdict_path)
    )
    log_dir = cfg.logs_dir / item_id
    log(f"screening {item_id} ({item.get('kind')}: {item.get('title')})")
    run = run_opencode(
        cfg,
        prompt,
        f"Screen feedback: {item.get('title') or item_id}",
        log_dir,
        "screen",
        session_id,
        cfg.screen_timeout_secs,
    )
    errors = error_summary(run)

    if run.get("stopped") or STOP_EVENT.is_set():
        def revert(state: dict) -> None:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_screen"] = run["session_id"]
            current["state"] = QUEUED_SCREEN
            note(current, "stopped", "worker stopping; screening will resume")

        store.mutate(revert)
        return False

    verdict = None
    if run.get("exit_code") == 0:
        verdict = validate_verdict(read_json_file(verdict_path))
        if verdict is None:
            for text in reversed(run.get("last_texts") or []):
                verdict = validate_verdict(extract_json_object(text))
                if verdict is not None:
                    break

    limit = None if verdict is not None else classify_provider_limit(errors)
    if limit:
        def mark_wait(state: dict) -> None:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_screen"] = run["session_id"]
            current["state"] = NEEDS_CREDITS_SCREEN
            current["last_log"] = run.get("json_log")
            note(current, "blocked", errors[:500] or limit)

        store.mutate(mark_wait)
        block_on_provider_limit(cfg, store, limit, errors)
        return True

    if run.get("timed_out") or verdict is None:
        reason = (
            "screening timed out"
            if run.get("timed_out")
            else (errors or "screener did not write a valid verdict JSON")
        )

        def schedule_retry(state: dict) -> tuple[str, int]:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_screen"] = run["session_id"]
            current["attempts_screen"] = int(current.get("attempts_screen", 0)) + 1
            current["last_log"] = run.get("json_log")
            failures = current["attempts_screen"]
            if failures >= cfg.max_attempts:
                current["state"] = FAILED
                current["desired_status"] = "failed"
                note(current, "error", f"screening failed after {failures} attempt(s): {reason}")
                return FAILED, failures
            current["state"] = QUEUED_SCREEN
            current["not_before"] = time.time() + retry_delay(cfg, failures)
            note(current, "retry", f"screening attempt {failures} failed: {reason}")
            return QUEUED_SCREEN, failures

        final_state, _ = store.mutate(schedule_retry)
        log(f"screening {item_id} {'failed; manual review needed' if final_state == FAILED else 'needs retry'}: {reason[:300]}")
        return False

    retracted: list[str] = []

    def apply_verdict(state: dict) -> None:
        current = state["items"][item_id]
        current["decision"] = verdict
        current["session_screen"] = run.get("session_id") or current.get("session_screen")
        current["last_log"] = run.get("json_log")
        current["last_error"] = None
        current["not_before"] = 0
        if verdict["decision"] == "accept":
            current["state"] = QUEUED_WORK
            current["desired_status"] = "planned"
            note(current, "accepted", verdict.get("summary") or verdict.get("reason") or "")
        elif verdict["decision"] == "decline":
            current["state"] = DECLINED
            current["desired_status"] = "declined"
            note(current, "declined", verdict.get("reason") or "")
            for other_id in verdict.get("retracts") or []:
                if other_id == item_id:
                    continue
                other = state["items"].get(other_id)
                if other is None:
                    continue
                if other.get("state") in RUNNABLE_STATES:
                    other["state"] = DECLINED
                    other["desired_status"] = "declined"
                    note(other, "retracted", f"retracted by {item_id}")
                    retracted.append(other_id)
        else:
            current["state"] = NEEDS_INFO
            current["desired_status"] = "reviewed"
            note(current, "needs_info", verdict.get("reason") or "")

    store.mutate(apply_verdict)
    decision = verdict["decision"]
    summary = verdict.get("summary") or verdict.get("reason") or ""
    log(f"screened {item_id}: {decision} — {summary[:240]}")
    for other_id in retracted:
        log(f"cancelled queued feedback {other_id}: retracted by {item_id}")
    return False


def run_work(cfg: Config, store: StateStore, item_id: str) -> bool:
    """Implement one accepted item. Returns True when blocked by provider limit."""
    snapshot = store.snapshot()
    item = snapshot["items"][item_id]
    result_path = cfg.results_dir / f"{item_id}.json"
    result_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        result_path.unlink(missing_ok=True)
    except OSError:
        pass
    start_head = item.get("work_start_head") or git_head(cfg)
    if not item.get("work_start_head"):
        def stamp_head(state: dict) -> None:
            state["items"][item_id]["work_start_head"] = start_head

        store.mutate(stamp_head)
    session_id = item.get("session_work")
    prompt = (
        work_resume_prompt(cfg, item, result_path)
        if session_id
        else work_prompt(cfg, item, result_path)
    )
    log_dir = cfg.logs_dir / item_id
    log(f"starting work on {item_id} ({item.get('kind')}: {item.get('title')})")
    run = run_opencode(
        cfg,
        prompt,
        f"Fix feedback: {item.get('title') or item_id}",
        log_dir,
        "work",
        session_id,
        cfg.work_timeout_secs,
    )
    errors = error_summary(run)

    if run.get("stopped") or STOP_EVENT.is_set():
        def revert(state: dict) -> None:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_work"] = run["session_id"]
            current["state"] = QUEUED_WORK
            note(current, "stopped", "worker stopping; work will resume")

        store.mutate(revert)
        return False

    result = None
    if run.get("exit_code") == 0:
        result = validate_result(read_json_file(result_path))
        if result is None:
            for text in reversed(run.get("last_texts") or []):
                result = validate_result(extract_json_object(text))
                if result is not None:
                    break
    end_head = git_head(cfg)
    if result is None and run.get("exit_code") == 0 and end_head and end_head != start_head:
        result = {
            "status": "completed",
            "summary": "agent committed changes without a result file",
            "commit": end_head,
            "deployed": False,
            "finished_at": iso_now(),
        }

    limit = None if result is not None else classify_provider_limit(errors)
    if limit:
        def mark_wait(state: dict) -> None:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_work"] = run["session_id"]
            current["state"] = NEEDS_CREDITS_WORK
            current["last_log"] = run.get("json_log")
            note(current, "blocked", errors[:500] or limit)

        store.mutate(mark_wait)
        block_on_provider_limit(cfg, store, limit, errors)
        return True

    if run.get("timed_out") or result is None:
        reason = (
            "work timed out"
            if run.get("timed_out")
            else (errors or "worker did not write a valid result JSON")
        )

        def schedule_retry(state: dict) -> tuple[str, int]:
            current = state["items"][item_id]
            if run.get("session_id"):
                current["session_work"] = run["session_id"]
            current["attempts_work"] = int(current.get("attempts_work", 0)) + 1
            current["last_log"] = run.get("json_log")
            failures = current["attempts_work"]
            if failures >= cfg.max_attempts:
                current["state"] = FAILED
                current["desired_status"] = "failed"
                note(current, "error", f"work failed after {failures} attempt(s): {reason}")
                return FAILED, failures
            current["state"] = QUEUED_WORK
            current["not_before"] = time.time() + retry_delay(cfg, failures)
            note(current, "retry", f"work attempt {failures} failed: {reason}")
            return QUEUED_WORK, failures

        final_state, _ = store.mutate(schedule_retry)
        log(f"work on {item_id} {'failed; manual review needed' if final_state == FAILED else 'needs retry'}: {reason[:300]}")
        return False

    commit = result.get("commit") or ""
    if commit and not commit_exists(commit):
        log(f"work result for {item_id} named unknown commit {commit!r}; checking git HEAD")
        commit = ""
    if not commit and end_head and end_head != start_head:
        commit = end_head
    result["commit"] = commit
    result["head"] = end_head
    result["head_changed"] = bool(end_head and end_head != start_head)
    status = result["status"]

    def apply_result(state: dict) -> None:
        current = state["items"][item_id]
        current["result"] = result
        current["session_work"] = run.get("session_id") or current.get("session_work")
        current["last_log"] = run.get("json_log")
        current["last_error"] = None
        current["not_before"] = 0
        if status == "completed":
            current["state"] = DONE
            current["desired_status"] = "fixed"
            note(current, "completed", result.get("summary") or "")
        elif status == "needs_info":
            current["state"] = NEEDS_INFO
            current["desired_status"] = "reviewed"
            note(current, "needs_info", result.get("summary") or "")
        elif status == "invalid":
            current["state"] = DECLINED
            current["desired_status"] = "declined"
            note(current, "declined", result.get("summary") or "")
        else:
            current["attempts_work"] = int(current.get("attempts_work", 0)) + 1
            failures = current["attempts_work"]
            if failures >= cfg.max_attempts:
                current["state"] = FAILED
                current["desired_status"] = "failed"
                note(current, "error", f"agent reported failure: {result.get('summary') or ''}"[:500])
            else:
                current["state"] = QUEUED_WORK
                current["session_work"] = None
                current["not_before"] = time.time() + retry_delay(cfg, failures)
                note(current, "retry", f"agent reported failure: {result.get('summary') or ''}"[:500])

    store.mutate(apply_result)
    if status == "completed":
        log(
            f"completed {item_id}"
            + (f" commit {commit[:12]}" if commit else "")
            + (f" — {result.get('summary', '')[:240]}" if result.get("summary") else "")
        )
    elif status in {"needs_info", "invalid"}:
        log(f"work on {item_id} ended {status}: {(result.get('summary') or '')[:240]}")
    else:
        log(f"work on {item_id} reported failure: {(result.get('summary') or '')[:240]}")
    return False


def process_next_item(cfg: Config, store: StateStore, item_id: str) -> bool:
    snapshot = store.snapshot()
    item = snapshot["items"].get(item_id)
    if item is None:
        return False
    state = item.get("state")
    phase = "screen" if state in {QUEUED_SCREEN, NEEDS_CREDITS_SCREEN} else "work"
    transient = SCREENING if phase == "screen" else WORKING

    def claim(state_dict: dict) -> None:
        current = state_dict["items"][item_id]
        current["state"] = transient
        current["updated_at"] = iso_now()

    store.mutate(claim)
    try:
        if phase == "screen":
            return run_screen(cfg, store, item_id)
        return run_work(cfg, store, item_id)
    except Exception as error:  # keep the daemon alive on unexpected errors
        log(f"unexpected error while processing {item_id}: {error!r}")

        def recover(state_dict: dict) -> None:
            current = state_dict["items"][item_id]
            if current.get("state") in {SCREENING, WORKING}:
                current["state"] = QUEUED_SCREEN if phase == "screen" else QUEUED_WORK
            current["not_before"] = time.time() + cfg.retry_backoff_secs
            note(current, "error", f"worker exception: {error!r}")

        store.mutate(recover)
        return False


# ---------------------------------------------------------------------------
# Daemon loop and commands


class Watcher(threading.Thread):
    def __init__(self, cfg: Config, store: StateStore) -> None:
        super().__init__(name="feedback-watcher", daemon=True)
        self.cfg = cfg
        self.store = store

    def run(self) -> None:
        while not STOP_EVENT.wait(self.cfg.poll_secs):
            try:
                added = discover_feedback(self.cfg, self.store, baseline=False)
                if added:
                    WAKE_EVENT.set()
            except Exception as error:  # keep watching
                log(f"feedback watcher error: {error!r}")


def script_digest() -> str:
    try:
        return hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    except OSError:
        return ""


def run_daemon(cfg: Config, once: bool) -> int:
    cfg.state_dir.mkdir(parents=True, exist_ok=True)
    cfg.logs_dir.mkdir(parents=True, exist_ok=True)
    cfg.verdicts_dir.mkdir(parents=True, exist_ok=True)
    cfg.results_dir.mkdir(parents=True, exist_ok=True)
    cfg.enqueue_dir.mkdir(parents=True, exist_ok=True)

    lock_handle = cfg.lock_path.open("w")
    try:
        fcntl.flock(lock_handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        log("another feedback agent instance already holds the lock; exiting")
        return 1

    def on_signal(signum, _frame) -> None:
        log(f"signal {signum} received; stopping after terminating active run")
        STOP_EVENT.set()
        WAKE_EVENT.set()
        stop_active_process()

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)

    first_run = not cfg.state_path.exists()
    store = StateStore(cfg)
    if first_run:
        added = discover_feedback(cfg, store, baseline=True)
        log(
            f"initialized state; baselined {len(added)} pre-existing feedback report(s) "
            "as skipped (use `enqueue <id>` to process one deliberately)"
        )
    else:
        discover_feedback(cfg, store, baseline=False)
        snapshot = store.snapshot()
        waiting = len(waiting_items(snapshot))
        log(
            f"state loaded: {len(snapshot['items'])} tracked report(s), "
            f"{waiting} waiting"
            + (
                f", credit wait until {snapshot['credit_blocked'].get('next_check_at')}"
                if snapshot.get("credit_blocked")
                else ""
            )
        )

    watcher: Watcher | None = None
    if not once:
        watcher = Watcher(cfg, store)
        watcher.start()

    start_digest = script_digest()
    log(
        f"watching {cfg.feedback_dir} (model {cfg.model}, "
        f"credit retry {cfg.credit_retry_secs:g}s, deploy={'on' if cfg.deploy else 'off'})"
    )
    try:
        while not STOP_EVENT.is_set():
            flush_statuses(cfg, store)
            snapshot = store.snapshot()
            now = time.time()
            blocked = snapshot.get("credit_blocked")
            waiting = waiting_items(snapshot)
            if blocked and not waiting:
                clear_credit_block(cfg, store)
                continue
            if blocked and now < float(blocked.get("next_check", 0)):
                if once:
                    break
                timeout = min(max(cfg.poll_secs, 0.5), max(0.5, float(blocked["next_check"]) - now))
                WAKE_EVENT.wait(timeout)
                WAKE_EVENT.clear()
                continue
            item = pick_next(store, now)
            if item is None:
                if once:
                    break
                WAKE_EVENT.wait(cfg.poll_secs)
                WAKE_EVENT.clear()
                continue
            was_blocked = bool(blocked)
            hit_limit = process_next_item(cfg, store, item["id"])
            if was_blocked and not hit_limit:
                clear_credit_block(cfg, store)
            if not hit_limit and not once:
                if script_digest() != start_digest:
                    log(
                        "feedback_agent.py changed on disk; exiting so systemd "
                        "restarts the worker with the new code"
                    )
                    break
    finally:
        STOP_EVENT.set()
        WAKE_EVENT.set()
        stop_active_process()
        if watcher is not None:
            watcher.join(timeout=2)
        # Never leave an item stuck in a transient state if we were stopped.
        try:
            def recover(state: dict) -> None:
                for item in state["items"].values():
                    if item.get("state") == SCREENING:
                        item["state"] = QUEUED_SCREEN
                        note(item, "recovered", "screening interrupted by worker stop")
                    elif item.get("state") == WORKING:
                        item["state"] = QUEUED_WORK
                        note(item, "recovered", "work interrupted by worker stop")

            store.mutate(recover)
            flush_statuses(cfg, store)
        except Exception as error:
            log(f"shutdown state save failed: {error!r}")
        lock_handle.close()
    return 0


def print_status(cfg: Config, as_json: bool) -> int:
    if not cfg.state_path.exists():
        if as_json:
            print(json.dumps({"initialized": False, "state_path": str(cfg.state_path)}, indent=2))
        else:
            print(f"Feedback agent is not initialized yet ({cfg.state_path} does not exist).")
        return 0
    try:
        state = json.loads(cfg.state_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        print(f"Cannot read state: {error}", file=sys.stderr)
        return 1
    items = state.get("items") or {}
    waiting = waiting_items(state)
    active = [
        item for item in items.values() if item.get("state") in {SCREENING, WORKING}
    ]
    counts: dict[str, int] = {}
    for item in items.values():
        state_name = item.get("state", "?")
        counts[state_name] = counts.get(state_name, 0) + 1
    if as_json:
        print(json.dumps(state, indent=2, ensure_ascii=False))
        return 0
    print(f"Feedback agent state ({cfg.state_path})")
    print(f"  updated: {state.get('updated_at')}")
    blocked = state.get("credit_blocked")
    if blocked:
        print(
            "  credit wait: ACTIVE"
            f" ({blocked.get('reason')}, failures {blocked.get('failures')}, "
            f"next check {blocked.get('next_check_at')})"
        )
        if blocked.get("last_error"):
            print(f"    last error: {str(blocked['last_error']).splitlines()[0][:200]}")
    else:
        print("  credit wait: clear")
    print(f"  active: {len(active)}")
    for item in active:
        print(
            f"    - {item['id']} [{item.get('state')}] {item.get('kind')}: "
            f"{item.get('title')}"
        )
    print(f"  wait list: {len(waiting)}")
    for index, item in enumerate(waiting, 1):
        label = STATE_LABELS.get(item.get("state", ""), item.get("state"))
        print(
            f"    {index}. {item['id']} [{label}] {item.get('kind')}: "
            f"{item.get('title')} (filed {item.get('created_at')})"
        )
    summary = ", ".join(
        f"{STATE_LABELS.get(name, name)}: {count}"
        for name, count in sorted(counts.items())
        if count
    )
    if summary:
        print(f"  totals: {summary}")
    return 0


def cmd_init(cfg: Config) -> int:
    cfg.state_dir.mkdir(parents=True, exist_ok=True)
    lock_handle = cfg.lock_path.open("w")
    try:
        fcntl.flock(lock_handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("Feedback agent is running; cannot baseline while it holds the lock.", file=sys.stderr)
        return 1
    store = StateStore(cfg)
    added = discover_feedback(cfg, store, baseline=True)
    snapshot = store.snapshot()
    print(
        f"Initialized {cfg.state_path}: baselined {len(added)} existing report(s), "
        f"{len(snapshot['items'])} tracked total."
    )
    lock_handle.close()
    return 0


def cmd_enqueue(cfg: Config, feedback_id: str) -> int:
    if not ID_RE.fullmatch(feedback_id):
        print(f"Invalid feedback id: {feedback_id!r}", file=sys.stderr)
        return 1
    report_json = cfg.feedback_dir / feedback_id / "report.json"
    if not report_json.exists():
        print(f"No report.json found at {report_json}", file=sys.stderr)
        return 1
    cfg.enqueue_dir.mkdir(parents=True, exist_ok=True)
    (cfg.enqueue_dir / feedback_id).write_text(iso_now() + "\n", encoding="utf-8")
    print(f"Queued enqueue request for {feedback_id}; the running worker will pick it up.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument(
        "command",
        nargs="?",
        default="run",
        choices=["run", "status", "init", "enqueue"],
        help="action to perform (default: run)",
    )
    parser.add_argument("feedback_id", nargs="?", help="feedback id for enqueue")
    parser.add_argument("--once", action="store_true", help="process the current queue once and exit")
    parser.add_argument("--json", action="store_true", help="JSON output for status")
    parser.add_argument("--state-dir", help="override state directory")
    parser.add_argument("--feedback-dir", help="override feedback directory")
    parser.add_argument("--model", help="override opencode model (provider/model)")
    parser.add_argument("--opencode", help="override path to the opencode executable")
    args = parser.parse_args(argv)

    load_dotenv(REPO_DIR / ".env")
    cfg = Config(args)
    if args.command == "status":
        return print_status(cfg, args.json)
    if args.command == "init":
        return cmd_init(cfg)
    if args.command == "enqueue":
        if not args.feedback_id:
            print("Usage: feedback_agent.py enqueue <feedback-id>", file=sys.stderr)
            return 2
        return cmd_enqueue(cfg, args.feedback_id)
    return run_daemon(cfg, once=args.once)


if __name__ == "__main__":
    sys.exit(main())
