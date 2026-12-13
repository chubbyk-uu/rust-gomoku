#!/usr/bin/env python3
"""Run fixed-case matches between two Gomocup engines."""

from __future__ import annotations

import argparse
from contextlib import suppress
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import tempfile
import time
from concurrent.futures import ProcessPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path
from statistics import median
from typing import Any, BinaryIO

from gomocup_response import ResponseReader

BOARD_SIZE = 15
BLACK = 1
WHITE = -1
DEFAULT_MAX_MOVES = BOARD_SIZE * BOARD_SIZE
DEFAULT_MOVE_TIMEOUT_SEC = 120.0
DEFAULT_GAME_TIMEOUT_SEC = 900.0

FIXED_OPENINGS_5: list[tuple[int, int]] = [
    (7, 7),
    (4, 4),
    (4, 10),
    (10, 4),
    (10, 10),
]

FIXED_OPENINGS_9: list[tuple[int, int]] = [
    (2, 2),
    (2, 12),
    (12, 2),
    (12, 12),
    (4, 4),
    (10, 4),
    (4, 10),
    (10, 10),
    (7, 7),
]

OPENING_SETS = {
    "5": FIXED_OPENINGS_5,
    "9": FIXED_OPENINGS_9,
}

RESERVED_WINNERS = {"draw", "timeout"}
MESSAGE_RE = re.compile(r"^MESSAGE\s+(\S+)(?:\s+(.*))?$", re.IGNORECASE)


def repo_root() -> Path:
    return Path(__file__).resolve().parents[1]


def opposite(side: int) -> int:
    return -side


def side_name(side: int) -> str:
    return "black" if side == BLACK else "white"


def parse_side_name(value: str) -> int | None:
    if value == "black":
        return BLACK
    if value == "white":
        return WHITE
    return None


def in_bounds(x: int, y: int) -> bool:
    return 0 <= x < BOARD_SIZE and 0 <= y < BOARD_SIZE


def winner_after(moves: list[dict[str, Any]], x: int, y: int, side: int) -> bool:
    occupied = {(move["x"], move["y"]): move["side"] for move in moves}
    for dx, dy in [(1, 0), (0, 1), (1, 1), (1, -1)]:
        count = 1
        for sign in [1, -1]:
            cx = x + dx * sign
            cy = y + dy * sign
            while in_bounds(cx, cy) and occupied.get((cx, cy)) == side:
                count += 1
                cx += dx * sign
                cy += dy * sign
        if count >= 5:
            return True
    return False


def parse_info(values: list[str]) -> list[tuple[str, str]]:
    result: list[tuple[str, str]] = []
    for raw in values:
        if "=" not in raw:
            raise ValueError(f"INFO override must be KEY=VALUE: {raw}")
        key, value = raw.split("=", 1)
        result.append((key, value))
    return result


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    index = min(len(ordered) - 1, max(0, round((len(ordered) - 1) * pct)))
    return ordered[index]


def check_command(command: str, cwd: Path, label: str) -> None:
    argv = shlex.split(command)
    if not argv:
        raise SystemExit(f"{label}: empty command")
    executable = Path(argv[0])
    if executable.is_absolute():
        exists = executable.exists()
    elif "/" in argv[0]:
        exists = (cwd / executable).exists()
    else:
        exists = shutil.which(argv[0]) is not None
    if not exists:
        raise SystemExit(f"{label}: executable not found: {argv[0]}")


def message_value(value: str) -> int | float | str:
    try:
        return int(value)
    except ValueError:
        try:
            return float(value)
        except ValueError:
            return value


def parse_engine_message(text: str) -> dict[str, Any]:
    match = MESSAGE_RE.match(text)
    if not match:
        return {"kind": "raw", "text": text}
    kind = match.group(1)
    fields: dict[str, Any] = {"kind": kind, "text": text}
    rest = match.group(2) or ""
    if kind in ("Depth", "Speed") and "|" in rest:
        # Rapfi rounds its scaled counters. Keep the original line as well.
        for part in f"{kind} {rest}".split("|"):
            part = part.strip()
            key, _, value = part.partition(" ")
            value = value.strip()
            if key == "Depth" and (depth := re.fullmatch(r"(\d+)-(\d+)", value)):
                fields["depth"], fields["seldepth"] = map(int, depth.groups())
            elif key == "Eval":
                fields["score"] = message_value(value)
            elif key in ("Speed", "Node"):
                number = re.fullmatch(r"(\d+(?:\.\d+)?)\s*([KMGT]?)", value, re.I)
                if number:
                    scale = 1000 ** " KMGT".index(number[2].upper() or " ")
                    fields["nodes" if key == "Node" else "nps"] = round(float(number[1]) * scale)
            elif key == "Time":
                time_value = re.fullmatch(r"(\d+(?:\.\d+)?)\s*(ms|s)", value)
                if time_value:
                    fields["time_ms"] = float(time_value[1]) * (1000 if time_value[2] == "s" else 1)
            elif kind == "Depth" and part:
                fields["pv"] = part
        return fields

    # The native PV is a space-separated list at the end of the message.
    if kind == "fast_nnue":
        rest, has_pv, pv = rest.partition(" pv=")
        if has_pv:
            fields["pv"] = pv
    for token in rest.split():
        key, sep, value = token.partition("=")
        if not sep or key in ("kind", "text"):
            continue
        fields[key] = None if key == "score" and value == "none" else message_value(value)
        if key == "time" and re.fullmatch(r"\d+(?:\.\d+)?ms", value):
            fields["time_ms"] = float(value[:-2])
    return fields


