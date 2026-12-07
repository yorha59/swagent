#!/usr/bin/env python3
"""Replay operator-authored Switch regression steps from a Mac (Python + Pillow).

  python3 scripts/mine_replay.py inspect --host SWITCH_HOST
  python3 scripts/mine_replay.py tap-and-observe --host SWITCH_HOST --button L+R
  python3 scripts/mine_replay.py run --host SWITCH_HOST scenario.json
  python3 scripts/mine_replay.py evaluate scenario.json frame.jpg

Scenario JSON example (substitute your own screenshots and labels):
  {"steps": [{"label": "your stage",
              "start": {"template": "before.jpg", "crop": [0, 0, 400, 180]},
              "already_done": {"template": "after.jpg", "crop": [0, 0, 400, 180]},
              "command": "controller tap A 100", "timeout": 8}]}

Templates are full captures, with paths relative to the scenario file. Optional
crops are Pillow boxes [left, top, right, bottom), applied to template and frame.
Optional threshold (default 0.99) is 1 minus mean absolute RGB error / 255.
Choose distinctive regions and check scores with evaluate. Replay polls only
while the start matches and both signature regions remain close to the pre-tap
image. Exactly one target match is required to skip or verify. Unknown states
preserve the full frame plus any configured crops that fit.

Inspect captures the screen without attaching a controller. The Switch writes
its fixed screenshot file during capture. Discovery attaches a controller,
captures before, taps once, waits briefly, and captures after. It makes no
state judgment. Controller commands require the 1.37 sysmodule API and support
button/chord input only. RS is a right-stick click.

Live modes print a JSON result with a unique evidence directory containing
JPEGs and trace.jsonl. Evaluate prints JSON and reads local files only.
Exit codes: 0 completed, 1 stopped or failed, 2 invalid CLI usage, 130 interrupted.
"""

import argparse
from contextlib import suppress
from dataclasses import dataclass
import hashlib
from io import BytesIO
import json
import re
import socket
from pathlib import Path
import tempfile
import time

from PIL import Image, ImageChops, ImageStat


BUTTONS = frozenset("A B L R RS DUP DDOWN DLEFT DRIGHT".split())
MAX_JPEG = 512 * 1024
DEFAULT_TIMEOUT = 8
POLL_INTERVAL = 0.25


class ReplayError(Exception):
    pass


def remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError("deadline expired")
    return seconds


def tap_command(button, ms):
    parts = button.split("+")
    if not BUTTONS.issuperset(parts) or len(set(parts)) != len(parts):
        raise ValueError(f"unsupported button or chord: {button!r}")
    if not 20 <= ms <= 250:
        raise ValueError("tap duration must be 20..250 ms")
    return f"controller tap {button} {ms}"


def parse_command(command):
    if isinstance(command, str):
        match = re.fullmatch(r"controller tap ([A-Z+]+)(?: ([0-9]{1,3}))?", command)
        if match:
            button, ms = match.groups()
            return tap_command(button, int(ms) if ms else 100)
    raise ValueError("expected command 'controller tap BUTTON[+BUTTON...] [MS]'")


