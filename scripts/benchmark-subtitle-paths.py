"""Compare selected subtitle workflows on existing real media, without searching.

Run on the media host. Supply an isolated, reviewed upstream subtitle_manager.py,
our portable bundle, and the earlier anime fixture directory. Nothing installs,
plays media, contacts providers, or modifies the original episode/subtitles.
The test-only remux preserves streams but labels its reference 'eng' so upstream
does not skip synchronization merely because embedded Arabic already exists.
Accuracy is measured against every original cue, independently of tool claims.
"""
import argparse
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import queue
import re
import shutil
import statistics
import subprocess
import sys
import threading
import time


def digest(path):
    h = hashlib.sha256()
    with Path(path).open('rb') as source:
        for block in iter(lambda: source.read(8 * 1024 * 1024), b''):
            h.update(block)
    return h.hexdigest()


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2), encoding='utf-8')


def cues(path):
    text = Path(path).read_text(encoding='utf-8-sig').replace('\r\n', '\n')
    rows = []
    for block in re.split(r'\n\s*\n', text.strip()):
        lines = block.splitlines()
        if len(lines) < 3:
            continue
        times = re.findall(r'(\d+):(\d+):(\d+)[,.](\d{3})', lines[1])
        if len(times) != 2:
            raise ValueError('Invalid SRT timestamp')
        rows.append((*[int(h)*3600 + int(m)*60 + int(s) + int(ms)/1000
                       for h, m, s, ms in times], '\n'.join(lines[2:])))
    return rows


def timestamp(seconds):
    ms = round(seconds * 1000)
    h, ms = divmod(ms, 3600000)
    m, ms = divmod(ms, 60000)
    s, ms = divmod(ms, 1000)
    return f'{h:02}:{m:02}:{s:02},{ms:03}'


def make_candidate(rows, output, case, duration):
    def transform(value, cue_start):
        if case == 'aligned':
            return value
        if case == 'constant':
            return value + 7.3
        if case == 'fps_drift':
            return value * (24000 / 1001) / 25 + 7.3
        return value + (7.3 if cue_start < duration / 2 else 16.3)
    Path(output).write_text('\n\n'.join(
        f'{i}\n{timestamp(transform(a, a))} --> {timestamp(transform(b, a))}\n{text}'
        for i, (a, b, text) in enumerate(rows, 1)) + '\n', encoding='utf-8')


def accuracy(output, expected):
    if not output or not Path(output).is_file():
        return {'output_exists': False, 'accurate_250ms': False}
    actual = cues(output)
    if len(actual) != len(expected):
        return {'output_exists': True, 'cue_count': len(actual), 'accurate_250ms': False}
    errors = [abs(a[i]-b[i])*1000 for a, b in zip(actual, expected) for i in (0, 1)]
    ordered = sorted(errors)
    return {'output_exists': True, 'cue_count': len(actual),
            'text_preserved': [r[2] for r in actual] == [r[2] for r in expected],
            'changed_text_cues': sum(a[2] != b[2] for a, b in zip(actual, expected)),
            'median_error_ms': round(statistics.median(errors), 3),
            'p95_error_ms': round(ordered[math.ceil(len(ordered)*.95)-1], 3),
            'max_error_ms': round(max(errors), 3),
            'boundaries_within_250ms_percent': round(sum(e <= 250.1 for e in errors)/len(errors)*100, 2),
            'accurate_250ms': all(e <= 250.1 for e in errors)}


class Mcp:
    def __init__(self, bundle, root, env):
        self.log = (root / 'mcp.stderr.log').open('wb')
        self.process = subprocess.Popen([str(bundle / 'torrentx.exe'), 'mcp'], env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log,
            text=True, encoding='utf-8')
        self.messages = queue.Queue()
        self.counter = 0
        self.calls = []
        def read():
            try:
                for line in self.process.stdout:
                    self.messages.put(json.loads(line))
            finally:
                self.messages.put({'reader_closed': True})
        threading.Thread(target=read, daemon=True).start()

    def request(self, method, params):
        self.counter += 1
        self.process.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': self.counter,
                                            'method': method, 'params': params})+'\n')
        self.process.stdin.flush()
        value = self.messages.get(timeout=140)
        if value.get('id') != self.counter or value.get('error'):
            raise RuntimeError(value)
        return value['result']

    def call(self, name, args):
        started = time.perf_counter()
        raw = self.request('tools/call', {'name': name, 'arguments': args})
        result = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        result = result.get('result') or result
        self.calls.append({'tool': name, 'seconds': round(time.perf_counter()-started, 4),
                           'arguments': json.loads(json.dumps(args)), 'result': result})
        if raw.get('isError') or result.get('error'):
            raise RuntimeError(f'Tool call failed: {name}: {result}')
        return result

    def close(self):
        self.process.stdin.close()
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait(timeout=5)
        self.log.close()
        return self.process.returncode


