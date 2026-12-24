"""Exercise the real crossterm input/restore paths on a Linux pseudo-terminal."""
import codecs
import base64
import errno
import fcntl
import json
import os
from pathlib import Path
import re
import resource
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata

ALT_IN = b"\x1b[?1049h"
ALT_OUT = b"\x1b[?1049l"
KEYBOARD_QUERY = b"\x1b[?u\x1b[c"
KEYBOARD_PUSH = b"\x1b[>12u"
KEYBOARD_POP = b"\x1b[<1u"


# Ratatui emits cursor-addressed diffs. Reconstruct text cells instead of asserting how
# a string happens to be split across ANSI writes.
CSI = re.compile(r"\x1b\[([0-?]*)([ -/]*)([@-~])")
OSC = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")


class Screen:
    def __init__(self):
        self.row, self.column = 1, 1
        self.cells = {}
        self.tail = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")()

    def write(self, data):
        text = self.tail + self.decoder.decode(data)
        self.tail = ""
        cursor = 0
        while cursor < len(text):
            ch = text[cursor]
            if ch == "\x1b":
                osc = OSC.match(text, cursor)
                if osc:
                    cursor = osc.end()
                    continue
                match = CSI.match(text, cursor)
                if not match:
                    self.tail = text[cursor:]
                    return
                args, _, command = match.groups()
                if command in "Hf":
                    row, _, column = args.partition(";")
                    self.row, self.column = int(row or 1), int(column or 1)
                if command == "J" and args == "2":
                    self.cells.clear()
                if command == "h" and args == "?1049":
                    self.cells.clear()
                cursor = match.end()
                continue
            if ch == "\r":
                self.column = 1
            elif ch == "\n":
                self.row += 1
            elif ch.isprintable():
                self.cells[self.row, self.column] = ch
                self.column += 2 if unicodedata.east_asian_width(ch) in ("F", "W") else 1
            cursor += 1

    def text(self):
        if not self.cells:
            return ""
        height = max(row for row, _ in self.cells)
        width = max(column for _, column in self.cells)
        return "\n".join("".join(self.cells.get((row, column), " ") for column in range(1, width + 1))
                         for row in range(1, height + 1))


class Terminal:
    def __init__(self, binary, directory, args=(), size=(100, 24), env=None, enhanced=False,
                 file_limit=None):
        self.master, self.slave = os.openpty()
        self.original = termios.tcgetattr(self.slave)
        self._size(*size)
        def limit_file_size():
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            resource.setrlimit(resource.RLIMIT_FSIZE, (file_limit, file_limit))

        self.process = subprocess.Popen([binary, *args], cwd=directory,
                                        stdin=self.slave, stdout=self.slave, stderr=self.slave,
                                        env=env, restore_signals=file_limit is None,
                                        preexec_fn=limit_file_size if file_limit is not None else None)
        self.output = bytearray()
        self.screen = Screen()
        self.enhanced = enhanced
        self.answered_query = False

    def _size(self, width, height):
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def resize(self, width, height):
        mark = len(self.output)
        self._size(width, height)
        self.process.send_signal(signal.SIGWINCH)
        return mark

    def send(self, data):
        mark = len(self.output)
        os.write(self.master, data)
        return mark

    def read(self, duration):
        if select.select([self.master], [], [], duration)[0]:
            try:
                chunk = os.read(self.master, 65536)
                self.output.extend(chunk)
                self.screen.write(chunk)
                if not self.answered_query and KEYBOARD_QUERY in self.output:
                    self.answered_query = True
                    if self.enhanced:
                        os.write(self.master, b"\x1b[?0u")
                    os.write(self.master, b"\x1b[?1;2c")
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise

    def expect(self, mark, *parts):
        until = time.monotonic() + 5
        while True:
            screen = self.screen.text()
            if len(self.output) > mark and all(
                part in self.output[mark:] if isinstance(part, bytes) else part in screen for part in parts
            ):
                return
            assert time.monotonic() < until, (parts, screen)
            self.read(.04)

    def finish(self, code):
        until = time.monotonic() + 8
        while self.process.poll() is None and time.monotonic() < until:
            self.read(.04)
        assert self.process.poll() == code, (self.process.poll(), bytes(self.output)[-2500:])
        self.read(.03)
        assert ALT_IN in self.output and ALT_OUT in self.output, bytes(self.output)[-1000:]
        assert b"\x1b[?2004h" in self.output and b"\x1b[?2004l" in self.output
        assert self.output.index(b"\x1b[?1006h") < self.output.index(b"\x1b[?1006l") < self.output.index(ALT_OUT)
        assert termios.tcgetattr(self.slave) == self.original
        if self.enhanced:
            assert self.output.index(KEYBOARD_PUSH) < self.output.index(KEYBOARD_POP) < self.output.index(ALT_OUT)
        else:
            assert KEYBOARD_PUSH not in self.output and KEYBOARD_POP not in self.output

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.process.poll() is None:
            self.process.terminate()
            deadline = time.monotonic() + 6
            while self.process.poll() is None and time.monotonic() < deadline:
                self.read(.04)
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait(timeout=5)
        os.close(self.master)
        os.close(self.slave)


