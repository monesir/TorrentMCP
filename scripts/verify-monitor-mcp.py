"""Verify read-only episode follow-ups with isolated receipts and a live TVmaze check."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bundle', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--expected-tools', type=int, default=39)
    args = parser.parse_args()
    root = args.output.resolve()
    bundle = args.bundle.resolve()
    root.mkdir(parents=True, exist_ok=False)
    spec = importlib.util.spec_from_file_location(
        'mcp_test_client', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    profile = root / 'profile'
    env = dict(os.environ, TORRENTX_CONFIG_DIR=str(profile))

    # Register through the existing CLI helper to exercise its actual file format.
    monitor = bundle / 'skills/torrentx/series_monitor.py'
    for title, season, completed, source in [('Shogun', 1, 7, 'public'), ('Tracked anime', 2, 0, 'private')]:
        subprocess.run([sys.executable, '-X', 'utf8', str(monitor), 'add', title, str(season),
                        str(completed), source], env=env, capture_output=True, check=True, timeout=10)
    path = profile / 'tracked_series.json'
    records = json.loads(path.read_text(encoding='utf-8'))
    selected, private = records['tracked_shows']
    private['active'] = False
    private['tracker_name'] = 'Private tracker'
    private['passkey'] = 'fixture-secret-never-emit'
    records['private_trackers'] = [{'name':'Private tracker','passkey':'fixture-secret-never-emit',
                                   'rss_url':'https://example.invalid/rss?passkey=fixture-secret-never-emit'}]
    download, completed_watch, failed_watch = 'a' * 32, 'b' * 32, 'c' * 32
    selected['episodes_per_drop'] = 3
    selected['pending_downloads'] = [
        {'episode':8, 'download_job_id':download, 'watch_job_id':completed_watch},
        {'episode':10, 'download_job_id':download, 'watch_job_id':failed_watch},
    ]
    path.write_text(json.dumps(records, ensure_ascii=False), encoding='utf-8-sig')
    jobs = profile / 'torrentx-execution'
    jobs.mkdir()
    for job_id, state, confirmed in [(completed_watch, 'completed', True), (failed_watch, 'failed', False)]:
        (jobs / (job_id + '.json')).write_text(json.dumps({'operation':'download_watch','result': {
            'state':state, 'download_job_id':download, 'completion_confirmed':confirmed,
            'path':'fixture-secret-never-emit'}}), encoding='utf-8')

    def snapshot():
        return {str(item): module.digest(item) for item in profile.rglob('*') if item.is_file()}

    original = snapshot()
    audit = {'sha256': module.digest(bundle / 'torrentx.exe'), 'calls': [], 'checks': []}
    client = module.Mcp(bundle, root, env)

    def call(tool, arguments, failed=False):
        start = time.perf_counter()
        raw = client.request('tools/call', {'name':tool, 'arguments':arguments})
        result = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        assert 'fixture-secret-never-emit' not in json.dumps(raw)
        assert raw.get('isError', False) == failed, result
        audit['calls'].append({'tool':tool, 'args':arguments, 'result':result,
                               'milliseconds':round((time.perf_counter() - start) * 1000, 2)})
        return result

    try:
        client.request('initialize', {'protocolVersion':'2025-06-18','capabilities':{},
                                      'clientInfo':{'name':'monitor-mcp-verifier','version':'1'}})
        names = {item['name'] for item in client.request('tools/list', {})['tools']}
        assert len(names) == args.expected_tools and {'monitor_list','monitor_check','media_identity'} <= names
        first = call('monitor_list', {'limit':1})
        assert first['total_shows'] == 2 and first['next_offset'] == 1
        assert first['shows'][0]['last_downloaded_episode'] == 7
        paused = call('monitor_list', {'offset':1})['shows'][0]
        assert paused['active'] is False and paused['source_policy']['use_debrid'] is False
        audit['checks'].append('existing_monitor_records_paginated_and_secrets_omitted')

        followup = call('monitor_check', {})
        assert followup['airing']['state'] == 'not_checked'
        assert followup['selection_owner'] == 'agent'
        assert followup['release_search_performed'] is followup['download_submitted'] is followup['progress_saved'] is False
        assert followup['total_shows'] == 1
        show = followup['shows'][0]
        assert show['last_downloaded_episode'] == 7 and show['observed_through_episode'] == 8
        assert show['episodes_to_check'] == [9, 11] and show['review_episodes'] == [10]
        audit['checks'].append('completion_receipts_advance_the_snapshot_and_block_repeat_submissions')

        live = call('monitor_check', {'title':'Shogun','season':1,'tvmaze_id':37336})
        assert live['state'] == 'completed' and live['airing']['source'] == 'tvmaze', live
        assert live['airing']['episodes'] == [{'episode':9,'state':'listed_air_time_passed'},
                                              {'episode':11,'state':'not_listed'}]
        assert not live['release_search_performed']
        assert call('monitor_check', {'tvmaze_id':37336}, failed=True)['error'] == 'invalid_monitor_query'
        audit['checks'].append('exact_tvmaze_season_checks_airing_separately_from_release_availability')
        assert snapshot() == original
        audit['tracking_and_receipts_preserved'] = True
    finally:
        audit['mcp_exit'] = client.close()
        (root / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    assert audit['mcp_exit'] == 0
    print(json.dumps({'checks':audit['checks'],'milliseconds':[row['milliseconds'] for row in audit['calls']]}))


if __name__ == '__main__':
    main()