def worker(args):
    root, bundle = args.output.resolve(), args.bundle.resolve()
    source = {'kind': 'media', 'input': {'kind': 'local_file', 'path': str(args.media)}}
    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(args.profile),
               PATH=str(args.ffmpeg.parent)+os.pathsep+os.environ.get('PATH', ''))
    os.environ.update(env)
    result = {'mode': args.worker, 'output': None, 'calls': []}
    started = time.perf_counter()
    if args.worker == 'friend':
        spec = importlib.util.spec_from_file_location('reviewed_upstream', args.friend_module)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        t = time.perf_counter()
        reference = module.extract_stream_reference_timestamps(str(args.media), is_series=True)
        result['reference_seconds'] = round(time.perf_counter()-t, 4)
        write_json(root/'friend-reference.json', reference)
        if reference and reference.get('has_embedded_arabic'):
            result['state'] = 'embedded_arabic_skipped_sync'
        else:
            output = root/'friend-output.srt'
            shutil.copyfile(args.candidate, output)
            t = time.perf_counter()
            details = module.solve_and_apply_stream_sync([str(output)], reference)
            result.update(state='processed', output=str(output), details=details,
                          sync_seconds=round(time.perf_counter()-t, 4))
    else:
        client = Mcp(bundle, root, env)
        try:
            client.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                'clientInfo': {'name': 'selected-subtitle-path-benchmark', 'version': '1'}})
            tracks = client.call('subtitle_tracks', {'source': source})
            if args.discovery:
                result['state'] = tracks.get('state')
            else:
                comparison = {'source': source, 'stream_index': args.stream_index,
                              'candidates': [{'id': 'agent-selected', 'path': str(args.candidate)}]}
                compared = client.call('compare_subtitles', {'comparison': comparison})
                candidate = (compared.get('candidates') or [{}])[0]
                verdict = candidate.get('verdict', 'uncertain')
                result['initial_verdict'] = verdict
                needs_full_reference = candidate.get('requires_full_reference',
                    verdict not in ('compatible_samples', 'constant_offset'))
                result['initial_requires_full_reference'] = needs_full_reference
                output = root/'our-output.srt'
                if verdict == 'compatible_samples' and not needs_full_reference:
                    result.update(state='compatible_samples', output=str(args.candidate))
                elif verdict == 'constant_offset' and not needs_full_reference and candidate.get('suggested_offset_seconds') is not None:
                    shifted = client.call('subtitle_shift', {'subtitle_path': str(args.candidate),
                        'offset_seconds': candidate['suggested_offset_seconds'], 'output_path': str(output)})
                    result.update(state=shifted.get('state'), output=str(output))
                else:
                    reference = root/'selected-reference.ass'
                    extracted = client.call('subtitle_extract', {'source': source,
                        'stream_index': args.stream_index, 'output_path': str(reference)})
                    if reference.exists():
                        synced = client.call('subtitle_sync', {'reference_subtitle_path': str(reference),
                            'subtitle_path': str(args.candidate), 'output_path': str(output), 'timeout_seconds': 90})
                        result.update(state=synced.get('state'), output=str(output),
                                      sync_tool=synced.get('tool'), sync_success=synced.get('success'))
                    else:
                        result.update(state='reference_extraction_failed', extraction=extracted)
                if result.get('output') and Path(result['output']).exists():
                    comparison['candidates'][0]['path'] = result['output']
                    checked = client.call('compare_subtitles', {'comparison': comparison})
                    result['final_sample_verdict'] = (checked.get('candidates') or [{}])[0].get('verdict')
        finally:
            result['mcp_exit'] = client.close()
            result['all_services_stopped'] = client.process.poll() is not None
            result['calls'] = client.calls
            write_json(root/'worker-result.json', result)
    result['in_worker_seconds'] = round(time.perf_counter()-started, 4)
    write_json(root/'worker-result.json', result)