class Session:
    """One CRLF/binary stream and one controller owner for a live invocation."""

    def __init__(self, sock, trace):
        self.sock = sock
        self.trace = trace
        self.buffer = bytearray()
        self.synchronized = True
        self.owns_controller = False

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        try:
            # EOF revokes ownership if a reply was incomplete or unexpected.
            if self.owns_controller and self.synchronized:
                self.expect("controller disconnect", b"controller: disconnected",
                            time.monotonic() + 2)
        except (OSError, ReplayError) as cleanup_error:
            if exc is None:
                raise
            with suppress(OSError):
                self.trace("cleanup_error", error=str(cleanup_error))
        finally:
            self.sock.close()
            with suppress(OSError):
                self.trace("connection_closed")

    def send(self, command, deadline):
        self.trace("command", command=command)
        self.sock.settimeout(remaining(deadline))
        self.synchronized = False
        self.sock.sendall(command.encode("ascii") + b"\r\n")

    def receive(self, deadline):
        self.sock.settimeout(remaining(deadline))
        data = self.sock.recv(65536)
        if not data:
            raise ReplayError("unexpected EOF in Switch response")
        self.buffer.extend(data)

    def line(self, deadline):
        while True:
            end = self.buffer.find(b"\r\n", 0, 513)
            if end >= 0:
                line = bytes(self.buffer[:end])
                del self.buffer[:end + 2]
                return line
            if len(self.buffer) >= 513:
                raise ReplayError("oversized Switch response line")
            self.receive(deadline)

    def expect(self, command, expected, deadline):
        self.send(command, deadline)
        reply = self.line(deadline)
        if reply != expected:
            raise ReplayError(f"{command}: unexpected reply {reply!r}")
        self.synchronized = True
        if command == "controller connect":
            self.owns_controller = True
        self.trace("reply", command=command, reply=reply.decode("ascii"))

    def connect_controller(self, deadline):
        if not self.owns_controller:
            self.expect("controller connect", b"controller: connected", deadline)
            return True
        return False

    def tap(self, command, deadline):
        try:
            self.expect(command, b"controller: ok", deadline)
        except (OSError, ReplayError) as error:
            raise ReplayError(f"tap outcome unconfirmed: {error}") from error

    def screenshot(self, deadline):
        self.send("shot", deadline)
        reply = self.line(deadline)
        shot = re.fullmatch(rb"shot: ok ([0-9]{1,6}) md5=([0-9a-fA-F]{32})", reply)
        if not shot or not 4 <= int(shot[1]) <= MAX_JPEG:
            raise ReplayError(f"invalid shot response {reply!r}")
        size = int(shot[1])
        self.send("cat /switch/swagent.jpg", deadline)
        reply = self.line(deadline)
        cat = re.fullmatch(rb"cat: begin ([0-9]{1,6})", reply)
        if not cat or int(cat[1]) != size:
            raise ReplayError(f"cat size or header differs from shot: {reply!r}")
        while len(self.buffer) < size:
            self.receive(deadline)
        jpeg = bytes(self.buffer[:size])
        del self.buffer[:size]
        footer = self.line(deadline)
        if footer != b"cat: end":
            raise ReplayError(f"invalid cat footer {footer!r}")
        if hashlib.md5(jpeg).hexdigest().encode("ascii") != shot[2].lower():
            raise ReplayError("screenshot MD5 differs from shot")
        if not jpeg.startswith(b"\xff\xd8") or not jpeg.endswith(b"\xff\xd9"):
            raise ReplayError("invalid screenshot JPEG markers")
        self.synchronized = True
        self.trace("screenshot_verified", size=size, md5=shot[2].decode("ascii").lower())
        return jpeg


def rgb_image(source):
    with Image.open(source) as image:
        return image.convert("RGB")


def region(image, crop):
    if crop is None:
        return image
    if crop[2] <= image.width and crop[3] <= image.height:
        return image.crop(crop)
    return None


def similarity(first, second):
    if first is None or second is None or first.size != second.size:
        return None
    channel_means = ImageStat.Stat(ImageChops.difference(first, second)).mean
    return 1 - sum(channel_means) / (3 * 255)


@dataclass
class Signature:
    template: Image.Image
    crop: tuple | None
    threshold: float

    def score(self, frame):
        return similarity(self.template, region(frame, self.crop))

    def matches(self, score):
        return score is not None and score >= self.threshold


@dataclass
class Step:
    label: str
    start: Signature
    already_done: Signature
    command: str
    timeout: float

    def classify(self, frame):
        start = self.start.score(frame)
        done = self.already_done.score(frame)
        if start is None or done is None:
            state = "unknown"
        elif self.already_done.matches(done):
            state = "ambiguous" if self.start.matches(start) else "already_done"
        else:
            state = "start" if self.start.matches(start) else "unknown"
        return {"state": state, "start_score": start, "already_done_score": done}

    def unchanged(self, before, after):
        for signature in (self.start, self.already_done):
            score = similarity(region(before, signature.crop), region(after, signature.crop))
            if not signature.matches(score):
                return False
        return True


def fields(obj, required, optional=()):
    if not isinstance(obj, dict) or not set(required) <= obj.keys() <= set(required) | set(optional):
        raise ValueError(f"expected fields {', '.join(required)}"
                         + (f" with optional {', '.join(optional)}" if optional else ""))


def unique_object(pairs):
    obj = {}
    for name, value in pairs:
        if name in obj:
            raise ValueError(f"duplicate JSON field {name!r}")
        obj[name] = value
    return obj


