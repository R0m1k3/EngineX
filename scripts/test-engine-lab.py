"""Contrats locaux du banc. Aucun appel réseau, Docker ou GPU."""
from pathlib import Path
import runpy
import sys
import unittest

lab = runpy.run_path(str(Path(__file__).with_name('engine-lab.py')))
base = dict(engine='strata', preset_id=1, revision=2, check=['/bin/true'], stopped=['/bin/true'],
            test=[sys.executable, '-c', '''import json,os
assert "ENGINEX_ADMIN_KEY" not in os.environ
print(json.dumps(dict(text_ok=True, tools_ok=True, ctx=32768, log="privé")))'''])
job = dict(engine='strata', preset_id=1, revision=2, id=1, action='test')


class Control(unittest.TestCase):
    def test_only_local_argv(self):
        for command in ('/bin/true', ['relative'], [], [1]):
            with self.assertRaises(ValueError):
                lab['profile_map']([dict(base,test=command)])
        for body in (dict(job, revision=3), dict(job,action='shell'), dict(job,action='install')):
            with self.assertRaises(ValueError):
                lab['execute'](body,base,lambda _:False)
        for profiles in ([], [base, base], [base, dict(base, revision=3)], [dict(base, revision=True)]):
            with self.assertRaises(ValueError):
                lab['profile_map'](profiles)

    def test_result_contains_no_raw_logs(self):
        r=lab['execute'](job,base,lambda _:False)
        self.assertTrue(r['ok'] and r['stopped'] and r['text_ok'] and r['tools_ok'])
        self.assertEqual(r['n_ctx'],32768)
        self.assertNotIn('log',r)

    def test_busy_or_failed(self):
        r=lab['execute'](job,dict(base,stopped=['/bin/false']),lambda _:False)
        self.assertFalse(r['ok'] or r['stopped'])
        r=lab['execute'](job,dict(base,test=['/bin/false']),lambda _:False)
        self.assertFalse(r['ok'])
        self.assertTrue(r['stopped'])

    def test_install_requires_successful_probe(self):
        r=lab['execute'](dict(job,action='install'),dict(base,install=['/bin/true'],check=['/bin/false']),lambda _:False)
        self.assertFalse(r['ok'])

    def test_cancel_stops_the_process(self):
        r=lab['execute'](job,dict(base,test=['/bin/sleep','30']),lambda _:True)
        self.assertFalse(r['ok'])
        self.assertTrue(r['stopped'])


if __name__ == '__main__':
    unittest.main()
