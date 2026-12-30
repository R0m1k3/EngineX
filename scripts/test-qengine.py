"""Contrats du script exporté, sans réseau, sans Docker et sans GPU."""
import io
import json
import sys
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch, Mock

SOURCE = (Path(__file__).resolve().parents[1] / 'crates/server/src/qengine.py').read_text()


def load(arch='nemochonk', **options):
    profile = {'arch': arch, 'id': 42, 'revision': 3, 'options': {
        'primary': 0, 'secondary': 1, 'ctx': 32768, 'original': True, 'kv4': True}}
    profile['options'].update(options)
    ns = {'__name__': 'banc'}
    exec(SOURCE.replace('__ENGINEX_PROFILE__', json.dumps(profile)), ns)
    return ns


class Banc(unittest.TestCase):
    def test_isolation_and_settings(self):
        for arch, setting in [('nemochonk', 'M5_GDP=bf16'), ('qwen4exp', 'QE_KV_BITS=4')]:
            args = load(arch)['launch_args']('/modele', 'abc', 'image', 64000)
            self.assertIn(setting, args)
            self.assertIn('QE_GPUS=0,1', args)
            self.assertIn('type=bind,src=/modele,dst=/app/models/bench,readonly', args)
            self.assertEqual(args[args.index('--network') + 1], 'none')
            self.assertNotIn('-p', args)
            self.assertEqual(args[-4:], ['--max-ctx', '32768', '--think', '0'])

    def test_margin_is_optional(self):
        args = load(margin_mib=512)['launch_args']('/modele', 'abc', 'image', 64000)
        self.assertEqual(args[args.index('--free-vram') + 1], '0.537')
        self.assertNotIn('--free-vram', load()['launch_args']('/modele', 'abc', 'image', 64000))

    def test_gpu_context_and_precision_matrix(self):
        for arch in ('nemochonk', 'qwen4exp'):
            for primary, secondary in ((0, None), (1, None), (0, 1), (1, 0)):
                devices = str(primary) if secondary is None else f'{primary},{secondary}'
                for ctx in (32768, 65536, 131072):
                    for mode in (False, True):
                        with self.subTest(arch=arch, devices=devices, ctx=ctx, mode=mode):
                            ns = load(arch, primary=primary, secondary=secondary, ctx=ctx,
                                      original=mode, kv4=mode)
                            args = ns['launch_args']('/modele', 'abc', 'image', 64000)
                            self.assertIn('QE_GPUS=' + devices, args)
                            self.assertEqual(args[args.index('--max-ctx') + 1], str(ctx))
                            if arch == 'nemochonk':
                                self.assertIn('M5_GDP=bf16' if mode else 'M5_GDP=int8', args)
                            else:
                                self.assertIn('QE_KV_BITS=4' if mode else 'QE_KV_BITS=8', args)

    def test_wrong_owner_never_stopped(self):
        ns = load()
        ns['docker'] = Mock(return_value='id autre')
        with self.assertRaises(RuntimeError):
            ns['cleanup']('id', 'nous', {})
        self.assertEqual(ns['docker'].call_count, 1)

    def test_probe_failure_cleans_up_only_owned_container(self):
        ns = load()
        cid = 'a' * 64
        owner = None
        actions = []

        def docker(action, *args, **kwargs):
            nonlocal owner
            actions.append(action)
            if action == 'create':
                owner = args[args.index('--label') + 1].split('=')[1]
                return cid
            if action == 'exec':
                raise RuntimeError('sonde')
            if action == 'inspect':
                return 'false 0' if 'Pid' in args[1] else cid + ' ' + owner

        gpu = {0: {'free': 16000}, 1: {'free': 12000}}
        ns.update(docker=docker, cards=lambda: gpu, check=lambda _: ('image', gpu, 64000))
        with patch.object(sys, 'argv', ['test', '.', '--essai-isole']), redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, 'sonde'):
                ns['main']()
        self.assertEqual(actions, ['create', 'start', 'exec', 'inspect', 'stop', 'inspect', 'rm'])

    def probe(self, arch, truncated=False):
        ns = load(arch)
        model = ns['MODEL']

        def open_request(req, **kwargs):
            if req.full_url.endswith('models'):
                return io.BytesIO(json.dumps({'data': [{'id': model}]}).encode())
            if req.full_url.endswith('props'):
                return io.BytesIO(b'{"default_generation_settings":{"n_ctx":32768}}')
            data = json.loads(req.data)
            self.assertEqual(data['model'], model)
            self.assertTrue(data['stream'])
            finish = 'stop'
            if data.get('tool_choice') == 'required':
                finish = 'tool_calls'
                deltas = [{'tool_calls': [{'id': 'a', 'function': {'name': 'lire', 'arguments': '{"cle":'}}]},
                          {'tool_calls': [{'function': {'arguments': '"test"}'}}]}]
            elif data.get('tool_choice') == 'none':
                self.assertEqual(data['messages'][-1]['tool_call_id'], 'a')
                deltas = [{'content': data['messages'][-1]['content']}]
            else:
                deltas = [{'content': 'é'}, {'content': 'té'}]
            deltas.append({})
            events = ''.join('data: ' + json.dumps({'choices': [{'delta': d, 'finish_reason': None if d else finish}]})
                             + '\n\n' for d in deltas)
            return io.BytesIO((events + ('' if truncated else 'data: [DONE]\n\n')).encode())

        with patch('urllib.request.urlopen', open_request), patch.object(sys, 'argv', ['-', model, '32768']), redirect_stdout(io.StringIO()):
            exec(ns['PROBE'], {})

    def test_fragmented_stream_and_return(self):
        for arch in ['nemochonk', 'qwen4exp']:
            self.probe(arch)

    def test_reject_incomplete_stream(self):
        with self.assertRaisesRegex(RuntimeError, 'Flux incomplet'):
            self.probe('nemochonk', truncated=True)


if __name__ == '__main__':
    unittest.main()
