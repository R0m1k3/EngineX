#!/usr/bin/env python3
"""cuda.py <dossier> : outils de compilation CUDA 13.1, sans pilote ni image de 5 Go.

Composants redistribuables publiés par NVIDIA, chacun vérifié par sa somme.
"""
import hashlib
import json
import pathlib
import subprocess
import sys
import urllib.request

BASE = 'https://developer.download.nvidia.com/compute/cuda/redist/'
INDEX = 'redistrib_13.1.0.json'
INDEX_SHA256 = '55304d9d831bb095d9594aab276f96d2f0e30919f4cc1b3f6ca78cdb5f643e11'
PARTS = ['cuda_nvcc', 'cuda_crt', 'cuda_cudart', 'cuda_cccl', 'libnvvm', 'libnvptxcompiler', 'cuda_nvml_dev',
         'cuda_culibos', 'cuda_profiler_api']


def fetch(path, sha256):
    data = urllib.request.urlopen(BASE + path, timeout=300).read()
    if hashlib.sha256(data).hexdigest() != sha256:
        sys.exit(f'{path} : somme SHA-256 différente')
    return data


def main():
    out = pathlib.Path(sys.argv[1])
    out.mkdir(parents=True)
    index = json.loads(fetch(INDEX, INDEX_SHA256))
    for part in PARTS:
        file = index[part]['linux-x86_64']
        data = fetch(file['relative_path'], file['sha256'])
        subprocess.run(['tar', '-xJ', '-C', out, '--strip-components=1'], input=data, check=True)
        print(part, index[part]['version'], flush=True)


main()
