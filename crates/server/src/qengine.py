#!/usr/bin/env python3
"""Banc QEngine pour Linux. Sans --essai-isole, aucun conteneur n'est lancé.
Sur une machine réservée au test, préparer les poids dans un répertoire dédié
et l'image avec docker pull ghcr.io/bpx03/qengine:latest. Ne pas exécuter
pendant une session ni si le moteur habituel peut se relancer.
"""
import argparse
import json
import re
import signal
import subprocess
import sys
import time
import uuid
from pathlib import Path

PROFILE = json.loads(r'''__ENGINEX_PROFILE__''')
IMAGE = 'ghcr.io/bpx03/qengine:latest'
NAME = 'enginex-banc-qengine'
LABEL = 'eu.vonrodbox.qengine.banc'
NEMO = PROFILE['arch'] == 'nemochonk'
REPO = ('mistralai/NemoChonk-Nano-95B-A7B-Preview' if NEMO else
        'bpx03/Qwen4-35B-A3B-KF4-DenseINT8-QEngine')
MODEL = 'mistral-5-nano-qengine' if NEMO else 'qwen4-35b-a3b-qengine'
OPT = PROFILE['options']
GPUS = [v for v in (OPT['primary'], OPT['secondary']) if v is not None]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def command(*args, stdin=None, timeout=30):
    return subprocess.run(args, input=stdin, check=True, text=True,
                          stdout=subprocess.PIPE, timeout=timeout).stdout.strip()


def docker(*args, **kwargs):
    return command('docker', *args, **kwargs)


def cards():
    result = {}
    for gpu in GPUS:
        info = command('nvidia-smi', '-i', str(gpu),
                       '--query-gpu=name,driver_version,memory.total,memory.free',
                       '--format=csv,noheader,nounits')
        name, driver, total, free = info.split(', ')
        result[gpu] = dict(name=name, driver=driver, total=int(total), free=int(free))
    return result


def check(directory):
    require(directory.is_dir() and directory != Path('/') and ',' not in str(directory),
            'Répertoire de poids dédié requis.')
    expected = (['params.json', 'tekken.json', 'consolidated.safetensors.index.json']
                if NEMO else ['config.json', 'tokenizer.json', 'q35_nf4_build.json',
                              'model.safetensors.index.json'])
    require(not any(f.is_symlink() for f in directory.iterdir()),
            'Utilisez un dossier dédié avec les fichiers réels et sans liens symboliques.')
    for name in expected:
        require((directory / name).is_file(), 'Fichier manquant : ' + name)
    index = json.loads((directory / expected[-1]).read_text())
    shards = set(index['weight_map'].values())
    require(shards and all(Path(name).name == name and name.endswith('.safetensors')
                           and (directory / name).is_file() and (directory / name).stat().st_size
                           for name in shards), 'Poids incomplets.')
    require(not docker('ps', '-aq', '--filter', 'label=' + LABEL),
            'Un banc précédent existe encore. Vérifiez son état dans Docker.')
    image = docker('image', 'inspect', '-f', '{{.Id}}', IMAGE)
    require(re.fullmatch(r'sha256:[a-f0-9]{64}', image), 'Image QEngine introuvable.')
    gpu = cards()
    memory = int(re.search(r'MemAvailable:\s+(\d+)', Path('/proc/meminfo').read_text())[1]) // 1024
    print(json.dumps(dict(profile=PROFILE, image=image, gpu=gpu, ram_free_mib=memory, repo=REPO)))
    require(all(g['total'] - g['free'] < 1024 for g in gpu.values()), 'Carte déjà occupée.')
    # Borne prudente pour les poids et la mémoire de travail, hors autres services.
    minimum = max(16384, (59 if NEMO else 46) * 1024 - sum(g['free'] for g in gpu.values()) + 12288)
    require(memory >= minimum, f'Précaution du banc : au moins {minimum} Mio de RAM libre.')
    print('Vérification locale terminée. La compatibilité CUDA et le modèle seront contrôlés au démarrage.', file=sys.stderr)
    return image, gpu, memory


def launch_args(directory, owner, image, memory):
    devices = ','.join(map(str, GPUS))
    env = dict(QE_MODEL='/app/models/bench', QE_GPUS=devices, QE_FETCH_ASSETS=0,
               QE_MAX_SEQS=1, QE_READ_AHEAD=0, QE_KV_ARCHIVE_GB=0)
    if NEMO:
        env.update(M5_GDP='bf16' if OPT['original'] else 'int8', M5_KV='ram')
    else:
        env.update(QE_KV_BITS=4 if OPT['kv4'] else 8)
    # En milliards d'octets, comme dans EngineX.
    margin = OPT.get('margin_mib')
    free = ['--free-vram', f'{margin * 1048576 / 1e9:.3f}'] if margin else []
    return ['create', '--name', NAME, '--label', LABEL + '=' + owner, '--network', 'none',
            '--gpus', 'all', '--ipc=host', '--ulimit', 'memlock=-1',
            '--memory', f'{memory - 4096}m', '--mount',
            f'type=bind,src={directory},dst=/app/models/bench,readonly',
            *(x for k, v in env.items() for x in ('-e', f'{k}={v}')),
            image, *free, '--max-ctx', str(OPT['ctx']), '--think', '0']


