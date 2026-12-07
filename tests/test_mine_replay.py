"""Offline tests for mine_replay using scripted, fragmented TCP responses."""

from collections import deque
from contextlib import redirect_stdout
import hashlib
from io import BytesIO, StringIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from PIL import Image

from scripts import mine_replay as replay


SHOT = "shot"
CAT = "cat /switch/swagent.jpg"
CONNECT = ("controller connect", b"controller: connected\r\n")
TAP = ("controller tap A 100", b"controller: ok\r\n")
DISCONNECT = ("controller disconnect", b"controller: disconnected\r\n")


def jpeg(color, edge=None):
    image = Image.new("RGB", (32, 16), color)
    if edge is not None:
        image.paste(edge, (24, 0, 32, 16))
    output = BytesIO()
    image.save(output, "JPEG", quality=95)
    return output.getvalue()


def frames(data, *, size=None, digest=None, cat_size=None, footer=b"cat: end\r\n"):
    size = len(data) if size is None else size
    digest = hashlib.md5(data).hexdigest() if digest is None else digest
    cat_size = size if cat_size is None else cat_size
    return [
        (SHOT, f"shot: ok {size} md5={digest}\r\n".encode()),
        (CAT, f"cat: begin {cat_size}\r\n".encode() + data + footer),
    ]


class FakeSocket:
    def __init__(self, exchanges):
        self.exchanges = deque(exchanges)
        self.sent = []
        self.pending = b""
        self.closed = False

    def settimeout(self, seconds):
        assert seconds > 0

    def sendall(self, data):
        assert not self.closed
        assert not self.pending
        self.sent.append(data)
        expected, self.pending = self.exchanges.popleft()
        assert data == expected.encode("ascii") + b"\r\n", (data, expected)

    def recv(self, length):
        assert not self.closed
        if isinstance(self.pending, Exception):
            raise self.pending
        take = min(11, length)
        data, self.pending = self.pending[:take], self.pending[take:]
        return data

    def close(self):
        self.closed = True


class Clock:
    now = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, duration):
        self.now += duration


class ReplayTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.start = jpeg("black")
        self.done = jpeg("white")
        self.unknown = jpeg("magenta")
        (self.root / "start.jpg").write_bytes(self.start)
        (self.root / "done.jpg").write_bytes(self.done)
        self.scenario = self.root / "scenario.json"
        self.step = {
            "label": "operator label",
            "start": {"template": "start.jpg", "crop": [0, 0, 16, 16]},
            "already_done": {"template": "done.jpg", "crop": [0, 0, 16, 16]},
            "command": "controller tap A",
            "timeout": 0.55,
        }
        self.write_steps(self.step)

    def write_steps(self, *steps):
        self.scenario.write_text(json.dumps({"steps": steps}), encoding="utf-8")

    def invoke(self, args, sock=None):
        output = StringIO()
        clock = Clock()
        with (patch.object(replay.socket, "create_connection", return_value=sock) as connect,
              patch.object(replay, "time", clock), redirect_stdout(output)):
            if sock is not None:
                args = [*args, "--host", "example.invalid", "--evidence-dir", str(self.root / "out")]
            code = replay.main(args)
        if sock is None:
            connect.assert_not_called()
            return code, json.loads(output.getvalue()), []
        connect.assert_called_once_with(("example.invalid", 6000), timeout=8)
        self.assertTrue(sock.closed)
        self.assertFalse(sock.exchanges)
        result = json.loads(output.getvalue())
        trace = Path(result["evidence_dir"]) / "trace.jsonl"
        records = [json.loads(line) for line in trace.read_text().splitlines()]
        self.assertIn("connection_closed", [record["event"] for record in records])
        self.assertEqual(records[-1]["status"], result["status"])
        return code, result, records

    def run_scenario(self, exchanges):
        return self.invoke(["run", str(self.scenario)], FakeSocket(exchanges))

    def test_already_done_skips_without_attaching(self):
        code, result, records = self.run_scenario(frames(self.done))
        self.assertEqual((code, result["status"]), (0, "completed"))
        self.assertIn("skipped", [record["event"] for record in records])

    def test_attach_induced_target_skips(self):
        exchanges = [*frames(self.start), CONNECT, *frames(self.done), DISCONNECT]
        code, _, records = self.run_scenario(exchanges)
        self.assertEqual(code, 0)
        self.assertIn("skipped", [record["event"] for record in records])

    def test_one_connection_and_one_tap_per_verified_step(self):
        self.write_steps(self.step, self.step)
        exchanges = [
            *frames(self.start), CONNECT, *frames(self.start), TAP,
            *frames(self.start), *frames(self.done),
            *frames(self.start), TAP, *frames(self.done), DISCONNECT,
        ]
        code, result, records = self.run_scenario(exchanges)
        self.assertEqual((code, result["steps"]), (0, 2))
        verified = [record for record in records if record["event"] == "verified"]
        self.assertEqual([record["step"] for record in verified], [1, 2])
        self.assertEqual(Path(verified[0]["frame"]).read_bytes(), self.done)

    def test_unchanged_stops_without_repeating_even_if_background_changes(self):
        other_background = jpeg("black", edge="white")
        self.write_steps(self.step, self.step)
        exchanges = [
            *frames(self.start), CONNECT, *frames(self.start), TAP,
            *frames(self.start), *frames(other_background), *frames(other_background),
            DISCONNECT,
        ]
        code, result, _ = self.run_scenario(exchanges)
        self.assertEqual((code, result["status"], result["step"]), (1, "unchanged", 1))

    def test_changed_unknown_stops_and_keeps_frame_and_crops(self):
        exchanges = [
            *frames(self.start), CONNECT, *frames(self.start), TAP,
            *frames(self.unknown), DISCONNECT,
        ]
        code, result, _ = self.run_scenario(exchanges)
        self.assertEqual((code, result["status"]), (1, "unknown"))
        self.assertEqual(Path(result["frame"]).read_bytes(), self.unknown)
        self.assertEqual(set(result["crops"]), {"start", "already_done"})
        for path in result["crops"].values():
            with Image.open(path) as image:
                self.assertEqual(image.size, (16, 16))

    def test_ambiguous_signature_never_taps(self):
        self.step["already_done"] = self.step["start"]
        self.write_steps(self.step)
        code, result, _ = self.run_scenario(frames(self.start))
        self.assertEqual((code, result["status"]), (1, "ambiguous"))

    def test_ambiguous_tap_closes_stream_without_retry(self):
        for reply in (TimeoutError("fake timeout"), b"", b"controller: error unexpected\r\n"):
            with self.subTest(reply=reply):
                exchanges = [*frames(self.start), CONNECT, *frames(self.start), (TAP[0], reply)]
                code, result, records = self.run_scenario(exchanges)
                self.assertEqual((code, result["status"]), (1, "error"))
                self.assertIn("tap outcome unconfirmed", result["error"])
                self.assertEqual(sum(record.get("command") == TAP[0] for record in records), 1)
                self.assertTrue((Path(result["evidence_dir"]) / "002-after-connect.jpg").is_file())

    def test_screenshot_integrity_and_exact_binary_framing(self):
        code, result, _ = self.invoke(["inspect"], FakeSocket(frames(self.start)))
        self.assertEqual((code, result["status"]), (0, "inspected"))
        self.assertEqual(Path(result["frame"]).read_bytes(), self.start)

        bad_responses = (
            (frames(self.start, size=replay.MAX_JPEG + 1)[:1], "invalid shot"),
            (frames(self.start, cat_size=len(self.start) + 1), "cat size"),
            (frames(self.start, digest="0" * 32), "MD5"),
            (frames(self.start, footer=b"\r\ncat: end\r\n"), "footer"),
            (frames(self.start[:20], size=len(self.start), footer=b""), "EOF"),
        )
        for exchanges, error in bad_responses:
            with self.subTest(error=error):
                code, result, records = self.invoke(["inspect"], FakeSocket(exchanges))
                self.assertEqual(code, 1)
                self.assertIn(error, result["error"])
                self.assertNotIn("frame", [record["event"] for record in records])

    def test_discovery_uses_explicit_button_and_keeps_both_frames(self):
        exchanges = [CONNECT, *frames(self.start),
                     ("controller tap L+R 20", TAP[1]), *frames(self.unknown), DISCONNECT]
        code, result, _ = self.invoke(["tap-and-observe", "--button", "L+R", "--ms", "20"],
                                      FakeSocket(exchanges))
        self.assertEqual((code, result["status"]), (0, "observed"))
        self.assertEqual(Path(result["before"]).read_bytes(), self.start)
        self.assertEqual(Path(result["after"]).read_bytes(), self.unknown)

    def test_disconnect_failure_still_closes_socket(self):
        exchanges = [CONNECT, *frames(self.start), TAP, *frames(self.done), (DISCONNECT[0], b"")]
        code, result, _ = self.invoke(["tap-and-observe", "--button", "A"], FakeSocket(exchanges))
        self.assertEqual(code, 1)
        self.assertIn("EOF", result["error"])

    def test_evaluate_is_offline_and_read_only(self):
        before = sorted(self.root.iterdir())
        code, result, _ = self.invoke(["evaluate", str(self.scenario), str(self.root / "done.jpg")])
        self.assertEqual((code, result["status"]), (0, "evaluated"))
        self.assertEqual(result["steps"][0]["state"], "already_done")
        self.assertEqual(sorted(self.root.iterdir()), before)

    def test_rejects_invalid_step_before_opening_connection(self):
        for command in ("controller tap A\r\nquit", "controller tap A+A", "controller tap X",
                        "controller tap A 251", "quit", "controller tap RS 20; ls"):
            with self.subTest(command=command):
                self.write_steps(self.step, {**self.step, "command": command})
                code, result, _ = self.invoke(["run", "--host", "example.invalid",
                                               str(self.scenario)])
                self.assertEqual(code, 1)
                self.assertIn("step 2", result["error"])


if __name__ == "__main__":
    unittest.main()
