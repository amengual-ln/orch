"""Synthetic providers for the PTY tests. Keep the filesystem state in each session cwd."""
import json
import os
from pathlib import Path
import sys
import time

args = sys.argv[1:]
model = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--model=")), None)


def event(**payload):
    print(json.dumps(payload), flush=True)


def record(prompt, **extra):
    with Path("requests").open("a") as stream:
        stream.write(json.dumps({
            "args": args, "prompt": prompt, "cwd": os.getcwd(), "pid": os.getpid(), **extra,
        }) + "\n")


def wait_for_release():
    deadline = time.monotonic() + 25
    while not Path("continue").exists() and time.monotonic() < deadline:
        time.sleep(.02)


def acp():
    assert args[:3] == ["acp", "--sandbox", "--gemini-dir"] and len(args) == 4
    profile = Path(args[3]) / "antigravity-cli"
    settings = json.loads((profile / "settings.json").read_text())
    assert settings["toolPermission"] == "strict"
    assert settings["allowNonWorkspaceAccess"] is False
    assert "allow" not in settings.get("permissions", {})
    assert Path(args[3]).stat().st_mode & 0o077 == 0
    session = "tui-agy"
    selected = "fixture-agy-default"
    resumed = False

    def receive():
        return json.loads(sys.stdin.readline())

    def reply(request, **payload):
        event(jsonrpc="2.0", id=request["id"], **payload)

    def update(event_type, **fields):
        event(jsonrpc="2.0", method="session/update", params={
            "sessionId": session, "update": {"sessionUpdate": event_type, **fields},
        })

    def ask(tool):
        event(jsonrpc="2.0", id="approve-1", method="session/request_permission", params={
            "sessionId": session, "toolCall": tool, "options": [
                {"kind": "allow_always", "optionId": "persistent"},
                {"kind": "allow_once", "optionId": "once"},
                {"kind": "reject_once", "optionId": "reject"},
            ],
        })
        response = receive()
        assert response["jsonrpc"] == "2.0" and response["id"] == "approve-1"
        assert response["result"]["outcome"]["outcome"] == "selected"
        return response["result"]["outcome"]["optionId"]

    def model_config():
        return [{"id": "model", "currentValue": selected,
                 "options": [{"value": selected, "name": "Fixture Agy (High)"}]}]

    initial = receive()
    assert initial["method"] == "initialize" and initial["params"]["protocolVersion"] == 1
    reply(initial, result={"protocolVersion": 1})
    request = receive()
    assert request["params"]["cwd"] == os.getcwd()
    assert request["params"]["mcpServers"] == []
    if request["method"] == "session/resume":
        assert request["params"]["sessionId"] == session
        assert (profile / "synthetic-conversation").read_text() == session
        resumed = True
        reply(request, result={"configOptions": model_config()})
    else:
        assert request["method"] == "session/new"
        (profile / "synthetic-conversation").write_text(session)
        reply(request, result={"sessionId": session, "configOptions": model_config()})
    request = receive()
    assert request["method"] == "session/set_mode"
    assert request["params"] == {"sessionId": session, "modeId": "default"}
    reply(request, result={})

    request = receive()
    if request["method"] == "session/set_config_option":
        assert request["params"]["configId"] == "model"
        selected = request["params"]["value"]
        reply(request, result={"configOptions": model_config()})
        request = receive()
    assert request["method"] == "session/prompt"
    assert request["params"]["sessionId"] == session
    prompt = request["params"]["prompt"][0]["text"]
    record(prompt, resumed=resumed, model=selected)
    if prompt in ("progreso", "silencio"):
        tool = {"toolCallId": "progress-read", "kind": "read", "title": "Leer PLAN.md",
                "locations": [{"path": str(Path.cwd() / "PLAN.md")}]}
        assert ask(tool) == "once"
        if prompt == "silencio":
            time.sleep(3.5)
        for part in ("Revisando ", "el proyecto", "."):
            time.sleep(.9)
            update("agent_thought_chunk", content={"type": "text", "text": part})
        time.sleep(.9)
    elif prompt == "wait":
        update("agent_message_chunk", content={"type": "text", "text": "Voy a leer"})
        tool = {
            "toolCallId": "read-1", "name": "read_file", "kind": "read", "title": "Leer PLAN.md",
            "locations": [{"path": str(Path.cwd() / "PLAN.md")}],
        }
        update("tool_call", **tool, status="in_progress")
        assert ask(tool) == "once"
        wait_for_release()
        update("tool_call_update", toolCallId="read-1", status="completed")
    elif prompt == "fail":
        reply(request, error={"code": -32603, "message": "error de prueba"})
        return
    elif prompt.startswith("lecturas"):
        private_skill = Path(args[3]) / "antigravity-cli/builtin/skills/agy-customizations/SKILL.md"
        private_skill.parent.mkdir(parents=True, exist_ok=True)
        private_skill.unlink(missing_ok=True)
        if prompt == "lecturas enlace interno":
            private_skill.symlink_to(Path.cwd().parent / "outside.txt")
        else:
            private_skill.write_text("SYNTHETIC BUILTIN")
        for i, (name, kind, file, choice) in enumerate({
            "lecturas": [("read_file", "read", "uno.txt", "once"),
                         ("read_file", "read", "dos.txt", "once"),
                         ("read_file", "read", private_skill, "once")],
            "lecturas reanudar": [("read_file", "read", "dos.txt", "once"),
                                  ("write_file", "edit", "uno.txt", "reject")],
            "lecturas afuera": [("read_file", "read", "LINK.md", "reject")],
            "lecturas mismatch": [("read_file", "read", "uno.txt", "reject")],
            "lecturas enlace interno": [("read_file", "read", private_skill, "reject")],
            "lecturas aisladas": [("read_file", "read", "uno.txt", "reject")],
            "lecturas historial": [("read_file", "read", ".orch/sessions/session-1.jsonl", "once")],
        }[prompt]):
            path = Path.cwd() / file
            tool = {"toolCallId": f"workspace-{i}", "name": name, "kind": kind,
                    "title": f"Acción sobre {path.name}", "locations": [{"path": str(path)}],
                    "rawInput": {"Path": str(path)}}
            if prompt == "lecturas mismatch":
                tool["rawInput"]["Path"] = str(Path.cwd().parent / "outside.txt")
            assert ask(tool) == choice
    elif prompt.startswith("permiso"):
        name = "LINK.md" if prompt == "permiso afuera" else "nota.txt"
        tool = {"toolCallId": "approval-1", "title": f"Leer {name}", "kind": "read",
                "name": "read_file", "locations": [{"path": str(Path.cwd() / name)}]}
        if prompt == "permiso no":
            tool["rawInput"] = {"detalle": "x" * 42 + "FIN-DETALLES"}
        update("tool_call", **tool, status="pending")
        expected = "once" if prompt == "permiso si" else "reject"
        assert ask(tool) == expected
        update("tool_call_update", toolCallId="approval-1",
               status="completed" if expected == "once" else "failed")
        if expected == "once":
            update("agent_message_chunk", content={"type": "text", "text": "LECTURA APROBADA"})
        reply(request, result={"stopReason": "end_turn"})
        return
    if prompt == "wait":
        response = Path("PLAN.md").read_text()
    else:
        response = "RESPUESTA"
    for delta in (response[:4], response[4:]):
        update("agent_message_chunk", content={"type": "text", "text": delta})
    reply(request, result={"stopReason": "end_turn"})