def load_signature(obj, directory):
    fields(obj, ("template",), ("crop", "threshold"))
    path = obj["template"]
    if not isinstance(path, str) or not path:
        raise ValueError("template must be an image path")
    crop = obj.get("crop")
    if "crop" in obj:
        if (not isinstance(crop, list) or len(crop) != 4
                or any(type(value) is not int for value in crop)
                or not (0 <= crop[0] < crop[2] and 0 <= crop[1] < crop[3])):
            raise ValueError("crop must be [left, top, right, bottom] with positive area")
        crop = tuple(crop)
    threshold = obj.get("threshold", 0.99)
    if type(threshold) not in (int, float) or not 0 < threshold <= 1:
        raise ValueError("threshold must be greater than 0 and at most 1")
    template = region(rgb_image(directory / path), crop)
    if template is None:
        raise ValueError(f"crop exceeds template bounds: {path}")
    return Signature(template, crop, threshold)


def load_steps(path):
    with path.open(encoding="utf-8") as source:
        scenario = json.load(source, object_pairs_hook=unique_object)
    fields(scenario, ("steps",))
    if not isinstance(scenario["steps"], list) or not scenario["steps"]:
        raise ValueError("steps must be a nonempty list")
    steps = []
    for index, obj in enumerate(scenario["steps"], 1):
        try:
            fields(obj, ("start", "already_done", "command", "timeout"), ("label",))
            label = obj.get("label", str(index))
            if not isinstance(label, str) or not label.strip():
                raise ValueError("label must be a nonempty string")
            timeout = obj["timeout"]
            if type(timeout) not in (int, float) or not 0 < timeout <= 60:
                raise ValueError("step timeout must be greater than 0 and at most 60 seconds")
            steps.append(Step(label, load_signature(obj["start"], path.parent),
                              load_signature(obj["already_done"], path.parent),
                              parse_command(obj["command"]), timeout))
        except (OSError, ValueError) as error:
            raise ValueError(f"step {index}: {error}") from error
    return steps


class Evidence:
    def __init__(self, root):
        root.mkdir(parents=True, exist_ok=True)
        self.path = Path(tempfile.mkdtemp(prefix="mine-replay-", dir=root.resolve()))
        self.trace_path = self.path / "trace.jsonl"
        self.last_frame = None
        self.count = 0
        self.started = time.monotonic()

    def trace(self, event, **fields):
        record = {"event": event, "elapsed": round(time.monotonic() - self.started, 3), **fields}
        with self.trace_path.open("a", encoding="utf-8") as output:
            output.write(json.dumps(record) + "\n")

    def capture(self, session, deadline, phase, **fields):
        jpeg = session.screenshot(deadline)
        self.count += 1
        path = self.path / f"{self.count:03d}-{phase}.jpg"
        path.write_bytes(jpeg)
        self.last_frame = str(path)
        self.trace("frame", frame=str(path), phase=phase, **fields)
        return rgb_image(BytesIO(jpeg)), path

    def stopped(self, step, frame, path, reason):
        crops = {}
        for name, signature in (("start", step.start), ("already_done", step.already_done)):
            if signature.crop is not None:
                cropped = region(frame, signature.crop)
                if cropped is not None:
                    crop_path = path.with_name(f"{path.stem}-{name}.png")
                    cropped.save(crop_path)
                    crops[name] = str(crop_path)
        return {"status": reason, "label": step.label, "frame": str(path), "crops": crops}


def run_step(session, evidence, step, index):
    deadline = time.monotonic() + step.timeout

    def observe(phase):
        frame, path = evidence.capture(session, deadline, phase, step=index, label=step.label)
        decision = step.classify(frame)
        evidence.trace("classification", step=index, label=step.label, frame=str(path), **decision)
        return frame, path, decision["state"]

    before, path, state = observe("before")
    if state == "start" and session.connect_controller(deadline):
        # Attaching can change the screen. Check again with the controller owned.
        before, path, state = observe("after-connect")
    if state == "already_done":
        evidence.trace("skipped", step=index, label=step.label, frame=str(path))
        return None
    if state != "start":
        return evidence.stopped(step, before, path, state)

    session.tap(step.command, deadline)
    delay = 0
    while deadline - time.monotonic() > delay:
        if delay:
            time.sleep(delay)
        after, path, state = observe("after")
        if state == "already_done":
            evidence.trace("verified", step=index, label=step.label, frame=str(path))
            return None
        if state != "start" or not step.unchanged(before, after):
            reason = "ambiguous" if state == "ambiguous" else "unknown"
            return evidence.stopped(step, after, path, reason)
        delay = POLL_INTERVAL
    return {"status": "unchanged" if delay else "timeout", "label": step.label,
            "frame": str(path)}


