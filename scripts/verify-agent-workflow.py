"""Verify native agent workflow tools through a portable MCP process on ssh pc.

Uses isolated state and existing subtitle fixtures. Never downloads video,
contacts paid providers, installs anything, or changes the original fixtures.
--live-search explicitly enables a two-source public search on the authorized host.
"""
import argparse
import concurrent.futures
from copy import deepcopy
import hashlib
import importlib.util
import json
import os
import sys
from pathlib import Path
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bundle', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--expected-tools', type=int, required=True)
    parser.add_argument('--anime-fixture', type=Path)
    parser.add_argument('--live-search', action='store_true')
    parser.add_argument('--subtitle-text-comparison', action='store_true')
    args = parser.parse_args()
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    spec = importlib.util.spec_from_file_location('benchmark', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(root / 'profile'))
    clients, calls, checks = [], [], []
    digest = lambda path: hashlib.sha256(Path(path).read_bytes()).hexdigest()
    audit = {'program_sha256': digest(args.bundle / 'torrentx.exe'), 'checks': checks, 'calls': calls}

    def start():
        directory = root / f'client-{len(clients)}'
        directory.mkdir()
        client = module.Mcp(args.bundle.resolve(), directory, env)
        clients.append(client)
        client.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {}, 'clientInfo': {'name': 'agent-workflow-verifier', 'version': '1'}})
        tools = client.request('tools/list', {})['tools']
        names = {tool['name'] for tool in tools}
        assert len(tools) == len(names) == args.expected_tools
        assert {'search_start', 'search_status', 'search_cancel', 'request_state'} <= names
        if args.anime_fixture:
            assert 'subtitle_validate' in names
        if args.subtitle_text_comparison:
            assert 'compare_subtitle_text' in names
        return client, names

    def call(client, name, arguments, fail=False):
        begin = time.perf_counter()
        raw = client.request('tools/call', {'name': name, 'arguments': arguments})
        value = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        elapsed = round((time.perf_counter() - begin) * 1000, 3)
        assert bool(raw.get('isError')) == fail, (name, value)
        calls.append({'tool': name, 'milliseconds': elapsed, 'arguments': deepcopy(arguments), 'result': value})
        return value

    def check(name, **facts):
        checks.append({'case': name, 'passed': True, **facts})

    original = b'1\n00:00:01,000 --> 00:00:02,000\nExample\n'
    subtitle = root / 'artifact.srt'
    subtitle.write_bytes(original)
    request = {'search': {'query': 'Work', 'category': 'anime', 'sources': ['nyaasi']}, 'analysis': {'target': {'title': 'Work', 'season': 2, 'episodes': {'start': 1, 'end': 1}}}, 'agent_stage': 'selected', 'selected': {'kind': 'torrent', 'info_hash_v1': 'a' * 40, 'file_id': 7}}
    try:
        client, names = start()
        saved = call(client, 'request_state', {'action': 'create', 'request': request, 'attach_artifacts': [{'role': 'subtitle', 'path': str(subtitle)}]})
        identifier = saved['request_id']
        assert saved['artifacts'][0]['state'] == 'unchanged' and saved['execution_performed'] is False
        assert client.close() == 0
        client, names = start()
        restored = call(client, 'request_state', {'action': 'read', 'request_id': identifier})
        assert restored == saved
        check('portable_process_restart_preserves_exact_request', request_id=identifier)
        subtitle.write_bytes(b'changed')
        assert call(client, 'request_state', {'action': 'read', 'request_id': identifier})['artifacts'][0]['state'] == 'changed'
        subtitle.unlink()
        assert call(client, 'request_state', {'action': 'read', 'request_id': identifier})['artifacts'][0]['state'] == 'missing_or_unreadable'
        subtitle.write_bytes(original)
        request['selected']['info_hash_v1'] = 'b' * 40
        updated = call(client, 'request_state', {'action': 'update', 'request_id': identifier, 'expected_revision': 1, 'request': request})
        assert updated['revision'] == 2 and updated['artifacts'][0]['state'] == 'stale_selection'
        conflict = call(client, 'request_state', {'action': 'archive', 'request_id': identifier, 'expected_revision': 1}, fail=True)
        assert 'Revision conflict' in conflict['error']
        check('changed_missing_and_other_selection_evidence_not_silently_reused')
        archived = call(client, 'request_state', {'action': 'archive', 'request_id': identifier, 'expected_revision': 2})
        assert archived['archived'] and subtitle.read_bytes() == original
        check('archive_preserves_subtitle_and_revision_history')

        created = call(client, 'request_state', {'action': 'create', 'request': request})
        other, _ = start()
        def archive(c):
            return c.request('tools/call', {'name': 'request_state', 'arguments': {'action': 'archive', 'request_id': created['request_id'], 'expected_revision': 1}})
        with concurrent.futures.ThreadPoolExecutor(2) as executor:
            results = list(executor.map(archive, [client, other]))
        assert sum(not value.get('isError') for value in results) == 1
        current = call(client, 'request_state', {'action': 'read', 'request_id': created['request_id']})
        assert current['revision'] == 2
        check('cross_process_compare_and_swap_commits_once')
        corrupted = call(client, 'request_state', {'action': 'create', 'request': request})
        path = root / 'profile/torrentx-requests' / corrupted['request_id'] / '00000000000000000001.json'
        path.with_suffix('.original').write_bytes(path.read_bytes())
        path.write_bytes(b'{')
        broken = call(client, 'request_state', {'action': 'read', 'request_id': corrupted['request_id']}, fail=True)
        assert 'Corrupt' in broken['error'] and path.read_bytes() == b'{'
        check('corrupt_latest_revision_not_reset')
        call(client, 'search_status', {'job_id': 'unknown'}, fail=True)

        if 'subtitle_validate' in names:
            assert args.anime_fixture, 'An existing real anime fixture is required'
            fixture = args.anime_fixture.resolve()
            previous = json.loads((fixture / 'audit.json').read_text(encoding='utf-8'))
            inputs = [fixture / 'reference-ar.srt', fixture / 'original-embedded-ar.ass']
            before = {str(path): digest(path) for path in inputs}
            for path in inputs:
                assert before[str(path)] == previous['input_hashes'][str(path)]
                result = call(client, 'subtitle_validate', {'subtitle_path': str(path), 'media_duration_seconds': previous['duration_seconds'], 'expected_language': 'ar'})
                assert result['cues']['valid'] == previous['cue_count'] == 296 and result['cues']['invalid'] == 0
                assert result['file_modified'] is False
                for field in ['synchronization_verified', 'translation_quality_verified', 'language_verified', 'completeness_verified']:
                    assert result[field] is False
            # Independent SRT parser measures every original cue's span.
            rows = module.cues(inputs[0])
            actual = call(client, 'subtitle_validate', {'subtitle_path': str(inputs[0]), 'media_duration_seconds': previous['duration_seconds']})
            assert abs(actual['timing']['first_seconds'] - min(row[0] for row in rows)) < .001
            assert abs(actual['timing']['last_seconds'] - max(row[1] for row in rows)) < .001
            short = root / 'short-anime.srt'
            short.write_text('\n\n'.join(f'{i}\n{module.timestamp(a)} --> {module.timestamp(b)}\n{text}' for i, (a, b, text) in enumerate(rows[:37], 1)) + '\n', encoding='utf-8')
            result = call(client, 'subtitle_validate', {'subtitle_path': str(short), 'media_duration_seconds': previous['duration_seconds'], 'expected_language': 'ar'})
            assert result['cues']['valid'] == 37 and 'ends_early_against_supplied_duration' in result['issues']
            assert before == {str(path): digest(path) for path in inputs}
            check('real_anime_srt_ass_and_short_candidate', cue_count=296, short_cue_count=37, original_sha256=before)

        if args.subtitle_text_comparison:
            assert args.anime_fixture, 'Use the real anime fixture for the same-language comparison'
            peer = call(client, 'compare_subtitle_text', {
                'reference': {'path': str(inputs[0]), 'role': 'peer', 'language': 'ar'},
                'candidates': [{'id': 'real-ass', 'path': str(inputs[1]), 'language': 'ar'},
                               {'id': 'short-srt', 'path': str(short), 'language': 'ar'}],
            })
            assert peer['state'] == 'completed' and peer['reference']['role'] == 'peer'
            assert peer['reference']['sha256'] == before[str(inputs[0])]
            real, truncated = peer['candidates']
            assert real['input']['sha256'] == before[str(inputs[1])]
            assert real['evidence']['full_file_summary']['time_aligned_groups'] > 200
            assert truncated['evidence']['full_file_summary']['reference_only_cues'] > 200
            assert len(peer['anchor_cues']) == 6
            for candidate in (real, truncated):
                assert sorted(cue for group in candidate['evidence']['samples'] for cue in group['reference_anchor_cues']) == sorted(peer['anchor_cues'])
            assert before == {str(path): digest(path) for path in inputs}
            check('real_same_language_text_review', reference_anchors=peer['anchor_cues'], candidates=[
                {'id': row['id'], 'summary': row['evidence']['full_file_summary']} for row in peer['candidates']])

            def srt(path, entries):
                path.write_text('\n\n'.join(
                    f'{i}\n{module.timestamp(start)} --> {module.timestamp(end)}\n{text}'
                    for i, (start, end, text) in enumerate(entries, 1)) + '\n', encoding='utf-8')

            original_track = root / 'comparison-original-ja.srt'
            pivot_track = root / 'comparison-pivot-en.srt'
            faithful = root / 'comparison-ar-a.srt'
            changed = root / 'comparison-ar-b.srt'
            srt(original_track, [(2, 6, '今は行かない。'), (10, 13, '鍵を置いてきた。')])
            srt(pivot_track, [(2, 6, 'I will not go now.'), (10, 13, 'I left the key behind.')])
            srt(faithful, [(2, 4, 'لن أذهب'), (4, 6, 'الآن.'), (10, 13, 'تركت المفتاح.')])
            srt(changed, [(2, 6, 'سأذهب الآن.'), (10, 13, 'تركت المفتاح.')])
            track_hashes = {str(path): digest(path) for path in (original_track, pivot_track, faithful, changed)}
            choices = [{'id': 'a', 'path': str(faithful), 'language': 'ar'},
                       {'id': 'b', 'path': str(changed), 'language': 'ar'}]
            for role, path, language, expected in (
                ('original', original_track, 'ja', '今は行かない。'),
                ('pivot', pivot_track, 'en', 'I will not go now.'),
            ):
                compared = call(client, 'compare_subtitle_text', {
                    'reference': {'path': str(path), 'role': role, 'language': language},
                    'candidates': choices, 'range_seconds': {'start': 1, 'end': 7},
                })
                assert compared['state'] == 'completed' and compared['reference']['role'] == role
                assert compared['translation_quality_assessed'] is False and compared['synchronization_verified'] is False
                first, second = [candidate['evidence']['samples'][0] for candidate in compared['candidates']]
                assert first['reference'][0]['text'] == second['reference'][0]['text'] == expected
                assert [cue['text'] for cue in first['candidate']] == ['لن أذهب', 'الآن.']
                assert [cue['text'] for cue in second['candidate']] == ['سأذهب الآن.']
                assert first['alignment'] == second['alignment'] == 'time_aligned'
                assert first['text_relation'] is None
                check('controlled_cross_language_review', reference_role=role, candidates=['a', 'b'])
            assert track_hashes == {path: digest(path) for path in track_hashes}

        if args.live_search:
            criteria = {'search': {'query': 'Mushoku Tensei S02', 'category': 'anime', 'sources': ['nyaasi', 'animetosho_community_006']}, 'analysis': {'target': {'title': 'Mushoku Tensei', 'season': 2}}, 'limits': {'timeout_seconds': 6, 'parallel_sources': 2, 'results_per_source': 10}, 'max_results': 5}
            search = call(client, 'search_start', criteria)
            assert search['selected_sources'] == criteria['search']['sources'] or set(search['selected_sources']) == set(criteria['search']['sources'])
            identifier = search['job_id']
            deadline = time.monotonic() + 20
            while not search['done'] and time.monotonic() < deadline:
                time.sleep(.5)
                search = call(client, 'search_status', {'job_id': identifier})
            if not search['done']:
                call(client, 'search_cancel', {'job_id': identifier})
                time.sleep(.1)
                search = call(client, 'search_status', {'job_id': identifier})
            assert search['done']
            check('two_source_public_progressive_search', state=search['state'], sources=search['result']['sources'], result_count=len(search['result']['results']))
            # Disconnect with another active search must drain it without a repeat.
            call(client, 'search_start', criteria)
            begin = time.perf_counter()
            assert client.close() == 0
            check('disconnect_cancels_active_search', milliseconds=round((time.perf_counter()-begin)*1000, 3))
    finally:
        for client in clients:
            if client.process.poll() is None:
                client.close()
        audit['all_mcp_stopped'] = all(client.process.poll() is not None for client in clients)
        audit['all_mcp_exit_zero'] = all(client.process.returncode == 0 for client in clients)
        audit['artifact_preserved'] = subtitle.read_bytes() == original
        audit['verification_completed'] = sys.exc_info()[0] is None
        (root / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    assert audit['all_mcp_stopped'] and audit['all_mcp_exit_zero'] and audit['artifact_preserved']
    print(json.dumps({'checks': len(checks), 'verification_completed': audit['verification_completed'], 'all_mcp_stopped': audit['all_mcp_stopped'], 'audit': str(root / 'audit.json')}))


if __name__ == '__main__':
    main()