# Ce code est exécuté par le Python de l'image, sans port publié.
PROBE = r"""
import json, sys, time, urllib.request, secrets
model, ctx = sys.argv[1], int(sys.argv[2])
def request(path, data=None):
    raw = json.dumps(data).encode() if data else None
    req = urllib.request.Request('http://127.0.0.1:8080/' + path, raw, {'Content-Type':'application/json'})
    return urllib.request.urlopen(req, timeout=180)
def check(ok, why):
    if not ok: raise RuntimeError(why)
start = time.monotonic()
while True:
    try:
        with request('v1/models') as r: models = json.load(r)['data']
        if models: break
    except OSError: pass
    check(time.monotonic() - start < 1200, 'Délai de chargement dépassé')
    time.sleep(2)
check(any(m['id'] == model for m in models), 'Modèle annoncé différent')
with request('props') as r:
    actual = json.load(r)['default_generation_settings']['n_ctx']
check(actual == ctx, f'Contexte réel {actual}, attendu {ctx}')
print(json.dumps(dict(model=model, ctx=actual, ready_s=time.monotonic()-start)), flush=True)
def stream(messages, **extra):
    text, name, args, call_id, done, finish = '', '', '', '', False, None
    first = None
    t = time.monotonic()
    with request('v1/chat/completions', dict(model=model, messages=messages,
                 stream=True, max_tokens=256, temperature=0, **extra)) as r:
        for line in r:
            if not line.startswith(b'data:'): continue
            data = line[5:].strip()
            if data == b'[DONE]':
                done = True
                break
            event = json.loads(data)
            check('error' not in event, 'Erreur dans le flux')
            for choice in event.get('choices', []):
                d = choice.get('delta', {})
                finish = choice.get('finish_reason') or finish
                if first is None and d.get('content'): first = time.monotonic()-t
                text += d.get('content') or ''
                for c in d.get('tool_calls') or []:
                    check(c.get('index', 0) == 0, 'Appels multiples')
                    check(not c.get('id') or not call_id or call_id == c['id'], 'Identifiant instable')
                    call_id = c.get('id') or call_id
                    f = c.get('function', {})
                    name += f.get('name') or ''
                    args += f.get('arguments') or ''
    check(done and finish in ('stop','tool_calls'), 'Flux incomplet')
    print(json.dumps(dict(first_text_s=first, total_s=time.monotonic()-t, finish=finish)), flush=True)
    return text.strip(), name, args, call_id, finish
text, _, _, _, finish = stream([dict(role='user', content='Recopie exactement ce mot sans ponctuation : été')])
check(text == 'été' and finish == 'stop', 'Texte de contrôle incorrect')
tool = dict(type='function',function=dict(name='lire', description='Lit la valeur demandée',
            parameters=dict(type='object',properties=dict(cle=dict(type='string', enum=['test'])),required=['cle'])))
messages = [dict(role='user',content='Appelle lire avec la clé test. Réponds uniquement par la valeur renvoyée.')]
_, name, args, cid, finish = stream(messages, tools=[tool], tool_choice='required')
check(cid and finish == 'tool_calls' and name == 'lire' and json.loads(args) == {'cle':'test'}, 'Appel incorrect')
value = str(100000 + secrets.randbelow(900000))
messages += [dict(role='assistant', content='', tool_calls=[dict(id=cid,type='function',function=dict(name=name,arguments=args))]),
             dict(role='tool',tool_call_id=cid,content=value)]
text, _, _, _, finish = stream(messages, tools=[tool], tool_choice='none')
check(text == value and finish == 'stop', 'Retour d’outil incorrect')
print(json.dumps(dict(texte=True, outil_simule=True)))
"""


def cleanup(cid, owner, before):
    identity = docker('inspect', '-f', '{{.Id}} {{index .Config.Labels "' + LABEL + '"}}', cid)
    require(identity == cid + ' ' + owner, 'Propriétaire du conteneur incertain.')
    docker('stop', '-t', '90', cid, timeout=110)
    require(docker('inspect', '-f', '{{.State.Running}} {{.State.Pid}}', cid) == 'false 0',
            'Arrêt non confirmé.')
    for _ in range(20):
        after = cards()
        if all(after[i]['free'] >= before[i]['free'] - 256 for i in GPUS):
            docker('rm', '-v', cid)
            print(json.dumps(dict(stopped=True, gpu=after)))
            return
        time.sleep(1)
    raise RuntimeError('VRAM non libérée. Vérifiez le banc avant toute reprise.')


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog='Poids requis : ' + REPO)
    parser.add_argument('dossier', type=Path, help='Répertoire local des poids natifs')
    parser.add_argument('--essai-isole', action='store_true', help='Démarrer sur une machine réservée au test')
    args = parser.parse_args()
    directory = args.dossier.resolve(strict=True)
    image, before, memory = check(directory)
    if not args.essai_isole:
        return
    owner = uuid.uuid4().hex
    cid = docker(*launch_args(directory, owner, image, memory))
    require(re.fullmatch('[a-f0-9]{64}', cid), 'Identifiant Docker incertain.')
    try:
        print(json.dumps(dict(container=cid)), flush=True)
        docker('start', cid)
        print(docker('exec', '-i', cid, 'python3', '-', MODEL, str(OPT['ctx']), stdin=PROBE, timeout=1900))
        print(json.dumps(dict(loaded_gpu=cards())))
    finally:
        cleanup(cid, owner, before)


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    main()