def live(args, evidence, steps, command):
    evidence.trace("start", mode=args.mode, host=args.host, port=args.port)
    sock = socket.create_connection((args.host, args.port), timeout=args.timeout)
    with Session(sock, evidence.trace) as session:
        if args.mode == "inspect":
            _, path = evidence.capture(session, time.monotonic() + args.timeout, "inspect")
            return {"status": "inspected", "frame": str(path)}
        if args.mode == "tap-and-observe":
            deadline = time.monotonic() + args.timeout
            session.connect_controller(deadline)
            _, before = evidence.capture(session, deadline, "before")
            if remaining(deadline) <= args.settle:
                raise TimeoutError("insufficient time for post-tap capture")
            session.tap(command, deadline)
            time.sleep(min(args.settle, remaining(deadline)))
            _, after = evidence.capture(session, deadline, "after")
            return {"status": "observed", "before": str(before), "after": str(after)}
        for index, step in enumerate(steps, 1):
            result = run_step(session, evidence, step, index)
            if result is not None:
                return {"step": index, **result}
        return {"status": "completed", "steps": len(steps)}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n", 1)[0],
                                     epilog=__doc__.split("\n\n", 1)[1],
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    modes = parser.add_subparsers(dest="mode", required=True)
    live_options = argparse.ArgumentParser(add_help=False)
    live_options.add_argument("--host", required=True)
    live_options.add_argument("--port", type=int, default=6000, help="command port (default 6000)")
    live_options.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT, metavar="SECONDS",
                              help="connection and discovery timeout (default 8, max 60)")
    live_options.add_argument("--evidence-dir", type=Path, default=Path("mine-replay-evidence"))
    modes.add_parser("inspect", parents=[live_options], help="capture without controller input")
    observe = modes.add_parser("tap-and-observe", parents=[live_options], help="capture around one tap")
    observe.add_argument("--button", required=True)
    observe.add_argument("--ms", type=int, default=100)
    observe.add_argument("--settle", type=float, default=0.35, metavar="SECONDS",
                         help="delay before the after frame (default 0.35, max 5)")
    replay = modes.add_parser("run", aliases=["replay"], parents=[live_options], help="run a scenario")
    replay.add_argument("scenario", type=Path)
    evaluate = modes.add_parser("evaluate", help="score a local frame against a scenario")
    evaluate.add_argument("scenario", type=Path)
    evaluate.add_argument("frame", type=Path)
    args = parser.parse_args(argv)
    evidence = None
    exit_code = 1
    try:
        steps = load_steps(args.scenario) if hasattr(args, "scenario") else None
        if args.mode == "evaluate":
            frame = rgb_image(args.frame)
            result = {"status": "evaluated", "frame": str(args.frame.resolve()),
                      "steps": [{"step": index, "label": step.label, **step.classify(frame)}
                                for index, step in enumerate(steps, 1)]}
        else:
            if not 1 <= args.port <= 65535:
                parser.error("--port must be in 1..65535")
            if not 0 < args.timeout <= 60:
                parser.error("--timeout must be greater than 0 and at most 60 seconds")
            command = None
            if args.mode == "tap-and-observe":
                if not 0 <= args.settle <= 5 or args.settle >= args.timeout:
                    parser.error("--settle must be in 0..5 seconds and below --timeout")
                try:
                    command = tap_command(args.button, args.ms)
                except ValueError as error:
                    parser.error(str(error))
            evidence = Evidence(args.evidence_dir)
            result = live(args, evidence, steps, command)
        if result["status"] in {"evaluated", "inspected", "observed", "completed"}:
            exit_code = 0
    except (OSError, ReplayError, ValueError, Image.DecompressionBombError) as error:
        result = {"status": "error", "error": str(error)}
    except KeyboardInterrupt:
        result = {"status": "interrupted"}
        exit_code = 130
    if evidence is not None:
        result["evidence_dir"] = str(evidence.path)
        result["trace"] = str(evidence.trace_path)
        if result["status"] in {"error", "interrupted"} and evidence.last_frame is not None:
            result["frame"] = evidence.last_frame
        try:
            evidence.trace("result", **result)
        except OSError as error:
            result["trace_error"] = str(error)
            if exit_code == 0:
                exit_code = 1
    print(json.dumps(result))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