def stderr_tail(stream: BinaryIO | None) -> str:
    if stream is None:
        return ""
    size = stream.seek(0, os.SEEK_END)
    stream.seek(max(0, size - 8192))
    return stream.read(8192).decode(errors="replace").strip()


def close_stdio(proc: subprocess.Popen[str]) -> None:
    for stream in (proc.stdin, proc.stdout):
        if stream is not None:
            with suppress(BrokenPipeError):
                stream.close()


class GomocupEngine:
    def __init__(
        self,
        *,
        name: str,
        command: str,
        cwd: Path,
        info: list[tuple[str, str]],
        restart_each_move: bool,
    ) -> None:
        self.move_deadline: float | None = None
        self.name = name
        self.command = command
        self.cwd = cwd
        self.info = info
        self.restart_each_move = restart_each_move
        self.proc: subprocess.Popen[str] | None = None
        self.stderr: BinaryIO | None = None

    def start(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            return
        argv = shlex.split(self.command)
        if not argv:
            raise RuntimeError(f"{self.name}: empty command")
        self.close()
        self.reader = ResponseReader()
        # A file lets engines log without waiting for the runner to drain a pipe.
        self.stderr = tempfile.TemporaryFile()
        self.proc = subprocess.Popen(
            argv,
            cwd=self.cwd,
            env=dict(os.environ),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr,
            text=True,
            bufsize=1,
        )
        self.send("START 15")
        response = self.read()
        if response != "OK":
            raise RuntimeError(f"{self.name}: START failed: {response}")
        self.configure()

    def configure(self) -> None:
        for key, value in self.info:
            self.send(f"INFO {key} {value}")

    def send(self, line: str) -> None:
        self.start()
        assert self.proc is not None and self.proc.stdin is not None
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def read_with_messages(
        self,
        timeout_sec: float | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        self.start()
        assert self.proc is not None and self.proc.stdout is not None
        messages: list[dict[str, Any]] = []
        deadline = self.move_deadline
        if timeout_sec is not None and timeout_sec > 0:
            requested = time.monotonic() + timeout_sec
            deadline = requested if deadline is None else min(requested, deadline)
        try:
            for text in self.reader.lines(self.proc.stdout, deadline):
                if not text:
                    continue
                if text.upper().startswith("MESSAGE"):
                    messages.append(parse_engine_message(text))
                    continue
                return text, messages
        except TimeoutError as exc:
            self.kill()
            raise TimeoutError(f"{self.name}: {exc}") from exc
        detail = ""
        if self.proc.poll() is not None:
            detail = stderr_tail(self.stderr)
        raise RuntimeError(f"{self.name}: engine closed its output. {detail}".rstrip())

    def read(self, timeout_sec: float | None = None) -> str:
        response, _messages = self.read_with_messages(timeout_sec)
        return response

    def restart(self) -> None:
        self.send("RESTART")
        response = self.read()
        if response != "OK":
            raise RuntimeError(f"{self.name}: RESTART failed: {response}")
        self.configure()

    def move(
        self,
        moves: list[dict[str, Any]],
        side_to_move: int,
        move_timeout_sec: float,
    ) -> tuple[tuple[int, int], float, list[dict[str, Any]]]:
        self.move_deadline = time.monotonic() + move_timeout_sec if move_timeout_sec > 0 else None
        if self.restart_each_move:
            self.restart()
        else:
            self.start()
        self.send("BOARD")
        for move in moves:
            rel_side = 1 if move["side"] == side_to_move else 2
            self.send(f"{move['x']},{move['y']},{rel_side}")
        start = time.perf_counter()
        self.send("DONE")
        response, messages = self.read_with_messages(
            None if move_timeout_sec <= 0 else move_timeout_sec
        )
        self.move_deadline = None
        elapsed_ms = (time.perf_counter() - start) * 1000.0
        if "," not in response:
            raise RuntimeError(f"{self.name}: unexpected move response: {response}")
        x_raw, y_raw = response.split(",", 1)
        return (int(x_raw), int(y_raw)), elapsed_ms, messages

    def kill(self) -> None:
        proc = self.proc
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait()
        self.close()

    def close(self) -> None:
        proc = self.proc
        if proc is not None and proc.poll() is None:
            try:
                assert proc.stdin is not None
                proc.stdin.write("END\n")
                proc.stdin.flush()
            except Exception:
                pass
            try:
                proc.wait(timeout=1)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        if proc is not None:
            close_stdio(proc)
        self.proc = None
        if self.stderr is not None:
            self.stderr.close()
            self.stderr = None


class RenjuReferee:
    def __init__(self, command: str, cwd: Path) -> None:
        self.command = command
        self.cwd = cwd
        self.proc: subprocess.Popen[str] | None = None
        self.stderr: BinaryIO | None = None

    def start(self) -> None:
        if self.proc is not None and self.proc.poll() is None:
            return
        argv = shlex.split(self.command)
        if not argv:
            raise RuntimeError("renju referee: empty command")
        self.close()
        self.reader = ResponseReader()
        self.stderr = tempfile.TemporaryFile()
        self.proc = subprocess.Popen(
            argv,
            cwd=self.cwd,
            env=dict(os.environ),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.stderr,
            text=True,
            bufsize=1,
        )

    def judge(
        self,
        moves: list[dict[str, Any]],
        candidate: tuple[int, int],
        side: int,
        deadline: float | None,
    ) -> dict[str, Any]:
        self.start()
        assert self.proc is not None
        assert self.proc.stdin is not None
        assert self.proc.stdout is not None
        request = {
            "moves": [[move["x"], move["y"]] for move in moves],
            "candidate": list(candidate),
            "side": side,
        }
        self.proc.stdin.write(json.dumps(request, separators=(",", ":")) + "\n")
        self.proc.stdin.flush()
        line = next(self.reader.lines(self.proc.stdout, deadline), None)
        if not line:
            detail = stderr_tail(self.stderr) if self.proc.poll() is not None else ""
            raise RuntimeError(f"renju referee closed its output. {detail}".rstrip())
        response = json.loads(line)
        if not isinstance(response, dict):
            raise RuntimeError("renju referee: expected a JSON object")
        if response.get("error"):
            raise RuntimeError(f"renju referee: {response['error']}")
        if not isinstance(response.get("legal"), bool):
            raise RuntimeError("renju referee: missing or invalid legal field")
        if response["legal"] and response.get("winner") not in (0, BLACK, WHITE):
            raise RuntimeError("renju referee: missing or invalid winner field")
        return response

    def close(self) -> None:
        proc = self.proc
        if proc is not None:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            close_stdio(proc)
        self.proc = None
        if self.stderr is not None:
            self.stderr.close()
            self.stderr = None


@dataclass(frozen=True)
class EngineSpec:
    name: str
    command: str
    cwd: Path
    info: list[tuple[str, str]]
    restart_each_move: bool


@dataclass(frozen=True)
class MatchCase:
    name: str
    moves: tuple[tuple[int, int], ...]
    side_to_move: int
    tags: tuple[str, ...]


@dataclass(frozen=True)
class MatchTask:
    case_index: int
    case: MatchCase
    engine_a_side: int


def side_for_ply_index(index: int) -> int:
    return BLACK if index % 2 == 0 else WHITE


def side_to_move_after(moves: list[tuple[int, int]] | tuple[tuple[int, int], ...]) -> int:
    return BLACK if len(moves) % 2 == 0 else WHITE


def parse_side_value(raw: Any) -> int:
    if isinstance(raw, str):
        parsed = parse_side_name(raw.lower())
        if parsed is None:
            raise ValueError(f"invalid side: {raw}")
        return parsed
    if raw in (BLACK, WHITE):
        return int(raw)
    raise ValueError(f"invalid side: {raw}")


def normalize_case_move(raw: Any, index: int) -> tuple[int, int]:
    expected_side = side_for_ply_index(index)
    if isinstance(raw, dict):
        x = int(raw["x"])
        y = int(raw["y"])
        if "side" in raw and parse_side_value(raw["side"]) != expected_side:
            raise ValueError(f"move {index + 1} side does not match alternating order")
        return (x, y)
    if isinstance(raw, (list, tuple)) and len(raw) >= 2:
        return (int(raw[0]), int(raw[1]))
    raise ValueError(f"invalid move at index {index}: {raw}")


def validate_prefix(moves: tuple[tuple[int, int], ...]) -> None:
    seen: set[tuple[int, int]] = set()
    prefix: list[dict[str, Any]] = []
    for index, (x, y) in enumerate(moves):
        if not in_bounds(x, y):
            raise ValueError(f"move {index + 1} out of bounds: {(x, y)}")
        if (x, y) in seen:
            raise ValueError(f"move {index + 1} repeats occupied point: {(x, y)}")
        side = side_for_ply_index(index)
        move = {"x": x, "y": y, "side": side}
        prefix.append(move)
        seen.add((x, y))
        if winner_after(prefix, x, y, side):
            raise ValueError(f"case is already terminal at move {index + 1}")


def parse_match_case(raw: dict[str, Any], fallback_name: str) -> MatchCase:
    if "moves" not in raw:
        raise ValueError("case requires moves")
    moves = tuple(normalize_case_move(move, index) for index, move in enumerate(raw["moves"]))
    validate_prefix(moves)
    expected_side = side_to_move_after(moves)
    if "side_to_move" in raw:
        side_to_move = parse_side_value(raw["side_to_move"])
        if side_to_move != expected_side:
            raise ValueError(
                f"side_to_move {raw['side_to_move']} does not match {len(moves)} moves"
            )
    else:
        side_to_move = expected_side
    tags = tuple(str(tag) for tag in raw.get("tags", []))
    name = str(raw.get("name") or fallback_name)
    return MatchCase(name=name, moves=moves, side_to_move=side_to_move, tags=tags)


def load_case_file(path: Path) -> list[MatchCase]:
    text = path.read_text(encoding="utf-8")
    stripped = text.lstrip()
    if not stripped:
        return []
    if stripped.startswith("["):
        records = json.loads(text)
    else:
        records = [json.loads(line) for line in text.splitlines() if line.strip()]
    cases = []
    for index, raw in enumerate(records):
        try:
            cases.append(parse_match_case(raw, f"{path.stem}_{index}"))
        except Exception as exc:
            raise ValueError(f"{path}:{index + 1}: {exc}") from exc
    return cases


def opening_cases(opening_set: str) -> list[MatchCase]:
    cases = []
    for index, (x, y) in enumerate(OPENING_SETS[opening_set]):
        cases.append(
            MatchCase(
                name=f"opening_{opening_set}_{index}_{x}_{y}",
                moves=((x, y),),
                side_to_move=WHITE,
                tags=("opening", f"opening_set_{opening_set}"),
            )
        )
    return cases


def run_match_task(
    task: MatchTask,
    *,
    engine_a: EngineSpec,
    engine_b: EngineSpec,
    max_moves: int,
    move_timeout_sec: float,
    game_timeout_sec: float,
    rule: str,
    referee_command: str,
    referee_cwd: Path,
) -> dict[str, Any]:
    game_started = time.monotonic()
    game_deadline = game_started + game_timeout_sec if game_timeout_sec > 0 else None
    engines = {
        engine_a.name: GomocupEngine(
            name=engine_a.name,
            command=engine_a.command,
            cwd=engine_a.cwd,
            info=engine_a.info,
            restart_each_move=engine_a.restart_each_move,
        ),
        engine_b.name: GomocupEngine(
            name=engine_b.name,
            command=engine_b.command,
            cwd=engine_b.cwd,
            info=engine_b.info,
            restart_each_move=engine_b.restart_each_move,
        ),
    }
    side_to_engine = {
        task.engine_a_side: engine_a.name,
        opposite(task.engine_a_side): engine_b.name,
    }
    moves: list[dict[str, Any]] = []
    occupied: set[tuple[int, int]] = set()
    times_ms = {engine_a.name: [], engine_b.name: []}
    winner_engine: str | None = None
    winner_side: int | None = None
    termination: str | None = None
    error: str | None = None
    referee = (
        RenjuReferee(referee_command, referee_cwd) if rule == "renju" else None
    )

    try:
        for index, (x, y) in enumerate(task.case.moves):
            side = side_for_ply_index(index)
            moves.append(
                {
                    "ply": index + 1,
                    "x": x,
                    "y": y,
                    "side": side,
                    "engine": side_to_engine[side],
                    "opening": True,
                    "preset": True,
                    "elapsed_ms": 0.0,
                }
            )
            occupied.add((x, y))
        side = task.case.side_to_move

        while len(moves) < max_moves:
            engine_name = side_to_engine[side]
            remaining_game = (
                game_deadline - time.monotonic() if game_deadline is not None else None
            )
            if remaining_game is not None and remaining_game <= 0:
                error = f"game timeout after {game_timeout_sec:.1f}s"
                winner_engine = "timeout"
                termination = "game_timeout"
                break
            game_limits_move = remaining_game is not None and (
                move_timeout_sec <= 0 or remaining_game < move_timeout_sec
            )
            try:
                (mx, my), elapsed_ms, messages = engines[engine_name].move(
                    moves,
                    side,
                    remaining_game if game_limits_move else move_timeout_sec,
                )
            except TimeoutError as exc:
                if game_limits_move:
                    winner_engine = "timeout"
                    termination = "game_timeout"
                    error = f"game timeout after {game_timeout_sec:.1f}s"
                    break
                error = str(exc)
                winner_engine = side_to_engine[opposite(side)]
                winner_side = opposite(side)
                termination = "move_timeout"
                break
            except Exception as exc:
                error = str(exc)
                winner_engine = side_to_engine[opposite(side)]
                winner_side = opposite(side)
                termination = "error"
                break
            if not in_bounds(mx, my):
                error = f"{engine_name} returned out-of-bounds move {(mx, my)}"
                winner_engine = side_to_engine[opposite(side)]
                winner_side = opposite(side)
                termination = "illegal_move"
                break
            if (mx, my) in occupied:
                error = f"{engine_name} returned occupied move {(mx, my)}"
                winner_engine = side_to_engine[opposite(side)]
                winner_side = opposite(side)
                termination = "illegal_move"
                break

            referee_result = None
            if referee is not None:
                try:
                    referee_result = referee.judge(moves, (mx, my), side, game_deadline)
                except TimeoutError:
                    winner_engine = "timeout"
                    termination = "game_timeout"
                    error = f"game timeout after {game_timeout_sec:.1f}s"
                    break
                except Exception as exc:
                    termination = "referee_error"
                    error = str(exc)
                    break
            if referee_result is not None and not referee_result["legal"]:
                forbidden = referee_result.get("forbidden_kind")
                error = f"{engine_name} played forbidden move {(mx, my)}: {forbidden}"
                winner_engine = side_to_engine[opposite(side)]
                winner_side = opposite(side)
                termination = "illegal_move"
                break

            move = {
                "ply": len(moves) + 1,
                "x": mx,
                "y": my,
                "side": side,
                "engine": engine_name,
                "opening": False,
                "elapsed_ms": round(elapsed_ms, 3),
            }
            if messages:
                move["messages"] = messages
                tt_generation = next(
                    (message for message in messages if message.get("kind") == "tt_generation"),
                    None,
                )
                if tt_generation is not None:
                    move["tt_generation"] = {
                        "current": int(tt_generation.get("current", 0)),
                        "old": int(tt_generation.get("old", 0)),
                    }
            moves.append(move)
            occupied.add((mx, my))
            times_ms[engine_name].append(elapsed_ms)

            won = (
                referee_result is not None and referee_result["winner"] == side
            ) or (
                referee_result is None and winner_after(moves, mx, my, side)
            )
            if won:
                winner_engine = engine_name
                winner_side = side
                termination = "win"
                break
            side = opposite(side)

        if winner_engine is None and len(moves) >= max_moves:
            winner_engine = "draw"
            termination = (
                "board_full_draw"
                if len(moves) >= BOARD_SIZE * BOARD_SIZE
                else "max_moves_cap"
            )
        elapsed_s = time.monotonic() - game_started
    finally:
        for engine in engines.values():
            engine.close()
        if referee is not None:
            referee.close()

    return {
        "case_index": task.case_index,
        "case_name": task.case.name,
        "case_tags": list(task.case.tags),
        "prefix_plies": len(task.case.moves),
        "engine_a_side": side_name(task.engine_a_side),
        "engine_b_side": side_name(opposite(task.engine_a_side)),
        "winner_engine": winner_engine,
        "winner_side": None if winner_side is None else side_name(winner_side),
        "termination": termination,
        "error": error,
        "plies": len(moves),
        "elapsed_s": round(elapsed_s, 3),
        "avg_ms": {
            name: round(sum(values) / len(values), 3) if values else 0.0
            for name, values in times_ms.items()
        },
        "max_ms": {
            name: round(max(values), 3) if values else 0.0 for name, values in times_ms.items()
        },
        "moves": moves,
    }


INCOMPLETE_TERMINATIONS = {"max_moves_cap", "game_timeout", "referee_error"}


def elo_from_score(score: float) -> float | None:
    if score <= 0.0 or score >= 1.0:
        return None
    return round(-400.0 * math.log10(1.0 / score - 1.0), 2)


def summarize_paired(
    games: list[dict[str, Any]],
    engine_names: tuple[str, str],
) -> dict[str, Any]:
    engine_a, engine_b = engine_names
    by_case: dict[int, dict[str, dict[str, Any]]] = {}
    for game in games:
        case_idx = game.get("case_index")
        side = game.get("engine_a_side")
        if case_idx is None or side not in ("black", "white"):
            continue
        by_case.setdefault(int(case_idx), {})[side] = game

    def points_for_a(game: dict[str, Any]) -> float | None:
        if game.get("termination") in INCOMPLETE_TERMINATIONS:
            return None
        winner = game.get("winner_engine")
        if winner == engine_a:
            return 1.0
        if winner == engine_b:
            return 0.0
        if winner == "draw":
            return 0.5
        return None

    pentanomial = {"WW": 0, "WD": 0, "WL_or_DD": 0, "LD": 0, "LL": 0}
    pair_scores: list[float] = []
    incomplete_pairs = 0
    capped_pairs = 0
    for pair in by_case.values():
        if "black" not in pair or "white" not in pair:
            continue
        g_black = pair["black"]
        g_white = pair["white"]
        p_black = points_for_a(g_black)
        p_white = points_for_a(g_white)
        if p_black is None or p_white is None:
            incomplete_pairs += 1
            if (
                g_black.get("termination") == "max_moves_cap"
                or g_white.get("termination") == "max_moves_cap"
            ):
                capped_pairs += 1
            continue
        total = p_black + p_white
        if total == 2.0:
            pentanomial["WW"] += 1
        elif total == 1.5:
            pentanomial["WD"] += 1
        elif total == 1.0:
            pentanomial["WL_or_DD"] += 1
        elif total == 0.5:
            pentanomial["LD"] += 1
        else:
            pentanomial["LL"] += 1
        pair_scores.append(total / 2.0)

    n = len(pair_scores)
    if n == 0:
        return {
            "pairs": 0,
            "incomplete_pairs": incomplete_pairs,
            "capped_pairs": capped_pairs,
            "pentanomial": pentanomial,
            "score_pct": None,
            "ci95_pct": None,
            "elo": None,
            "elo_ci95_low": None,
            "elo_ci95_high": None,
        }

    mean = sum(pair_scores) / n
    if n < 2:
        return {
            "pairs": n,
            "incomplete_pairs": incomplete_pairs,
            "capped_pairs": capped_pairs,
            "pentanomial": pentanomial,
            "score_pct": round(mean * 100.0, 2),
            "ci95_pct": None,
            "elo": elo_from_score(mean),
            "elo_ci95_low": None,
            "elo_ci95_high": None,
        }

    sample_var = sum((s - mean) ** 2 for s in pair_scores) / (n - 1)
    # Regularize pentanomial variance with a weak symmetric Jeffreys prior
    # (0.5 pseudo-count per bucket) so small-N or all-tied samples never
    # collapse to a misleading ±0.0% confidence interval.
    prior = 0.5
    bucket_values = (
        (0.0, pentanomial["LL"]),
        (0.25, pentanomial["LD"]),
        (0.5, pentanomial["WL_or_DD"]),
        (0.75, pentanomial["WD"]),
        (1.0, pentanomial["WW"]),
    )
    reg_total = n + prior * len(bucket_values)
    reg_mean = sum(val * (count + prior) for val, count in bucket_values) / reg_total
    reg_var = (
        sum(((val - reg_mean) ** 2) * (count + prior) for val, count in bucket_values)
        / reg_total
    )
    stderr = math.sqrt(max(sample_var, reg_var) / n)
    margin = 1.96 * stderr
    return {
        "pairs": n,
        "incomplete_pairs": incomplete_pairs,
        "capped_pairs": capped_pairs,
        "pentanomial": pentanomial,
        "score_pct": round(mean * 100.0, 2),
        "ci95_pct": round(margin * 100.0, 2),
        "elo": elo_from_score(mean),
        "elo_ci95_low": elo_from_score(mean - margin),
        "elo_ci95_high": elo_from_score(mean + margin),
    }


def summarize(games: list[dict[str, Any]], engine_names: tuple[str, str]) -> dict[str, Any]:
    wins = {engine_names[0]: 0, engine_names[1]: 0, "draw": 0, "timeout": 0}
    terminations: dict[str, int] = {}
    for game in games:
        winner = game["winner_engine"]
        if winner in wins:
            wins[winner] += 1
        term = game.get("termination")
        if term is not None:
            terminations[term] = terminations.get(term, 0) + 1
    all_times = {engine_names[0]: [], engine_names[1]: []}
    tt_generation = {
        engine_names[0]: {"current": 0, "old": 0, "moves": 0, "old_pct": 0.0},
        engine_names[1]: {"current": 0, "old": 0, "moves": 0, "old_pct": 0.0},
    }
    for game in games:
        for move in game["moves"]:
            if not move.get("opening"):
                all_times[move["engine"]].append(float(move["elapsed_ms"]))
                generation = move.get("tt_generation")
                if generation is not None:
                    stats = tt_generation[move["engine"]]
                    stats["current"] += int(generation.get("current", 0))
                    stats["old"] += int(generation.get("old", 0))
                    stats["moves"] += 1
    timing = {}
    for name, values in all_times.items():
        timing[name] = {
            "avg_ms": round(sum(values) / len(values), 3) if values else 0.0,
            "median_ms": round(median(values), 3) if values else 0.0,
            "p95_ms": round(percentile(values, 0.95), 3) if values else 0.0,
            "max_ms": round(max(values), 3) if values else 0.0,
            "moves": len(values),
        }
        total_hints = tt_generation[name]["current"] + tt_generation[name]["old"]
        tt_generation[name]["old_pct"] = (
            round(100.0 * tt_generation[name]["old"] / total_hints, 3)
            if total_hints
            else 0.0
        )
    return {
        "wins": wins,
        "errors": sum(1 for game in games if game.get("error")),
        "terminations": terminations,
        "paired": summarize_paired(games, engine_names),
        "timing": timing,
        "tt_generation": tt_generation,
    }


def print_progress(done: int, total: int, game: dict[str, Any]) -> None:
    print(
        "[{done}/{total}] case={idx} {name} a_side={a_side} "
        "winner={winner} plies={plies} elapsed={elapsed:.1f}s error={error}".format(
            done=done,
            total=total,
            idx=game["case_index"],
            name=game["case_name"],
            a_side=game["engine_a_side"],
            winner=game["winner_engine"],
            plies=game["plies"],
            elapsed=float(game.get("elapsed_s", 0.0)),
            error=game.get("error") or "-",
        ),
        flush=True,
    )


def parse_args() -> argparse.Namespace:
    root = repo_root()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--opening-set", choices=sorted(OPENING_SETS), default="9")
    parser.add_argument("--case-file", type=Path, help="JSONL/JSON match case file")
    parser.add_argument(
        "--tag",
        action="append",
        default=[],
        help="require case tag; may be repeated",
    )
    parser.add_argument("--opening-index", type=int, help="filter one opening/case index")
    parser.add_argument(
        "--engine-a-side",
        choices=["black", "white", "both"],
        default="both",
        help="filter which side engine A plays",
    )
    parser.add_argument("--limit-openings", type=int)
    parser.add_argument("--limit-cases", type=int)
    parser.add_argument("--jobs", type=int, default=18)
    parser.add_argument("--max-moves", type=int, default=DEFAULT_MAX_MOVES)
    parser.add_argument("--move-timeout-sec", type=float, default=DEFAULT_MOVE_TIMEOUT_SEC)
    parser.add_argument("--game-timeout-sec", type=float, default=DEFAULT_GAME_TIMEOUT_SEC)
    parser.add_argument("--output", type=Path, default=Path("/tmp/gomocup_match.json"))
    parser.add_argument("--engine-a-name", default="engine_a")
    parser.add_argument("--engine-b-name", default="engine_b")
    parser.add_argument(
        "--engine-a-command",
        default=str(root / "target" / "release" / "gomocup_engine"),
    )
    parser.add_argument(
        "--engine-b-command",
        default=str(root / "target" / "release" / "gomocup_engine"),
    )
    parser.add_argument("--engine-a-cwd", type=Path, default=root)
    parser.add_argument("--engine-b-cwd", type=Path, default=root)
    parser.add_argument("--engine-a-info", action="append", default=[])
    parser.add_argument("--engine-b-info", action="append", default=[])
    parser.add_argument("--rule", choices=["freestyle", "renju"], default="freestyle")
    parser.add_argument(
        "--referee-command",
        default=str(root / "target" / "release" / "renju_referee"),
    )
    parser.add_argument("--referee-cwd", type=Path, default=root)
    parser.add_argument(
        "--reuse-engine-state",
        action="store_true",
        help="do not RESTART before every move; preserves searcher state for TT tracing",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if args.engine_a_name == args.engine_b_name:
        raise SystemExit("engine names must be distinct")
    if args.engine_a_name in RESERVED_WINNERS or args.engine_b_name in RESERVED_WINNERS:
        raise SystemExit(f"engine names cannot be one of: {sorted(RESERVED_WINNERS)}")

    engine_a = EngineSpec(
        name=args.engine_a_name,
        command=args.engine_a_command,
        cwd=args.engine_a_cwd.expanduser().resolve(),
        info=parse_info(args.engine_a_info),
        restart_each_move=not args.reuse_engine_state,
    )
    engine_b = EngineSpec(
        name=args.engine_b_name,
        command=args.engine_b_command,
        cwd=args.engine_b_cwd.expanduser().resolve(),
        info=parse_info(args.engine_b_info),
        restart_each_move=not args.reuse_engine_state,
    )
    if args.rule == "renju":
        if not any(key.lower() == "rule" for key, _value in engine_a.info):
            engine_a.info.append(("rule", "4"))
        if not any(key.lower() == "rule" for key, _value in engine_b.info):
            engine_b.info.append(("rule", "4"))
        check_command(
            args.referee_command,
            args.referee_cwd.expanduser().resolve(),
            "renju referee",
        )
    check_command(engine_a.command, engine_a.cwd, engine_a.name)
    check_command(engine_b.command, engine_b.cwd, engine_b.name)
    same_configuration = (
        shlex.split(engine_a.command) == shlex.split(engine_b.command)
        and engine_a.cwd == engine_b.cwd
        and engine_a.info == engine_b.info
    )
    if same_configuration:
        print("Identical engine configurations. This run is a self-play smoke test.", flush=True)

    if args.case_file is not None:
        cases = load_case_file(args.case_file.expanduser().resolve())
        case_source = str(args.case_file)
    else:
        cases = opening_cases(args.opening_set)
        case_source = f"opening_set:{args.opening_set}"
    indexed_cases = list(enumerate(cases))
    if args.tag:
        required_tags = set(args.tag)
        indexed_cases = [
            (index, case)
            for index, case in indexed_cases
            if required_tags.issubset(set(case.tags))
        ]
    if args.opening_index is not None:
        indexed_cases = [
            (index, case)
            for index, case in indexed_cases
            if index == args.opening_index
        ]
        if not indexed_cases:
            raise SystemExit(
                f"opening/case index {args.opening_index} not found in {case_source}"
            )
    limit_cases = args.limit_cases if args.limit_cases is not None else args.limit_openings
    if limit_cases is not None:
        indexed_cases = indexed_cases[: max(0, limit_cases)]
    if not indexed_cases:
        raise SystemExit(f"no match cases selected from {case_source}")

    engine_a_sides = [BLACK, WHITE]
    if args.engine_a_side != "both":
        parsed_side = parse_side_name(args.engine_a_side)
        assert parsed_side is not None
        engine_a_sides = [parsed_side]
    tasks = [
        MatchTask(index, case, engine_a_side)
        for index, case in indexed_cases
        for engine_a_side in engine_a_sides
    ]

    started = time.perf_counter()
    games: list[dict[str, Any]] = []
    jobs = max(1, args.jobs)
    if jobs == 1:
        for task in tasks:
            games.append(
                run_match_task(
                    task,
                    engine_a=engine_a,
                    engine_b=engine_b,
                    max_moves=args.max_moves,
                    move_timeout_sec=args.move_timeout_sec,
                    game_timeout_sec=args.game_timeout_sec,
                    rule=args.rule,
                    referee_command=args.referee_command,
                    referee_cwd=args.referee_cwd.expanduser().resolve(),
                )
            )
            print_progress(len(games), len(tasks), games[-1])
    else:
        with ProcessPoolExecutor(max_workers=jobs) as pool:
            futures = {
                pool.submit(
                    run_match_task,
                    task,
                    engine_a=engine_a,
                    engine_b=engine_b,
                    max_moves=args.max_moves,
                    move_timeout_sec=args.move_timeout_sec,
                    game_timeout_sec=args.game_timeout_sec,
                    rule=args.rule,
                    referee_command=args.referee_command,
                    referee_cwd=args.referee_cwd.expanduser().resolve(),
                ): index
                for index, task in enumerate(tasks)
            }
            indexed: list[tuple[int, dict[str, Any]]] = []
            done_count = 0
            for future in as_completed(futures):
                result = future.result()
                indexed.append((futures[future], result))
                done_count += 1
                print_progress(done_count, len(tasks), result)
            games = [game for _, game in sorted(indexed, key=lambda item: item[0])]

    result = {
        "matchup": f"{engine_a.name}_vs_{engine_b.name}",
        "settings": {
            "case_source": case_source,
            "same_configuration": same_configuration,
            "opening_set": None if args.case_file else args.opening_set,
            "case_file": None if args.case_file is None else str(args.case_file),
            "tags": args.tag,
            "jobs": jobs,
            "max_moves": args.max_moves,
            "move_timeout_sec": args.move_timeout_sec,
            "game_timeout_sec": args.game_timeout_sec,
            "rule": args.rule,
            "referee_command": args.referee_command if args.rule == "renju" else None,
            "engine_a": {
                "name": engine_a.name,
                "command": engine_a.command,
                "cwd": str(engine_a.cwd),
                "info": engine_a.info,
                "restart_each_move": engine_a.restart_each_move,
            },
            "engine_b": {
                "name": engine_b.name,
                "command": engine_b.command,
                "cwd": str(engine_b.cwd),
                "info": engine_b.info,
                "restart_each_move": engine_b.restart_each_move,
            },
        },
        "summary": summarize(games, (engine_a.name, engine_b.name)),
        "games": games,
        "elapsed_s": round(time.perf_counter() - started, 3),
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2, ensure_ascii=False), encoding="utf-8")

    print(json.dumps({"summary": result["summary"], "elapsed_s": result["elapsed_s"]}, indent=2))
    print(f"wrote {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
