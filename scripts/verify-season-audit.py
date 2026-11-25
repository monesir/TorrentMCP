"""Test a portable audit_season tool using local media on the verification PC."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bundle', type=Path, required=True)
    parser.add_argument('--ffmpeg', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--anime-audit', type=Path)
    parser.add_argument('--expected-tools', type=int, default=34)
    args = parser.parse_args()
    bundle = args.bundle.resolve()
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    spec = importlib.util.spec_from_file_location(
        'mcp_fixture_client', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)

    season_dir = root / 'Season 02'
    season_dir.mkdir()
    ar = root / 'arabic.srt'
    en = root / 'english.srt'
    ar.write_text('1\n00:00:00,050 --> 00:00:00,700\nمرحبا بكم\n', encoding='utf-8')
    en.write_text('1\n00:00:00,050 --> 00:00:00,700\nWelcome\n', encoding='utf-8')

    def episode(path, subtitle, language, codec):
        subprocess.run([
            str(args.ffmpeg.resolve()), '-hide_banner', '-loglevel', 'error', '-nostdin',
            '-f', 'lavfi', '-i', 'testsrc2=size=160x90:rate=24:duration=1',
            '-i', str(subtitle), '-map', '0:v:0', '-map', '1:s:0',
            '-c:v', 'libx264', '-threads', '1', '-preset', 'ultrafast',
            '-c:s', codec, '-metadata:s:s:0', f'language={language}', str(path),
        ], check=True, capture_output=True, timeout=30)

    episode(season_dir / 'Story_S02E00.mkv', ar, 'ara', 'srt')
    episode(season_dir / 'Story S02E01 [A].mkv', en, 'eng', 'srt')
    for name in ['Story S02E01 [B].mkv', 'Story S02E02.mkv', 'Story S02E06.mkv',
                 'Story S01E03.mkv', 'Story S02E03 sample.mkv']:
        shutil.copyfile(season_dir / 'Story S02E01 [A].mkv', season_dir / name)
    (season_dir / 'Story S02E03 empty.mkv').touch()
    (season_dir / 'Story S02E04.mkv').write_bytes(b'invalid media')
    episode(season_dir / 'Story S02E05.mp4', ar, 'ara', 'mov_text')
    episode_subs = season_dir / 'Subs' / 'Story S02E01 [B]'
    episode_subs.mkdir(parents=True)
    shutil.copyfile(ar, episode_subs / 'Arabic.srt')
    shutil.copyfile(ar, season_dir / 'Story S02E02.Remux.ar.srt')
    shutil.copyfile(ar, season_dir / 'Story S02E06.ar.forced.srt')
    baseline = {str(path): module.digest(path) for path in season_dir.rglob('*') if path.is_file()}

    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(root / 'profile'))
    client = module.Mcp(bundle, root, env)
    audit = {'program_sha256': module.digest(bundle / 'torrentx.exe'), 'checks': [], 'calls': []}

    def call(arguments, failure=False):
        start = time.perf_counter()
        raw = client.request('tools/call', {'name': 'audit_season', 'arguments': arguments})
        result = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        audit['calls'].append({'milliseconds': (time.perf_counter() - start) * 1000,
                               'arguments': arguments, 'result': result})
        assert bool(raw.get('isError')) == failure, result
        return result

    try:
        client.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                                      'clientInfo': {'name': 'local-season-verifier', 'version': '1'}})
        tools = {tool['name'] for tool in client.request('tools/list', {})['tools']}
        assert len(tools) == args.expected_tools and 'audit_season' in tools
        request = {'directory': str(season_dir), 'season': 2, 'episodes': {'start': 0, 'end': 7}}
        result = call(request)
        coverage = result['coverage']
        assert coverage['present_episodes'] == [0, 1, 2, 4, 5, 6], coverage
        assert coverage['missing_episodes'] == [3, 7], coverage
        assert coverage['duplicate_episodes'] == [1], coverage
        assert coverage['arabic_missing_episodes'] == [2], coverage
        assert coverage['arabic_limited_only_episodes'] == [6], coverage
        assert coverage['arabic_unknown_episodes'] == [4], coverage
        assert result['scan']['extras_skipped'] == result['scan']['other_season_files'] == result['scan']['empty_videos_skipped'] == 1
        versions = {Path(row['path']).name: row for row in result['files']}
        assert versions['Story S02E01 [A].mkv']['arabic_subtitle'] == 'missing'
        assert versions['Story S02E01 [B].mkv']['sidecars'][0]['basis'] == 'arabic_label_and_script'
        assert versions['Story S02E05.mp4']['embedded_probe'] == 'ffprobe_bounded'
        assert versions['Story S02E05.mp4']['arabic_subtitle'] == 'present'
        assert versions['Story_S02E00.mkv']['embedded_probe'] == 'matroska_track_headers'
        assert versions['Story_S02E00.mkv']['arabic_subtitle'] == 'present'
        assert not versions['Story S02E02.mkv']['sidecars']
        audit['checks'].append('known_episodes_duplicates_matroska_mp4_and_arabic_sidecars')

        unnumbered = season_dir / 'No episode number.mkv'
        shutil.copyfile(season_dir / 'Story S02E01 [A].mkv', unnumbered)
        second = call(dict(request, probe_limit=0))
        assert second['coverage']['missing_episodes'] == []
        assert second['coverage']['unresolved_episodes'] == [3, 7]
        assert second['coverage']['arabic_unknown_episodes'] == [0, 2, 4, 5, 6]
        assert second['scan']['embedded_probe_attempts'] == 0
        assert all(file['embedded_probe'] == 'not_probed' for file in second['files'])
        audit['checks'].append('unresolved_gaps_and_probe_budget_are_explicit')
        assert call(dict(request, directory='//example.invalid/Season'), failure=True)['state'] == 'failed'
        audit['checks'].append('network_paths_are_rejected')

        if args.anime_audit:
            previous = json.loads(args.anime_audit.read_text(encoding='utf-8'))
            real = Path(previous['episode'])
            before = real.stat()
            actual = call({'directory': str(real.parent), 'season': 2,
                           'episodes': {'start': 1, 'end': 1}, 'recursive': False})
            selected = [row for row in actual['files'] if Path(row['path']) == real]
            assert len(selected) == 1, actual['coverage']
            row = selected[0]
            assert row['arabic_subtitle'] == 'present' and row['embedded_probe'] == 'matroska_track_headers'
            after = real.stat()
            assert (before.st_size, before.st_mtime_ns) == (after.st_size, after.st_mtime_ns)
            audit['checks'].append('existing_anime_arabic_track_detected_without_modifying_media')
        assert baseline == {path: module.digest(path) for path in baseline}
        audit['fixtures_preserved'] = True
    finally:
        audit['mcp_exit'] = client.close()
        (root / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    assert audit['mcp_exit'] == 0
    print(json.dumps({'audit': str(root / 'audit.json'), 'checks': audit['checks'],
                      'milliseconds': [round(row['milliseconds'], 3) for row in audit['calls']]}))


if __name__ == '__main__':
    main()
