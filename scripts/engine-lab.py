#!/usr/bin/env python3
"""Banc GPU dédié. Les commandes et profils sont exclusivement locaux."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.request
import uuid


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def key(profile):
    return profile["engine"], profile["preset_id"], profile["revision"]


def profile_map(entries):
    profiles = {}
    if not 1 <= len(entries) <= 100:
        raise ValueError("Le banc attend entre 1 et 100 profils")
    for entry in entries:
        engine, preset, rev = key(entry)
        if (engine not in ("qengine", "strata", "ik_llama.cpp")
                or type(preset) is not int or type(rev) is not int or min(preset, rev) < 1):
            raise ValueError("Profil non admis")
        if any(k[1] == preset for k in profiles):
            raise ValueError("Profil en double")
        for name in ("check", "test", "stopped", "install"):
            if name == "install" and name not in entry:
                continue
            cmd = entry[name]
            if not isinstance(cmd, list) or not cmd or not all(isinstance(s, str) for s in cmd) or not os.path.isabs(cmd[0]):
                raise ValueError("Commande locale attendue en tableau avec chemin absolu")
        profiles[key(entry)] = entry
    return profiles


def environment():
    # Ne transmettre ni la clé d’administration, ni le reste du coffre.
    return {k: os.environ[k] for k in ("PATH", "HOME", "LANG", "CUDA_VISIBLE_DEVICES", "LD_LIBRARY_PATH") if k in os.environ}


def verify(command):
    try:
        return subprocess.run(command, env=environment(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, timeout=30, check=False).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


def execute(job, profile, heartbeat, timeout=3600):
    action = job["action"]
    if key(job) != key(profile) or action not in ("test", "check", "install") or action not in profile:
        raise ValueError("Opération non autorisée sur ce banc")
    t = time.monotonic()
    report = dict(id=job["id"], ok=False, stopped=False, code=125, elapsed_ms=0)
    if not verify(profile["stopped"]):
        return report
    with tempfile.TemporaryFile() as output:
        try:
            process = subprocess.Popen(profile[action], env=environment(), start_new_session=True,
                                       stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT)
        except OSError:
            report.update(code=127, stopped=verify(profile["stopped"]))
            return report
        try:
            while process.poll() is None:
                try:
                    process.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    if time.monotonic() - t > timeout or heartbeat(job["id"]):
                        break
        finally:
            if process.poll() is None:
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                    process.wait(timeout=120)
                except ProcessLookupError:
                    process.wait()
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
            else:
                report.update(code=process.returncode, ok=process.returncode == 0)
            report.update(stopped=verify(profile["stopped"]), elapsed_ms=int((time.monotonic()-t)*1000))
        # Uniquement les mesures prévues. Aucun journal brut dans l'API.
        output.seek(max(0, output.tell()-65536))
        for line in output:
            try:
                item = json.loads(line)
            except (ValueError, UnicodeError):
                continue
            if not isinstance(item, dict):
                continue
            for src, dst in (("texte", "text_ok"), ("outil_simule", "tools_ok"),
                             ("tools_ok", "tools_ok"), ("text_ok", "text_ok")):
                if isinstance(item.get(src), bool):
                    report[dst] = item[src]
            ctx = item.get("ctx", item.get("n_ctx"))
            if type(ctx) is int and 0 < ctx < 2**32:
                report["n_ctx"] = ctx
    if action == "install" and report["ok"] and not verify(profile["check"]):
        report.update(ok=False, code=126)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("--recover", type=int, help="Confirmer l’arrêt d’un essai interrompu après vérification locale")
    args = parser.parse_args()
    base = os.environ["ENGINEX_URL"].rstrip("/")
    url = urllib.parse.urlsplit(base)
    if url.scheme != "https" and not (url.scheme == "http" and url.hostname in ("localhost", "127.0.0.1", "::1")):
        sys.exit("HTTPS obligatoire hors de la machine locale")
    if url.username or url.password or url.query or url.fragment:
        sys.exit("Adresse du serveur non admise")
    cfg = json.loads(args.config.read_text())
    worker = str(uuid.UUID(cfg["worker"]))
    profiles = profile_map(cfg["profiles"])
    lock = args.config.open()
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    opener = urllib.request.build_opener(NoRedirect())
    auth = os.environ.pop("ENGINEX_ADMIN_KEY")
    installed = {k: verify(p["check"]) for k, p in profiles.items()}

    def poll(**info):
        body = dict(worker=worker, profiles=[dict(engine=k[0], preset_id=k[1], revision=k[2],
                    installed=installed[k], can_install="install" in p) for k, p in profiles.items()], **info)
        req = urllib.request.Request(base + "/api/engine/lab/poll", data=json.dumps(body).encode(),
                                    headers={"Content-Type": "application/json", "Authorization": "Bearer " + auth})
        with opener.open(req, timeout=12) as res:
            return json.load(res)

    if args.recover:
        if not profiles or not all(verify(p["stopped"]) for p in profiles.values()):
            sys.exit("Arrêt non confirmé")
        poll(result=dict(id=args.recover, ok=False, stopped=True, code=125, elapsed_ms=0))
        return
    pending = None
    while True:
        try:
            if pending:
                poll(result=pending)
                if not pending["stopped"]:
                    sys.exit("Arrêt non confirmé. Contrôlez le banc avant toute reprise.")
                pending = None
            task = poll()
            if "unconfirmed" in task:
                sys.exit("Vérifiez l’arrêt de la tâche " + str(task["unconfirmed"]) + " avant --recover.")
            if task.get("job"):
                job = task["job"]
                profile = profiles[key(job)]
                print("Tâche", job["id"], job["action"], job["engine"], flush=True)
                pending = execute(job, profile, lambda i: poll(running=i)["cancel"])
                if job["action"] in ("check", "install"):
                    installed[key(job)] = pending["ok"]
                continue
        except (OSError, ValueError, KeyError) as err:
            print("Banc interrompu", type(err).__name__, file=sys.stderr)
        time.sleep(6)


if __name__ == "__main__":
    main()