def benchmark(args):
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    fixture = args.fixtures.resolve()
    original_audit = json.loads((fixture/'audit.json').read_text(encoding='utf-8-sig'))
    episode = Path(original_audit['episode'])
    bundle = args.bundle.resolve()
    ffmpeg = next((bundle/'runtime/media').rglob('ffmpeg.EXE'))
    ffprobe = next((bundle/'runtime/media').rglob('ffprobe.EXE'))
    original_reference = fixture/'reference-ar.srt'
    expected = cues(original_reference)
    assert len(expected) == original_audit['cue_count']
    protected = {str(p): digest(p) for p in (episode, original_reference, fixture/'original-embedded-ar.ass')}
    assert protected[str(episode)] == original_audit['episode_sha256_before']
    variant = root/'same-episode-sync-reference.mkv'
    if shutil.disk_usage(root).free < episode.stat().st_size + 2*1024**3:
        raise RuntimeError('Insufficient scratch space')
    env = dict(os.environ, PATH=str(ffmpeg.parent)+os.pathsep+os.environ.get('PATH', ''))
    started = time.perf_counter()
    command = [str(ffmpeg), '-nostdin', '-v', 'error', '-n', '-i', str(episode),
        '-map', '0:v:0', '-map', f"0:{original_audit['audio_stream_index']}",
        '-map', f"0:{original_audit['subtitle_stream_index']}", '-c', 'copy',
        '-map_metadata', '-1', '-map_chapters', '-1', '-metadata:s:s:0', 'language=eng',
        '-metadata:s:s:0', 'title=Full Dialogue reference', str(variant)]
    subprocess.run(command, capture_output=True, check=True, timeout=120, env=env)
    metadata = json.loads(subprocess.run([str(ffprobe), '-v', 'error', '-show_streams',
        '-show_format', '-of', 'json', str(variant)], capture_output=True, check=True, timeout=20).stdout)
    selected = next(s for s in metadata['streams'] if s['codec_type'] == 'subtitle')
    assert selected['codec_name'] == 'ass' and selected['tags']['language'] == 'eng'
    profile = root/'isolated-profile'
    profile.mkdir()
    shutil.copyfile(fixture/'profile/sync-engines.json', profile/'sync-engines.json')
    audit = {'episode': str(episode), 'protected_sha256_before': protected,
        'friend_module_sha256': digest(args.friend_module), 'our_executable_sha256': digest(bundle/'torrentx.exe'),
        'our_timing_helper_sha256': digest(bundle/'skills/torrentx/subtitle_timing.py'),
        'baseline_bundle': str(args.baseline_bundle.resolve()) if args.baseline_bundle else None,
        'baseline_executable_sha256': digest(args.baseline_bundle/'torrentx.exe') if args.baseline_bundle else None,
        'baseline_timing_helper_sha256': digest(args.baseline_bundle/'skills/torrentx/subtitle_timing.py') if args.baseline_bundle else None,
        'cue_count': len(expected), 'network_host': 'ssh pc', 'provider_requests': False,
        'search_and_release_selection': 'Fixed explicit agent choice; neither implementation searches or selects a release.',
        'scope': 'Subtitle preparation only on host-local media; excludes search, subtitle-provider latency, CDN/P2P transfer, playback and LLM inference.',
        'accuracy_basis': 'Every start/end compared independently with original embedded subtitle timing; not phoneme or translation quality.',
        'variant': {'path': str(variant), 'bytes': variant.stat().st_size,
            'sha256': digest(variant), 'preparation_seconds': round(time.perf_counter()-started, 3),
            'changes': 'Stream-copy full video, original Japanese audio and original Arabic ASS; reference tagged eng only to exercise upstream external-sync branch.'},
        'rows': [], 'discovery': []}
    write_json(root/'audit.json', audit)
    try:
        for case in ('discovery', 'aligned', 'constant', 'fps_drift', 'piecewise'):
            candidate = root/(case+'.srt')
            make_candidate(expected, candidate, case if case != 'discovery' else 'aligned', float(metadata['format']['duration']))
            for repeat in range(1, args.repeats+1):
                order = ('friend', 'before', 'ours') if args.baseline_bundle else ('friend', 'ours')
                if repeat % 2 == 0:
                    order = tuple(reversed(order))
                for mode in order:
                    output = root/f'{case}-{repeat}-{mode}'
                    output.mkdir()
                    selected_bundle = args.baseline_bundle.resolve() if mode == 'before' else bundle
                    params = [sys.executable, str(Path(__file__).resolve()), '--worker', 'ours' if mode == 'before' else mode,
                        '--bundle', str(selected_bundle), '--friend-module', str(args.friend_module.resolve()),
                        '--output', str(output), '--media', str(episode if case == 'discovery' else variant),
                        '--candidate', str(candidate), '--profile', str(profile), '--ffmpeg', str(ffmpeg),
                        '--stream-index', str(selected['index'])]
                    if case == 'discovery':
                        params.append('--discovery')
                    t = time.perf_counter()
                    with (output/'stdout.log').open('wb') as stdout, (output/'stderr.log').open('wb') as stderr:
                        process = subprocess.run(params, stdout=stdout, stderr=stderr, timeout=160, env=env)
                    elapsed = time.perf_counter()-t
                    saved = output/'worker-result.json'
                    detail = json.loads(saved.read_text(encoding='utf-8')) if saved.exists() else {}
                    row = {'case': case, 'repeat': repeat, 'mode': mode, 'exit': process.returncode,
                        'wall_seconds': round(elapsed, 4), 'state': detail.get('state'),
                        'initial_verdict': detail.get('initial_verdict'), 'sync_tool': detail.get('sync_tool'),
                        'final_sample_verdict': detail.get('final_sample_verdict'),
                        'evidence': str(saved), 'services_stopped': detail.get('all_services_stopped', mode == 'friend')}
                    if case != 'discovery':
                        row.update(accuracy(detail.get('output'), expected))
                    audit['discovery' if case == 'discovery' else 'rows'].append(row)
                    write_json(root/'audit.json', audit)
                    print(json.dumps(row, ensure_ascii=False), flush=True)
        summary = []
        for case in ('aligned', 'constant', 'fps_drift', 'piecewise'):
            for mode in (('ours', 'before', 'friend') if args.baseline_bundle else ('ours', 'friend')):
                rows = [r for r in audit['rows'] if r['case'] == case and r['mode'] == mode]
                summary.append({'case': case, 'mode': mode,
                    'median_wall_seconds': round(statistics.median(r['wall_seconds'] for r in rows), 4),
                    'accurate_trials': sum(r.get('accurate_250ms', False) for r in rows), 'trials': len(rows),
                    'worst_error_ms': max((r.get('max_error_ms', math.inf) for r in rows)),
                    'all_text_preserved': all(r.get('text_preserved', False) for r in rows)})
        audit['summary'] = summary
    finally:
        audit['protected_sha256_after'] = {p: digest(p) for p in protected}
        audit['originals_preserved'] = audit['protected_sha256_after'] == protected
        audit['all_services_stopped'] = all(r['services_stopped'] for r in audit['rows']+audit['discovery'])
        # This exact path was created exclusively by this invocation, never the episode.
        variant.unlink()
        audit['scratch_video_removed'] = not variant.exists()
        write_json(root/'audit.json', audit)
    assert audit['originals_preserved'] and audit['all_services_stopped']
    print(json.dumps({'completed': True, 'audit': str(root/'audit.json'), 'summary': audit['summary']}), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bundle', required=True, type=Path)
    parser.add_argument('--baseline-bundle', type=Path, help='Optionally measure the previous bundle on identical inputs in the same run')
    parser.add_argument('--friend-module', required=True, type=Path)
    parser.add_argument('--fixtures', type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--repeats', default=2, type=int, choices=range(1, 6))
    parser.add_argument('--worker', choices=('ours', 'friend'), help=argparse.SUPPRESS)
    parser.add_argument('--media', type=Path, help=argparse.SUPPRESS)
    parser.add_argument('--candidate', type=Path, help=argparse.SUPPRESS)
    parser.add_argument('--profile', type=Path, help=argparse.SUPPRESS)
    parser.add_argument('--ffmpeg', type=Path, help=argparse.SUPPRESS)
    parser.add_argument('--stream-index', type=int, help=argparse.SUPPRESS)
    parser.add_argument('--discovery', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.worker:
        worker(args)
    else:
        if not args.fixtures:
            parser.error('--fixtures is required')
        benchmark(args)
