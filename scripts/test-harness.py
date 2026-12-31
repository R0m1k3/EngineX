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
import time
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
                args = {"command": "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT"}
            elif step == 1:
                tool = "file_editor"
                args = dict(command="create", path=str(Path(work) / "edited"), file_text="ok")
            else:
                tool, args = "finish", {"message": "Terminé"}
        assert tool in names, names
        if live and step and name == "mini-swe-agent":
            self.reply(text="Terminé")
        else:
            self.reply(tool=tool, args=args)

    def reply(self, text="", tool=None, args=None, finish=None, total=29, status=200):
        message = dict(role="assistant", content=text)
        if tool:
            message["tool_calls"] = [dict(id=f"call_{time.monotonic_ns()}", type="function",
                                          function=dict(name=tool, arguments=json.dumps(args)))]
        obj = dict(id="chatcmpl-test", model="enginex", object="chat.completion", created=1,
                   choices=[dict(index=0, finish_reason=finish or ("tool_calls" if tool else "stop"), message=message)],
                   usage=dict(prompt_tokens=total - 8, completion_tokens=8, total_tokens=total))
        if status != 200:
            obj = dict(error=dict(message="demande refusée", type="invalid_request_error", code=status))
        self.send_response(status)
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


class Scripted(Model):
    """Rejoue une suite de réponses du modèle et garde chaque demande reçue."""

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.seen.append(dict(data, patience=self.headers["x-stainless-read-timeout"]))
        if not data.get("tools"):
            return self.reply(text="Résumé du travail.")
        self.reply(**(self.server.answers.pop(0) if self.server.answers else dict(status=400)))


def bash(command, **kwargs):
    return dict(tool="bash", args={"command": command}, **kwargs)


def converse(python, answers, name="mini-swe-agent", **payload):
    """Un tour de session. Rend les commandes, la réponse et les demandes faites au modèle."""
    with ThreadingHTTPServer(("127.0.0.1", 0), Scripted) as server, tempfile.TemporaryDirectory() as home:
        server.seen, server.answers = [], list(answers)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        argv = [os.path.abspath(python), "-I", runner, name, f"http://127.0.0.1:{server.server_port}/v1", "65536"]
        proc = subprocess.run(argv, input=json.dumps(dict(task="Dis bonjour.", **payload)) + "\n", cwd=home, timeout=120,
                              env=dict(PATH="/usr/local/bin:/usr/bin:/bin", HOME=home, ENGINEX_API_KEY="cle"),
                              capture_output=True, text=True)
        server.shutdown()
        ready, *events, done = map(json.loads, proc.stdout.splitlines())
        assert ready["ready"] and done["done"] and not server.answers, (done, len(server.answers))
        return events, done, server.seen


def check_patience(python, name):
    """Le SDK annonce son délai : c'est à EngineX d'arrêter une réponse, qui peut durer 40 minutes."""
    tool = bash("true") if name == "mini-swe-agent" else dict(tool="terminal", args={"command": "true"})
    end = dict(text="Fini.") if name == "mini-swe-agent" else dict(tool="finish", args={"message": "Fini."})
    _, done, seen = converse(python, [tool, end], name)
    waits = [float(r["patience"]) for r in seen]
    assert done["answer"] == "Fini." and len(waits) == 2 and min(waits) > 2400, (name, waits)


def check_session(python):
    # Une réponse sans commande termine le tour du premier coup.
    events, done, seen = converse(python, [dict(text="Bonjour !")])
    assert done["ok"] and done["answer"] == "Bonjour !" and not events and len(seen) == 1, done
    # Elle le termine aussi après du travail.
    events, done, seen = converse(python, [bash("echo ok"), dict(text="Fichier créé.")])
    assert done["answer"] == "Fichier créé." and events[0]["exitCode"] == 0 and len(seen) == 2, done
    # Un appel d'outil écrit en texte, un message vide et une réponse coupée ne sont pas des réponses.
    for bad in (dict(text='[TOOL_CALLS]bash{"command": "ls"}'), dict(text="  "),
                dict(text="Une réponse coup", finish="length")):
        events, done, seen = converse(python, [bad, dict(text="Fini.")])
        assert done["answer"] == "Fini." and not events and len(seen) == 2, (bad, done)
        assert "COMPLETE_TASK" not in json.dumps(seen[1]), "consigne contradictoire"
    # Une commande de plus de 30 s va au bout. Le modèle ne reçoit que le début et la fin d'une longue sortie.
    long = "sleep 31; python3 -c \"print('début ' + 'x' * 60000 + ' fin')\""
    events, done, seen = converse(python, [bash(long), dict(text="Fini.")])
    result = seen[1]["messages"][-1]["content"]
    assert events[0]["exitCode"] == 0 and len(result) < 12000, len(result)
    assert "début x" in result and "x fin" in result and "50" in result, result[:200]
    # Relancer une commande qui ne change plus rien est signalé, sauf si une autre action a eu lieu.
    steps = ["echo a", "echo a", "echo a", "echo b", "echo a", "echo a"]
    events, done, seen = converse(python, [*map(bash, steps), dict(text="Fini.")])
    notes = ["[EngineX]" in r["messages"][-1]["content"] for r in seen[1:]]
    assert notes == [False, False, True, False, False, True], notes
    assert all(e["ms"] >= 0 and "EngineX" not in e["output"] for e in events), events
    # Le résumé part au seuil donné par EngineX, avant que le contexte soit plein.
    events, done, seen = converse(python, [bash("echo un", total=41000), dict(text="Résumé du travail."),
                                           dict(text="Fini.")], compact=40000)
    assert done["answer"] == "Fini." and seen[1]["tool_choice"] == "none", seen[1].get("tool_choice")
    assert "Résumé du travail." in json.dumps(seen[2]["messages"], ensure_ascii=False)
    # Une demande refusée par le moteur n'est pas répétée dix fois.
    events, done, seen = converse(python, [dict(status=400)])
    assert not done.get("ok") and done["error"] == "BadRequestError" and len(seen) == 1, (done, len(seen))
    # Le motif d'arrêt remonte à EngineX.
    events, done, seen = converse(python, [dict(text="")] * 3)
    assert not done["ok"] and done["status"] == "format", done


def check_hands(python):
    # OpenHands résume lui aussi au seuil donné par EngineX, et finit son tour.
    big = [dict(tool="terminal", args={"command": f"seq {i} 1500"}) for i in range(8)]
    events, done, seen = converse(python, [*big, dict(tool="finish", args={"message": "Fini."})],
                                  "openhands", compact=9000)
    assert done["ok"] and done["answer"] == "Fini." and len(events) == 8, done
    assert all(e["ms"] >= 0 for e in events), events
    at = next((i for i, r in enumerate(seen) if not r.get("tools")), None)
    assert at, "aucun résumé demandé"
    assert "Résumé du travail." in json.dumps(seen[at + 1]["messages"], ensure_ascii=False)


for name, python in zip(("mini-swe-agent", "openhands"), sys.argv[1:], strict=True):
    check_patience(python, name)
print("longue réflexion attendue par les deux harnais", flush=True)
check_session(sys.argv[1])
print("session mini-swe-agent : réponses, sorties longues et résumé", flush=True)
check_hands(sys.argv[2])
print("session openhands : résumé", flush=True)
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
