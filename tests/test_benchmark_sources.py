"""Guard benchmark comparisons against false speed wins from errors or no work."""
import importlib.util
from pathlib import Path
import unittest
import contextlib
import hashlib
import io
import json
import tempfile
from types import SimpleNamespace
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    'benchmark_sources', Path(__file__).resolve().parents[1] / 'scripts/benchmark-sources.py')
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)

spec = importlib.util.spec_from_file_location(
    'verify_live_sources', Path(__file__).resolve().parents[1] / 'scripts/verify-live-sources.py')
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)


class BenchmarkComparisons(unittest.TestCase):
    def test_only_successful_positive_matching_pairs_are_comparable(self):
        good = dict(status='completed', identities=['hash'], configuration_diagnostic=False)
        self.assertTrue(benchmark.comparable_pair(good, good))
        for change in [dict(status='failed'), dict(status='timed_out'),
                       dict(identities=[]), dict(identities=['different']),
                       dict(configuration_diagnostic=True)]:
            self.assertFalse(benchmark.comparable_pair(good, {**good, **change}))

    def test_jackett_configuration_row_is_preserved_but_not_counted(self):
        report = dict(sources=[dict(source_id='jackett', status='completed', result_count=1,
                                   elapsed_ms=1, error=None)],
                      results=[dict(title='Jackett: API key missing! Search: nirvana in fire',
                                    reference=dict(uri='http://127.0.0.1:9117'))])
        details = benchmark.report_details(report, 'jackett')
        self.assertTrue(details['configuration_diagnostic'])
        self.assertEqual(details['unique_results'], 0)
        self.assertEqual(details['result_count'], 1)

    def test_report_must_belong_to_exactly_the_selected_source(self):
        report = dict(sources=[dict(source_id='different')], results=[])
        with self.assertRaises(ValueError):
            benchmark.report_details(report, 'torrentdownloads')

    def test_live_title_labels_follow_query_and_keep_default_aliases(self):
        self.assertTrue(live.title_match('Interstellar.2014.REMUX', 'Interstellar'))
        self.assertFalse(live.title_match('Nirvana in Fire', 'Interstellar'))
        self.assertTrue(live.title_match('Lang Ya Bang'))
        self.assertFalse(live.title_match('anything', '---'))

    def test_live_verifier_explicitly_selects_all_registered_sources(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder);bundle = root/'bundle'
            plugins = bundle/'resources/qbit/engines';plugins.mkdir(parents=True)
            (bundle/'torrentx.exe').write_bytes(b'fixture executable; never launched')
            sources = []
            for i in range(86):
                identifier = f'source{i}'
                (plugins/(identifier+'.py')).write_bytes(b'# fixture')
                sources.append(dict(id=identifier,name=identifier,sha256=hashlib.sha256(b'# fixture').hexdigest()))
            (bundle/'resources/sources.json').write_text(json.dumps(dict(sources=sources)))
            commands = []
            def run(command, **options):
                commands.append(command)
                selected = command[command.index('--source')+1].split(',')
                self.assertEqual(set(selected), {source['id'] for source in sources})
                report = dict(query='Interstellar',results=[],sources=[dict(source_id=s,status='completed',
                    result_count=0,elapsed_ms=1,limited=False,error=None) for s in selected])
                options['stdout'].write(json.dumps(report).encode())
                return SimpleNamespace(returncode=0)
            arguments = ['verify-live-sources.py','--bundle',str(bundle),'--output',str(root/'result'),'--query','Interstellar']
            with patch('sys.argv',arguments), patch.object(live.subprocess,'run',side_effect=run), contextlib.redirect_stdout(io.StringIO()):
                live.main()
            self.assertEqual(len(commands),2)
            state=json.loads((root/'result/state.json').read_text())
            self.assertEqual(state['phase'],'completed')


if __name__ == '__main__':
    unittest.main()