if args[:1] == ["acp"]:
    acp()
    sys.exit(0)

prompt = args[-1]
conversation = "tui-codex"
if codex_home := os.environ.get("ORCH_FAKE_CODEX_HOME"):
    conversation = "00000000-0000-4000-8000-000000000903"
    rollout = Path(codex_home) / "sessions" / "2026" / "11" / "28" / f"rollout-fixture-{conversation}.jsonl"
    rollout.parent.mkdir(parents=True, exist_ok=True)
    with rollout.open("a") as stream:
        stream.write(json.dumps({
            "type": "turn_context", "payload": {"model": model or "gpt-fixture-sol", "effort": "medium"},
        }) + "\n")

record(prompt)
event(type="thread.started", thread_id=conversation)
event(type="turn.started")
if prompt == "progreso":
    time.sleep(.9)
    event(type="item.started", item={"type": "command_execution", "id": "read",
                                    "command": "cat PLAN.md", "status": "in_progress"})
    time.sleep(.9)
    event(type="item.completed", item={"type": "command_execution", "id": "read",
                                      "command": "cat PLAN.md", "status": "completed"})
    time.sleep(.9)
    event(type="item.completed", item={"type": "reasoning", "id": "summary",
                                      "text": "Revisando el proyecto."})
    time.sleep(.9)
elif prompt == "silencio":
    # Invalid lines, unknown events and stderr do not constitute progress.
    for _ in range(35):
        print("not json", flush=True)
        event(type="unknown")
        print("x", end="", file=sys.stderr, flush=True)
        time.sleep(.1)
elif prompt == "wait":
    wait_for_release()
elif prompt in ("fail", "wait-fail"):
    if prompt == "wait-fail":
        wait_for_release()
    event(type="error", message="error de prueba")
    sys.exit(0)

if prompt == "long":
    text = "\n".join(f"LINE-{i:02}" for i in range(50))
elif prompt == "disk full":
    text = "RESPUESTA" * (36 * 1024)
else:
    text = "RESPUESTA"
event(type="item.completed", item={"type": "agent_message", "id": "m", "text": text})
event(type="turn.completed")
