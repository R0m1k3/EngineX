"""Exerce les vrais SDK contre un modèle local simulé, sans clé externe."""
import base64
import json
import os
import secrets
import runpy
from types import SimpleNamespace
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

runner = (Path("/usr/local/lib/enginex/harness.py") if __file__ == "<stdin>" else
          Path(__file__).resolve().parents[1] / "docker/devbox/enginex-harness.py")


def check_resume():
    resume = runpy.run_path(str(runner))["run_hands"]
    for states in [["stuck", "finished"], ["stuck", "stuck"], ["error"], ["paused"],
                   ["waiting_for_confirmation"], ["finished"]]:
        remaining = iter(states)
        status = SimpleNamespace(value="idle")
        conversation = SimpleNamespace(state=SimpleNamespace(execution_status=status),
                                       run=lambda: setattr(status, "value", next(remaining)))
        assert resume(conversation) == (states[-1], len(states) == 2)


check_resume()


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        assert self.headers["Authorization"] == f"Bearer {key}"
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert key not in str(data)
        names = [t["function"]["name"] for t in data["tools"]]
        step = len(calls)
        calls.append(names)
        cmd = 'test -z "$ENGINEX_API_KEY" && echo ok > marker'
        tool, args = ("bash" if name == "mini-swe-agent" else "terminal"), {"command": cmd}
        if step:
            if name == "mini-swe-agent":
                args = {"command": "ENGINEX_FINAL Terminé" if live else "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT"}
            elif step == 1:
                tool = "file_editor"
                args = dict(command="create", path=str(Path(work) / "edited"), file_text="ok")
            else:
                tool, args = "finish", {"message": "Terminé"}
        assert tool in names, names
        message = dict(role="assistant", content="", tool_calls=[dict(
            id=f"call_{step}", type="function", function=dict(name=tool, arguments=json.dumps(args)))])
        obj = dict(id="chatcmpl-test", model="enginex", object="chat.completion", created=1,
                   choices=[dict(index=0, finish_reason="tool_calls", message=message)],
                   usage=dict(prompt_tokens=21, completion_tokens=8, total_tokens=29))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(obj).encode())


def execute(argv, env):
    if not os.getenv("CODEX_BIN"):
        proc = subprocess.run(argv, cwd=work, timeout=90, env=env, capture_output=True, text=True)
        assert key not in proc.stdout + proc.stderr
        return json.loads(proc.stdout)
    # Même chemin que la devbox. Le processus et l'environnement ne vivent que pour ce test.
    with subprocess.Popen([os.path.abspath(os.environ["CODEX_BIN"]), "app-server"], cwd=work,
                          env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as server:
        def request(i, method, params):
            print(json.dumps(dict(id=i, method=method, params=params)), file=server.stdin, flush=True)
            events, buffer, final = [], b"", None
            for line in server.stdout:
                assert key not in line
                data = json.loads(line)
                if data.get("method") == "command/exec/outputDelta":
                    buffer += base64.b64decode(data["params"]["deltaBase64"])
                    while b"\n" in buffer:
                        raw, buffer = buffer.split(b"\n", 1)
                        event = json.loads(raw)
                        if event.get("ready"):
                            task = (json.dumps(dict(task=argv[-1])) + "\n").encode()
                            write = dict(processId="bench-1", closeStdin=True,
                                         deltaBase64=base64.b64encode(task).decode())
                            print(json.dumps(dict(id=3, method="command/exec/write", params=write)),
                                  file=server.stdin, flush=True)
                        elif event.get("done"):
                            assert event["answer"] == "Terminé"
                            final = dict(**event, events=events, harness=name)
                        else:
                            events.append(event)
                if data.get("id") == i:
                    result = data["result"]
                    if live and i == 2:
                        assert final and result["exitCode"] == 0
                        return dict(exitCode=0, stdout=json.dumps(final))
                    return result
            raise AssertionError(method)
        try:
            request(1, "initialize", dict(clientInfo=dict(name="enginex", version="0.1.0"),
                                          capabilities=dict(experimentalApi=True)))
            res = request(2, "command/exec", dict(command=list(map(str, argv[:-1] if live else argv)), cwd=work,
                          streamStdin=live, streamStdoutStderr=live,
                          sandboxPolicy=dict(type="dangerFullAccess"), timeoutMs=90000,
                          outputBytesCap=1048576, processId="bench-1"))
            assert res["exitCode"] == 0
            return json.loads(res["stdout"])
        finally:
            server.stdin.close()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.terminate()


with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}/v1"
    for live in ([False, True] if os.getenv("CODEX_BIN") else [False]):
        for name, python in zip(("mini-swe-agent", "openhands"), sys.argv[1:], strict=True):
            calls, key = [], secrets.token_urlsafe()
            with tempfile.TemporaryDirectory() as work:
                result = execute([os.path.abspath(python), "-I", runner, name, url, "65536",
                                  "Écris ok dans marker puis termine."],
                                 dict(PATH="/usr/local/bin:/usr/bin:/bin", HOME=work, ENGINEX_API_KEY=key))
                print("session" if live else "tester", name, result.get("version"), len(calls), result.get("error"), flush=True)
                assert result.get("ok") and result["harness"] == name and len(calls) == (3 if name == "openhands" else 2)
                if name == "openhands":
                    assert result["events"][1]["edit"] and (Path(work) / "edited").read_text().strip() == "ok"
                assert result["events"][0]["exitCode"] == 0
                assert (Path(work) / "marker").read_text().strip() == "ok"
    server.shutdown()