def requests(directory, count, terminal):
    until = time.monotonic() + 5
    while time.monotonic() < until:
        try:
            records = [json.loads(line) for line in (directory / "requests").read_text().splitlines()]
            if len(records) >= count:
                return records
        except (FileNotFoundError, json.JSONDecodeError):
            pass
        terminal.read(.02)
    raise AssertionError((f"provider did not launch {count} times in {directory}", terminal.screen.text()))


def stopped(pid):
    deadline = time.monotonic() + 4
    while Path(f"/proc/{pid}").exists() and time.monotonic() < deadline:
        time.sleep(.02)
    assert not Path(f"/proc/{pid}").exists(), pid


def fake_provider(root):
    fake = root / "provider"
    fake.write_bytes(b"#!/usr/bin/env python3\n" + Path(__file__).with_name("tui_provider.py").read_bytes())
    fake.chmod(0o700)
    return ["--codex-bin", fake, "--agy-bin", fake, "--timeout-secs", "15"]


def flow(binary, root):
    codex, agy = root / "codex", root / "agy"
    codex.mkdir()
    agy.mkdir()
    (agy / "PLAN.md").write_text("PLAN-LEIDO")
    (agy / "nota.txt").touch()
    (root / "outside.txt").write_text("FUERA-DEL-PROYECTO")
    (agy / "LINK.md").symlink_to(root / "outside.txt")
    args = fake_provider(root)
    with Terminal(binary, root, args, env={**os.environ, "NO_COLOR": ""}) as term:
        term.expect(0, ALT_IN, "Ctrl+n nueva")
        assert "Creá una sesión con Ctrl+n" in term.screen.text()
        assert not any(ch in term.screen.text() for ch in "┌┐└┘│─")
        assert termios.tcgetattr(term.slave) != term.original
        term.expect(term.send(b"\x0e"), "Nueva")
        mark = term.send(b"\tfixture-codex\talpha\t\x15/nonexistent-orch-cwd\r")
        term.expect(mark, "invalid cwd")
        term.expect(term.send(b"\x15" + os.fsencode(codex) + b"\r"), "alpha", "/codex", "PgUp/PgDn historial")
        assert not any(ch in term.screen.text() for ch in "┌┐└┘│─")
        footer = term.screen.text().splitlines()[-1]
        assert all(hint not in footer for hint in ("Enter", "Ctrl+j", "Alt+q", "Ctrl+c")), footer

        term.send(b"long\r")
        first = requests(codex, 1, term)[0]
        assert first["prompt"] == "long"
        assert "--model=fixture-codex" in first["args"]
        assert first["cwd"] == str(codex)
        term.expect(0, "LINE-49")
        assert "Vos" not in term.screen.text() and "Agente" not in term.screen.text()
        # Put resize readiness first while input also waits in the descriptor.
        mark = term.resize(102, 24)
        term.send(b"\x1b[5~" * 9)
        term.expect(mark, "LINE-00", "long", "PgDn bajar")
        assert re.search(rb"(?:\x1b\[|;)48;5;237[;m]", term.output[mark:])
        term.expect(term.send(b"codex draft"), "codex draft")

        term.expect(term.send(b"\x0e"), "Nueva")
        term.expect(term.send(b"\x1b[C"), "agy")
        term.expect(term.send(b"\t\tbeta\t\x15" + os.fsencode(agy) + b"\r"), "beta", "/agy")
        start = term.send(b"wait\r")
        active_agy = requests(agy, 1, term)[0]
        assert active_agy["model"] == "fixture-agy-default"
        assert active_agy["cwd"] == str(agy)
        term.expect(start, "Permiso de agy", "Voy a leer", "y Permitir", "n Denegar")
        screen = term.screen.text()
        assert screen.index("Voy a leer") < screen.index("Permiso de agy")
        assert "PgUp/PgDn ver detalles" not in screen and "Mensaje" not in screen, screen
        term.expect(term.send(b"y"), "Respondiendo", "Voy a leer", "Leer PLAN.md", "En curso")
        screen = term.screen.text()
        assert screen.index("En curso") < screen.index("Respondiendo") < screen.index("Mensaje"), screen
        frames = set()
        deadline = time.monotonic() + 3
        while len(frames) < 2 and time.monotonic() < deadline:
            frame = re.search(r"([⠋⠙⠹⠸⠼⠴⠦⠧]) Respondiendo", term.screen.text())
            if frame:
                frames.add(frame[1])
            term.read(.04)
        assert len(frames) >= 2, term.screen.text()

        term.send(b"\x1b[1;3A")
        mark = term.resize(101, 24)
        term.expect(mark, "alpha", "LINE-00", "codex draft")
        assert "LINE-49" not in term.screen.text()
        term.send(b"\x15wait\r")
        active_codex = requests(codex, 2, term)[1]
        assert "tui-codex" in active_codex["args"]

        term.expect(term.send(b"keep draft\r"), "En cola: 1", "Respondiendo", "PgDn bajar")
        assert "LINE-49" not in term.screen.text()
        term.send(b"\x1b[6~" * 12)
        term.expect(term.send(b"\x1b"), "Turno cancelado")
        stopped(active_codex["pid"])
        assert Path(f"/proc/{active_agy['pid']}").exists()
        mark = term.resize(102, 24)
        term.expect(mark, "keep draft", "Turno cancelado")

        (agy / "continue").touch()
        term.send(b"\x1b[1;3B")
        term.expect(term.resize(103, 24), "beta", "PLAN-LEIDO", "Fixture Agy (High)", "Lista · reanuda")
        assert "Respondiendo" not in term.screen.text()
        mark = term.send(b"\x1b[200~uno\x1b[201~\x0adosx\x7f\r")
        resumed = requests(agy, 2, term)[1]
        assert resumed["prompt"] == "uno\ndos"
        assert resumed["resumed"]
        term.expect(mark, "RESPUESTA", "Lista · reanuda")
        term.send(b"fail\r")
        requests(agy, 3, term)
        term.expect(term.resize(104, 24), "Error", "error de prueba")
        recovering = term.send(b"ir y quedar\r")
        recovered = requests(agy, 4, term)[3]
        assert recovered["prompt"] == "ir y quedar"
        assert recovered["resumed"]
        term.expect(recovering, "Lista · reanuda")
        sending = term.send(b"permiso si\r")
        term.expect(sending, "Permiso de agy", "Leer nota.txt", "y Permitir")
        term.expect(term.send(b"y"), "LECTURA APROBADA", "Lista · reanuda")

        sending = term.send(b"permiso no\r")
        term.expect(sending, "Permiso de agy", "Leer nota.txt", "n Denegar")
        term.send(b"\x1b[200~y\x1b[201~\x19")
        term.expect(term.resize(40, 13), "PgUp/PgDn ver detalles", "y Permitir", "n Denegar")
        term.expect(term.send(b"\x1b[6~" * 5), "FIN-DETALLES", "n Denegar")
        term.expect(term.send(b"\x1b[5~" * 5), "Leer nota.txt", "PgUp/PgDn ver detalles")
        term.expect(term.resize(104, 24), "Permiso de agy", "n Denegar")
        term.expect(term.send(b"n"), "Se rechazó una solicitud", "Falló")

        sending = term.send(b"permiso afuera\r")
        term.expect(sending, "Lectura de agy denegada")
        assert "Permiso de agy" not in term.screen.text()
        assert b"FUERA-DEL-PROYECTO" not in term.output[sending:]

        sending = term.send(b"permiso cancelar\r")
        pending = requests(agy, 8, term)[7]
        term.expect(sending, "Permiso de agy")
        term.expect(term.send(b"\x1b"), "Turno cancelado")
        stopped(pending["pid"])
        assert "Permiso de agy" not in term.screen.text()

        term.expect(term.resize(40, 13), "Ctrl+n nueva", "Alt+↑/↓ sesiones", "› · beta")
        term.expect(term.resize(10, 4), "Terminal p")
        term.expect(term.resize(100, 24), "PgUp/PgDn historial", "beta")
        term.send(b"\x1b[1;3A\x15wait\r")
        closing = requests(codex, 3, term)[2]
        mark = term.send(b"\x1bq")
        term.expect(mark, ALT_OUT)
        term.finish(0)
        stopped(closing["pid"])
        assert b"shutdown signal monitor ready" not in term.output
    assert (root / ".orch" / "orch.log").exists()


