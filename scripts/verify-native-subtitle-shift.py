"""Parity and paired overhead checks for native constant subtitle shifting.

Run on the authorized media host. Uses existing bundles, creates a NEW output
folder, never searches or downloads media, and keeps both successful and failed
receipts. The original subtitle bytes must remain unchanged.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--before-bundle', type=Path, required=True)
    parser.add_argument('--after-bundle', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--real-subtitle', type=Path)
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    spec = importlib.util.spec_from_file_location('mcp_helpers', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    helper = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helper)
    clients = {}
    trials = []
    protected = {}
    def raw(client, tool, arguments):
        reply = client.request('tools/call', {'name': tool, 'arguments': arguments})
        return reply.get('structuredContent') or json.loads(reply['content'][0]['text'])
    def norm(result):
        return {k: v for k, v in result.items() if k not in ('job_id', 'output_file')}
    try:
        for label, bundle in [('before', args.before_bundle), ('after', args.after_bundle)]:
            root = out / label
            root.mkdir()
            client = helper.Mcp(bundle.resolve(), root, dict(os.environ, TORRENTX_CONFIG_DIR=str(root / 'profile')))
            clients[label] = client
            client.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'shift-parity', 'version': '1'}})
            tools = {tool["name"] for tool in client.request("tools/list", {})["tools"]}
            assert "subtitle_shift" in tools
        fixtures = []
        for extension in ('srt', 'vtt', 'ass', 'ssa'):
            for encoding in ('utf-8', 'utf-8-sig', 'utf-16-le', 'utf-16-be'):
                for newline in ('\n', '\r\n'):
                    if extension in ('srt', 'vtt'):
                        text = '1\n00:00:10,000 --> 00:00:12,000\n{\\i1}سلام، عربي\\NSecond line!\n'
                        if extension == 'vtt':
                            text = 'WEBVTT\n\ncue-one\n00:10.000 --> 00:12.000 align:start\nسلام <b>hello</b>\n'
                    else:
                        text = '[Script Info]\nTitle: preserved\n[V4+ Styles]\nStyle: Default,Font,30\n[Events]\nFormat: Layer, End, Start, Style, Text\nDialogue: 0,0:00:12.00,0:00:10.00,Default,{\\i1}سلام\\Nhello, comma\n'
                    text = text.replace('\n', newline)
                    data = text.encode(encoding)
                    if encoding == 'utf-16-le': data = b'\xff\xfe' + data
                    if encoding == 'utf-16-be': data = b'\xfe\xff' + data
                    path = out / f'fixture-{len(fixtures)}.{extension}'
                    path.write_bytes(data)
                    fixtures.append(path)
        if args.real_subtitle:
            path = args.real_subtitle.resolve()
            assert path.is_file()
            fixtures.append(path)
        for path in fixtures:
            protected[str(path)] = hashlib.sha256(path.read_bytes()).hexdigest()
        for index, path in enumerate(fixtures):
            results = {}
            for label in ('before', 'after'):
                output = out / f'{index}-{label}{path.suffix}'
                request = {'subtitle_path': str(path), 'offset_seconds': 2.5, 'output_path': str(output)}
                result = raw(clients[label], 'subtitle_shift', request)
                assert result['state'] == 'completed', result
                results[label] = (result, output.read_bytes())
                status = raw(clients[label], 'execution_status', {'job_id': result['job_id']})
                assert status['state'] == 'completed' and status['output_file'] == str(output) and status['operation'] == 'status', status
                retry = raw(clients[label], 'subtitle_shift', request)
                assert retry['state'] == 'failed'
                assert output.read_bytes() == results[label][1]
            assert norm(results['before'][0]) == norm(results['after'][0]), results
            assert results['before'][1] == results['after'][1], str(path)
        source = fixtures[0]
        for offset in (True, '1', 3601, -11):
            for label in ('before', 'after'):
                output = out / f'invalid-{label}-{str(offset)}.srt'
                result = raw(clients[label], 'subtitle_shift', {'subtitle_path': str(source), 'offset_seconds': offset, 'output_path': str(output)})
                assert result['state'] == 'failed' and not output.exists(), result
        source = args.real_subtitle.resolve() if args.real_subtitle else source
        for repeat in range(7):
            order = ('before', 'after') if repeat % 2 == 0 else ('after', 'before')
            for label in order:
                output = out / f'paired-{repeat}-{label}{source.suffix}'
                start = time.perf_counter()
                result = raw(clients[label], 'subtitle_shift', {'subtitle_path': str(source), 'offset_seconds': 2.5, 'output_path': str(output)})
                elapsed = time.perf_counter() - start
                assert result['state'] == 'completed', result
                trials.append({'version': label, 'repeat': repeat, 'seconds': elapsed})
        assert all(hashlib.sha256(Path(p).read_bytes()).hexdigest() == h for p, h in protected.items())
    finally:
        exits = {label: client.close() for label, client in clients.items()}
        assert all(code == 0 for code in exits.values()), exits
    # A deliberately missing interpreter must not prevent the migrated operation
    # or subsequent status reads. Keep stdin open until each reply arrives.
    environment = dict(os.environ, TORRENTX_CONFIG_DIR=str(out / 'no-python-profile'))
    process = subprocess.Popen([str(args.after_bundle.resolve() / 'torrentx.exe'), '--python', str(out / 'missing-python.exe'), 'mcp'],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, encoding='utf-8', env=environment)
    def request(identifier, method, params):
        process.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': identifier, 'method': method, 'params': params})+'\n')
        process.stdin.flush()
        reply = json.loads(process.stdout.readline())
        assert reply.get('id') == identifier and 'error' not in reply, reply
        return reply['result']
    try:
        request(1, 'initialize', {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'no-python-proof', 'version': '1'}})
        output = out / ('without-python' + fixtures[0].suffix)
        reply = request(2, 'tools/call', {'name': 'subtitle_shift', 'arguments': {'subtitle_path': str(fixtures[0]), 'offset_seconds': 2.5, 'output_path': str(output)}})
        result = reply.get('structuredContent') or json.loads(reply['content'][0]['text'])
        assert result['state'] == 'completed', result
        reply = request(3, 'tools/call', {'name': 'execution_status', 'arguments': {'job_id': result['job_id']}})
        status = reply.get('structuredContent') or json.loads(reply['content'][0]['text'])
        assert status['state'] == 'completed' and status['operation'] == 'status', status
    finally:
        process.stdin.close()
        assert process.wait(timeout=30) == 0
    assert output.read_bytes() == (out / ('0-after' + fixtures[0].suffix)).read_bytes()
    summary = {label: statistics.median([row['seconds'] for row in trials if row['version'] == label]) for label in ('before', 'after')}
    audit = {'success': True, 'byte_identical_fixture_count': len(fixtures), 'real_subtitle_included': bool(args.real_subtitle),
        'trials': trials, 'median_seconds': summary, 'source_sha256': protected, 'all_mcp_stopped': True, 'shift_and_status_without_python': True,
        'native_program_sha256': hashlib.sha256((args.after_bundle / 'torrentx.exe').read_bytes()).hexdigest(),
        'scope': 'Explicit constant shift parity and overhead; no claim about synchronization accuracy against audio'}
    (out / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    print(json.dumps(audit, ensure_ascii=False, indent=2))


if __name__ == '__main__':
    main()