def message_queue(binary, root):
    args = fake_provider(root)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e\t\tprimera\r"), "primera", "Mensaje")
        term.expect(term.send(b"wait\runo\rdos\x0atres\rborrador"), "En cola: 2", "borrador")
        assert [r["prompt"] for r in requests(root, 1, term)] == ["wait"]
        term.expect(term.send(b"\x0e\t\tsegunda\r"), "segunda", "Mensaje")
        assert "En cola" not in term.screen.text()
        (root / "continue").touch()
        batch = requests(root, 2, term)[1]
        assert batch["prompt"] == "uno\n\ndos\ntres", batch
        assert "tui-codex" in batch["args"]
        term.expect(term.send(b"\x1b[1;3A"), "Lista · reanuda", "borrador", "tres")
        assert "En cola" not in term.screen.text()
        (root / "continue").unlink()

        term.expect(term.send(b"\x15wait-fail\rpendiente\rnuevo"), "En cola: 1", "nuevo")
        (root / "continue").touch()
        term.expect(0, "devueltos al borrador", "pendiente", "nuevo")
        (root / "continue").unlink()
        assert [r["prompt"] for r in requests(root, 3, term)] == ["wait", "uno\n\ndos\ntres", "wait-fail"]
        term.send(b"\r")
        assert requests(root, 4, term)[3]["prompt"] == "pendiente\nnuevo"
        term.expect(0, "Lista · reanuda")

        term.expect(term.send(b"wait\rsin enviar\r"), "En cola: 1")
        closing = requests(root, 5, term)[4]
        mark = term.send(b"\x1b[200~" + b"x" * (64 * 1024 - 10) + b"\x1b[201~\r")
        term.expect(mark, "El lote supera 64 KiB", "En cola: 1", "xxxxxxxx")
        term.send(b"\x15")
        term.resize(40, 13)
        term.expect(term.send(b"\x1bq\x1bq"), "¿Descartar borradores y salir?", "y Salir", "Esc Volver")
        term.expect(term.send(b"\x1b"), "sin enviar")
        assert "En cola" not in term.screen.text()
        term.expect(term.send(b"\r"), "En cola: 1")
        term.expect(term.send(b"\x1bq"), "¿Descartar borradores y salir?")
        term.send(b"y")
        term.finish(0)
        stopped(closing["pid"])
        assert len((root / "requests").read_text().splitlines()) == 5


def queue_width(binary, root):
    args = fake_provider(root)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e\r"), "Mensaje")
        term.expect(term.send(b"wait\r\x1bq"), "¿Descartar borradores y salir?")
        term.expect(term.send(b"\x1b"), "Respondiendo")
        term.expect(term.send(b"x\r" * 12), "En cola: 12")
        term.expect(term.resize(22, 14), "En cola: 12", "Respondiendo")
        term.expect(term.send(b"\x1b"), "Turno cancelado")
        term.send(b"\x1bq")
        term.finish(0)


def queue_permission(binary, root):
    args = fake_provider(root)
    (root / "nota.txt").touch()
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e\x1b[C\r"), "agy", "Mensaje")
        term.expect(term.send(b"permiso no\rpendiente\r"), "Permiso de agy", "En cola: 1")
        term.expect(term.resize(40, 10), "En cola: 1", "n Denegar", "PgUp/PgDn ver detalles")
        term.send(b"\x1b")
        term.expect(term.resize(100, 24), "Turno cancelado", "pendiente")
        term.send(b"\x1bq")
        term.finish(0)


def progress(binary, root):
    (root / "PLAN.md").touch()
    args = fake_provider(root) + ["--cwd", root]
    args[args.index("--timeout-secs") + 1] = "2"
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e\r"), "Codex", "Mensaje")
        mark = term.send(b"progreso\r")
        term.expect(mark, "cat PLAN.md", "En curso")
        term.expect(mark, "Revisando el proyecto.")
        assert "RESPUESTA" not in term.screen.text()
        term.expect(mark, "RESPUESTA", "Lista · reanuda")
        term.expect(term.send(b"silencio\r"), "turn timed out")

        term.expect(term.send(b"\x0e\x1b[C\r"), "agy", "Mensaje")
        mark = term.send(b"progreso\r")
        term.expect(mark, "Leer PLAN.md", "y Permitir")
        time.sleep(2.2)
        term.read(.1)
        assert "Leer PLAN.md" in term.screen.text()
        mark = term.send(b"y")
        term.expect(mark, "Revisando el proyecto.")
        assert "RESPUESTA" not in term.screen.text()
        term.expect(mark, "RESPUESTA", "Lista · reanuda")
        term.expect(term.send(b"silencio\r"), "Leer PLAN.md", "y Permitir")
        term.expect(term.send(b"y"), "turn timed out")
        term.send(b"\x1bq")
        term.finish(0)


def enhanced_keyboard(binary, root):
    project = root / "orch"
    project.mkdir()
    codex_home = str(root / "codex-home")
    args = fake_provider(root)
    env = {**os.environ, "NO_COLOR": "1", "CODEX_HOME": codex_home, "ORCH_FAKE_CODEX_HOME": codex_home}
    with Terminal(binary, root, args, enhanced=True, env=env) as term:
        term.expect(0, KEYBOARD_PUSH, "Ctrl+n nueva")
        term.expect(term.send(b"\x1b[110;5u"), "Nueva")
        term.send(b"\x1b[B" * 3 + b"\x1b[A" + b"\x1b[B")
        term.expect(term.send(b"\x1b[117;5u" + os.fsencode(project) + b"\x1b[13u"), "orch-codex-", str(project))
        alias = re.search(r"orch-codex-([0-9a-f]{8})", term.screen.text())
        assert alias
        term.expect(term.resize(80, 24), "…" + alias[1])
        draft = term.send(b"\x1b[49:33;2u\x1b[233u\x1b[13;2u\x1b[113u")
        term.expect(draft, "!é", "q")
        assert not (project / "requests").exists()
        term.expect(term.send(b"\x1b[13;5u\x1b[120u"), "qx")
        assert not (project / "requests").exists()
        term.send(b"\x1b[13u")
        submitted = requests(project, 1, term)[0]
        assert submitted["prompt"] == "!é\nqx"
        term.expect(0, "RESPUESTA", "gpt-fixture-sol medium", b"\x1b[7m")
        term.send(b"\x1b[113;3u")
        term.finish(0)


def chat_input(binary, root):
    with Terminal(binary, root, fake_provider(root)) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e"), "Nueva sesión")
        term.expect(term.send(b"\r"), "Mensaje")
        term.expect(term.send(b"long\r"), "LINE-49")
        def up(column, row):
            return f"\x1b[<64;{column};{row}M".encode()

        down = b"\x1b[<65;46;10M"
        # Editing forces a frame after wheels over the sidebar and composer.
        term.expect(term.send((up(5, 10) + up(46, 22)) * 16 + b"outside"), "outside")
        assert "LINE-49" in term.screen.text() and "PgDn bajar" not in term.screen.text()
        term.expect(term.send(up(46, 10) * 24), "LINE-00", "PgDn bajar")
        term.expect(term.send(down * 24), "LINE-49")
        assert "PgDn bajar" not in term.screen.text()

        # Edit multibyte text in the middle, then move between visible rows.
        mark = term.send(b"\x15" + "aéc\n123\n789".encode())
        term.expect(mark, "123", "789")
        term.expect(term.send(b"\x1b[D\x1b[A\x1b[A\x7fB"), "aBc")
        line = term.screen.text().splitlines()[term.screen.row - 1]
        assert line[term.screen.column - 1:].startswith("c"), (term.screen.row, term.screen.column, line)
        term.send(b"\x1b[B\x1b[D\x1b[3~Z\x1b[C\r")
        assert requests(root, 2, term)[1]["prompt"] == "aBc\n1Z3\n789"
        term.expect(mark, "RESPUESTA")

        term.expect(term.resize(40, 13), "Mensaje")
        wrapped = b"A" * 36 + b"ab"
        term.expect(term.send(wrapped), "ab")
        term.send(b"\x1b[AX\r")
        assert requests(root, 3, term)[2]["prompt"] == "AAX" + "A" * 34 + "ab"
        term.send(b"\x1bq")
        term.finish(0)


def partial(binary, root):
    # ioctl returns an empty size and the usual tput fallback is unavailable.
    with Terminal(binary, root, size=(0, 0), env={**os.environ, "PATH": "/nonexistent-orch-path"}) as term:
        term.expect(0, ALT_IN, ALT_OUT)
        term.finish(1)


def select_history(binary, root):
    with Terminal(binary, root, fake_provider(root)) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e"), "Nueva sesión")
        term.expect(term.send(b"\r"), "Mensaje")
        term.expect(term.send(b"long\r"), "LINE-49", "Lista · reanuda")
        rows = term.screen.text().splitlines()
        row = next(i for i, line in enumerate(rows, 1) if "LINE-48" in line)
        col = rows[row - 1].index("LINE-48") + 1
        start = f"\x1b[<0;{col + 1};{row}M".encode()
        drag = f"\x1b[<32;{col + 3};{row + 1}M".encode()
        release = f"\x1b[<0;{col + 3};{row + 1}m".encode()
        mark = term.send(b"\x1b[<0;5;10M" + drag + release + b"test")
        term.expect(mark, "test")
        assert b"\x1b]52;" not in term.output[mark:]
        mark = term.send(start + drag)
        term.expect(mark, b"\x1b[4m")
        term.expect(term.send(release), b"\x1b]52;c;" + base64.b64encode(b"INE-48\nLINE"))
        term.send(b"\x1bq")
        term.finish(0)


def workspace_reads(binary, root):
    project = root / "project"
    project.mkdir()
    for name in ("uno.txt", "dos.txt"):
        (project / name).touch()
    (root / "outside.txt").touch()
    (project / "LINK.md").symlink_to(root / "outside.txt")
    args = fake_provider(root) + ["--cwd", project]
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n")
        term.expect(term.send(b"\x0e\x1b[C\r"), "agy", "Mensaje")
        term.expect(term.send(b"lecturas\r"), "Acción sobre uno.txt", "a Lecturas del proyecto")
        term.expect(term.send(b"a"), "RESPUESTA", "Lista · reanuda")
        term.expect(term.send(b"lecturas reanudar\r"), "Acción sobre uno.txt", "n Denegar")
        assert "a Lecturas del proyecto" not in term.screen.text()
        term.expect(term.send(b"n"), "Se rechazó una solicitud")
        for prompt in (b"lecturas afuera", b"lecturas mismatch", b"lecturas enlace interno"):
            term.expect(term.send(prompt + b"\r"), "Lectura de agy denegada")
            assert "Permiso de agy" not in term.screen.text()
        term.expect(term.send(b"\x0e\x1b[C\r"), "agy", "Mensaje")
        term.expect(term.send(b"lecturas aisladas\r"), "a Lecturas del proyecto")
        term.expect(term.send(b"n"), "Se rechazó una solicitud")
        project.rename(root / "moved")
        project.symlink_to(root / "moved")
        term.expect(term.send(b"lecturas\r"), "ahora resuelve a otra ruta")
        term.send(b"\x1bq")
        term.finish(0)


def persistence(binary, root):
    codex = root / os.fsdecode(b"codex-\xff")
    codex_input = root / "codex-input"
    agy = root / "agy"
    for project in (codex, agy):
        project.mkdir()
    codex_input.symlink_to(codex)
    args = fake_provider(root)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\tfixture-codex\talpha\t\x15" + os.fsencode(codex_input) + b"\r"), "alpha")
        term.expect(term.send(b"primer codex\r"), "RESPUESTA", "Lista · reanuda")
        term.expect(term.send(b"\x0e\x1b[C\tfixture-agy\tbeta\t\x15" + os.fsencode(agy) + b"\r"), "beta")
        term.expect(term.send(b"primer agy\r"), "RESPUESTA", "Lista · reanuda")
        term.send(b"\x1bq")
        term.finish(0)

    sessions = root / ".orch/sessions"
    assert not (codex / ".orch").exists() and not (agy / ".orch").exists()
    assert sessions.stat().st_mode & 0o077 == 0
    journal = next(path for path in sessions.glob("*.jsonl") if b"primer codex" in path.read_bytes())
    lines = journal.read_bytes().splitlines(keepends=True)
    assert b"turn_completed" in lines[-1]
    assert journal.stat().st_mode & 0o077 == 0
    # Model a process crash after writing part of the terminal record.
    journal.write_bytes(b"".join(lines[:-1]) + lines[-1][:len(lines[-1]) // 2])
    with Terminal(binary, root, args) as term:
        term.expect(0, "alpha", "beta", "primer codex", "Turno interrumpido", "RESPUESTA")
        assert len((codex / "requests").read_text().splitlines()) == 1
        assert len((agy / "requests").read_text().splitlines()) == 1
        term.expect(term.send(b"continuar codex\r"), "continuar codex", "Lista · reanuda")
        resumed = requests(codex, 2, term)[1]
        assert resumed["cwd"] == str(codex)
        assert "tui-codex" in resumed["args"] and "--model=fixture-codex" in resumed["args"]
        term.expect(term.send(b"\x1b[1;3B"), "primer agy", "RESPUESTA")
        term.expect(term.send(b"continuar agy\r"), "continuar agy", "Lista · reanuda")
        resumed = requests(agy, 2, term)[1]
        assert resumed["resumed"] and resumed["model"] == "fixture-agy"
        assert resumed["cwd"] == str(agy)
        term.send(b"\x1bq")
        term.finish(0)

    # Another restart must read the repaired journal and keep the interruption.
    with Terminal(binary, root, args) as term:
        term.expect(0, "Turno interrumpido", "continuar codex", "Lista · reanuda")
        sessions.rename(root / "moved")
        term.expect(term.send(b"\x0e\r"), "No se pudo guardar la sesión")
        term.send(b"\x1bq")
        term.finish(0)


def interrupted(binary, root):
    for external in (True, False):
        with Terminal(binary, root, enhanced=external) as term:
            term.expect(0, "Ctrl+n")
            if external:
                term.process.send_signal(signal.SIGTERM)
            else:
                term.send(b"\x03")
            term.finish(130)


def journal_write_failure(binary, root):
    args = fake_provider(root)
    # Limit the journal while leaving room for the instrumented binary's coverage profile.
    with Terminal(binary, root, args, file_limit=256 * 1024) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\r"), "Mensaje")
        term.expect(term.send(b"disk full\r"), "No se pudo guardar el turno", "Error")
        assert "Lista · reanuda" not in term.screen.text()
        term.expect(term.send(b"otro turno\r"), "otro turno", "No se pudo guardar el turno")
        assert len((root / "requests").read_text().splitlines()) == 1
        term.send(b"\x1bq")
        term.finish(0)
    with Terminal(binary, root, args) as term:
        term.expect(0, "disk full", "Turno interrumpido")
        term.expect(term.send(b"continuar\r"), "continuar", "Lista · reanuda")
        assert "tui-codex" in requests(root, 2, term)[1]["args"]
        term.send(b"\x1bq")
        term.finish(0)


def journal_exclusive_and_versioned(binary, root):
    args = fake_provider(root)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\r"), "Mensaje")
        with Terminal(binary, root, args) as other:
            other.expect(0, b"no se pudo bloquear .orch/sessions")
            other.finish(1)
        term.send(b"\x1bq")
        term.finish(0)
    journal, = (root / ".orch/sessions").glob("*.jsonl")
    version = json.loads(journal.read_text())
    version["version"] += 1
    unsupported = json.dumps(version) + "\n"
    journal.write_text(unsupported)
    with Terminal(binary, root, args) as term:
        term.expect(0, b"no admitida")
        term.finish(1)
    assert journal.read_text() == unsupported


def journal_read_permission(binary, root):
    for name in ("uno.txt", "dos.txt"):
        (root / name).touch()
    args = fake_provider(root)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\x1b[C\r"), "agy", "Mensaje")
        term.expect(term.send(b"lecturas\r"), "a Lecturas del proyecto")
        term.expect(term.send(b"a"), "RESPUESTA", "Lista · reanuda")
        term.expect(term.send(b"lecturas historial\r"), "Acción sobre session-1.jsonl", "n Denegar")
        assert "a Lecturas del proyecto" not in term.screen.text()
        term.expect(term.send(b"y"), "Lista · reanuda")
        term.send(b"\x1bq")
        term.finish(0)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Lista · reanuda")
        term.expect(term.send(b"lecturas\r"), "a Lecturas del proyecto")
        term.expect(term.send(b"a"), "RESPUESTA", "Lista · reanuda")
        term.send(b"\x1bq")
        term.finish(0)


def delete_session(binary, root):
    (root / "PLAN.md").write_text("SYNTHETIC")
    args = fake_provider(root)
    sessions = root / ".orch/sessions"
    keep = sessions / "session-1.jsonl"
    journal = sessions / "session-2.jsonl"
    profile = sessions / "session-2.agy"
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\t\tconservar\r"), "conservar", "Ctrl+d eliminar")
        term.expect(term.send(b"\x0e\x1b[C\t\tborrar\r"), "borrar", "Mensaje")
        term.expect(term.send(b"wait\r"), "Permiso de agy")
        term.expect(term.send(b"\x04"), "Cancelá el turno")
        assert "Eliminar sesión" not in term.screen.text()
        term.expect(term.send(b"\x1b"), "Turno cancelado")
        assert journal.is_file() and profile.is_dir()

        term.expect(term.send(b"\x04"), "Eliminar sesión", "borrar", "y Eliminar", "Esc Volver")
        term.send(b"\x1b[200~y\x1b[201~\r")
        term.expect(term.resize(101, 24), "Eliminar sesión")
        assert journal.is_file() and profile.is_dir()
        term.expect(term.send(b"\x1b"), "Turno cancelado", "Mensaje")
        assert "Eliminar sesión" not in term.screen.text()
        assert journal.is_file() and profile.is_dir()

        # A failed rename leaves the original session usable and on disk.
        marker = journal.with_suffix(".deleting")
        marker.mkdir()
        term.expect(term.send(b"\x04"), "Eliminar sesión")
        term.expect(term.send(b"y"), "No se pudo eliminar la sesión")
        assert journal.is_file() and profile.is_dir()
        marker.rmdir()
        term.expect(term.send(b"\x04"), "Eliminar sesión")
        term.expect(term.send(b"y"), "conservar", "Sesión eliminada de Orch.")
        assert "borrar" not in term.screen.text()
        assert keep.is_file() and not journal.exists() and not profile.exists()
        assert (root / "PLAN.md").read_text() == "SYNTHETIC"
        term.send(b"\x1bq")
        term.finish(0)

    with Terminal(binary, root, args) as term:
        term.expect(0, "conservar", "Mensaje")
        assert "borrar" not in term.screen.text()
        term.expect(term.send(b"\x04"), "Eliminar sesión", "conservar")
        term.expect(term.send(b"y"), "Creá una sesión con Ctrl+n")
        assert not keep.exists()
        term.send(b"\x1bq")
        term.finish(0)


def resume_deletion_cleanup(binary, root):
    args = fake_provider(root)
    sessions = root / ".orch/sessions"
    profile = sessions / "session-1.agy"
    journal = sessions / "session-1.jsonl"
    backup = root / "synthetic-profile"
    marker = journal.with_suffix(".deleting")
    with Terminal(binary, root, args) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\x1b[C\t\tlimpiar\r"), "limpiar", "Mensaje")
        term.expect(term.send(b"primer agy\r"), "RESPUESTA", "Lista · reanuda")
        profile.rename(backup)
        profile.write_text("SYNTHETIC BLOCKER")
        term.expect(term.send(b"\x04"), "Eliminar sesión")
        term.expect(term.send(b"y"), "Limpieza pendiente", "Creá una sesión con Ctrl+n")
        assert marker.is_file() and not journal.exists()
        term.send(b"\x1bq")
        term.finish(0)
    with Terminal(binary, root, args) as term:
        term.expect(0, "Creá una sesión con Ctrl+n")
        assert marker.is_file()
        term.expect(term.send(b"\x0e\t\tnueva\r"), "nueva", "Mensaje")
        assert (sessions / "session-2.jsonl").is_file()
        term.send(b"\x1bq")
        term.finish(0)
    profile.unlink()
    backup.rename(profile)
    with Terminal(binary, root, args) as term:
        term.expect(0, "nueva", "Mensaje")
        assert not marker.exists() and not profile.exists() and not journal.exists()
        term.send(b"\x1bq")
        term.finish(0)


def git_status(binary, root):
    first, second, outside = (root / name for name in ("first", "second", "outside"))
    for directory in (first, second, outside):
        directory.mkdir()
    env = {**os.environ, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null"}

    def git(directory, *command):
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
                        "-c", "core.fsmonitor=false",
                        "-c", "user.name=Orch Test", "-c", "user.email=orch@example.invalid",
                        *command], cwd=directory, env=env, check=True, capture_output=True, timeout=5)

    git(first, "init", "-q", "-b", "rama-uno")
    git(second, "init", "-q", "-b", "rama-dos")
    (first / "tracked").write_text("primero")
    (first / "old").write_text("nombre anterior")
    git(first, "add", ".")
    git(first, "commit", "-qm", "Synthetic seed")
    hook = root / "fsmonitor"
    hook.write_text("#!/bin/sh\n: > fsmonitor-fired\n")
    hook.chmod(0o700)
    git(first, "config", "core.fsmonitor", hook)
    args = fake_provider(root) + ["--cwd", first]
    with Terminal(binary, root, args, env={**env, "GIT_WORK_TREE": str(outside),
                                           "GIT_DIR": str(second / ".git")}) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\t\tprimera\r"), "Git rama-uno · sin cambios")
        (first / "tracked").write_text("modificado")
        (first / "new\npath").touch()
        git(first, "mv", "old", "renamed")
        term.expect(0, "Git rama-uno · 2 cambios · 1 sin seguimiento")
        term.expect(term.send(b"\x0e\x1b[C\t\tsegunda\t\x15" + os.fsencode(second) + b"\r"),
                    "Git rama-dos · sin cambios")
        assert "Git rama-uno" not in term.screen.text()
        term.expect(term.send(b"\x0e\t\tfuera\t\x15" + os.fsencode(outside) + b"\r"),
                    str(outside), "Mensaje")
        assert "Git rama-dos" not in term.screen.text()
        git(first, "switch", "--detach", "-q")
        term.expect(term.send(b"\x1b[1;3B"), "Git HEAD separado", "2 cambios")
        assert not (first / "fsmonitor-fired").exists()
        term.send(b"\x1bq")
        term.finish(0)


def slow_git_status(binary, root):
    programs = root / "bin"
    programs.mkdir()
    fast = root / "fast"
    fast.mkdir()
    git = programs / "git"
    git.write_text(
        "#!/usr/bin/env python3\n"
        "import os, signal, time\n"
        "from pathlib import Path\n"
        "if Path.cwd().name == 'fast':\n"
        "    print('# branch.head rama-rapida')\n"
        "    raise SystemExit(0)\n"
        "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
        "Path('git-pid').write_text(str(os.getpid()))\n"
        "time.sleep(12)\n"
    )
    git.chmod(0o700)
    args = fake_provider(root)
    with Terminal(binary, root, args, env={**os.environ, "PATH": f"{programs}:{os.environ['PATH']}"}) as term:
        term.expect(0, "Ctrl+n nueva")
        term.expect(term.send(b"\x0e\r"), "Mensaje")
        marker = root / "git-pid"
        deadline = time.monotonic() + 3
        while (not marker.is_file() or not marker.stat().st_size) and time.monotonic() < deadline:
            term.read(.01)
        pid = int(marker.read_text())
        term.expect(term.send(b"borrador git"), "borrador git")
        assert Path(f"/proc/{pid}").exists()
        term.expect(0, "Git no disponible", "borrador git")
        stopped(pid)
        marker.unlink(missing_ok=True)
        deadline = time.monotonic() + 4
        while (not marker.is_file() or not marker.stat().st_size) and time.monotonic() < deadline:
            term.read(.01)
        running = int(marker.read_text())
        term.expect(term.send(b"\x0e\t\trapida\t\x15" + os.fsencode(fast) + b"\r"),
                    "Git rama-rapida · sin cambios", "rapida")
        stopped(running)
        term.send(b"\x1bq")
        term.finish(0)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="orch-tui-test-") as temporary:
        globals()[sys.argv[2]](sys.argv[1], Path(temporary))
