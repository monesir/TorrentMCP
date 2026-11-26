"""Check portable TorBox account discovery, using an existing profile read-only."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bundle', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--profile', type=Path, required=True)
    args = parser.parse_args()
    root = args.output.resolve()
    bundle = args.bundle.resolve()
    profile = args.profile.resolve()
    root.mkdir(parents=True, exist_ok=False)
    loader = importlib.util.spec_from_file_location(
        'mcp_test_client', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    module = importlib.util.module_from_spec(loader)
    loader.loader.exec_module(module)
    config = profile / 'debrid.json'
    old_hash = module.digest(config)
    audit = {'sha256': module.digest(bundle / 'torrentx.exe'), 'checks': [], 'calls': [], 'exit_codes': []}

    def start(directory, name):
        client_root = root / name
        client_root.mkdir()
        client = module.Mcp(bundle, client_root, dict(os.environ, TORRENTX_CONFIG_DIR=str(directory)))
        client.request('initialize', {'protocolVersion':'2025-06-18','capabilities':{},
                                      'clientInfo':{'name':'provider-library-verifier','version':'1'}})
        tools = {tool['name']: tool for tool in client.request('tools/list', {})['tools']}
        assert len(tools) == 39 and tools['provider_library']['annotations']['readOnlyHint']
        return client

    def call(client, tool, arguments, failed=False):
        start = time.perf_counter()
        raw = client.request('tools/call', {'name':tool,'arguments':arguments})
        result = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        # Save verification summaries without account titles, IDs or URLs.
        audit['calls'].append({'tool':tool,'milliseconds':round((time.perf_counter() - start) * 1000, 2),
                               'state':result.get('state'),'error':result.get('error'),
                               'rows':len(result.get('transfers', []))})
        assert raw.get('isError', False) == failed, audit['calls'][-1]
        assert result.get('cloud_download_started') is False
        assert result.get('links_generated') is False
        return result

    try:
        empty = start(root / 'unconfigured-profile', 'missing-key')
        try:
            failed = call(empty, 'provider_library', {'service':'torbox'}, failed=True)
            assert failed['error'] == 'torbox_not_configured'
            assert call(empty, 'provider_library', {'service':'torbox','info_hash_v1':'bad'}, failed=True)['error'] == 'invalid_library_filters'
        finally:
            audit['exit_codes'].append(empty.close())
        audit['checks'].append('missing_credentials_and_invalid_filters_are_explicit')

        live = start(profile, 'live-read-only')
        try:
            first = call(live, 'provider_library', {'service':'torbox','limit':1,'max_pages':1})
            assert first['state'] == 'completed' and len(first['transfers']) == 1
            assert first['next_offset'] == 1 and first['rows_scanned'] == 1
            second = call(live, 'provider_library', {'service':'torbox','limit':1,'offset':first['next_offset'],'max_pages':1})
            assert second['transfers'][0]['transfer_id'] != first['transfers'][0]['transfer_id']
            recent = call(live, 'provider_library', {'service':'torbox','ready_only':True})
            assert all(row['readiness'] == 'ready' for row in recent['transfers'])
            row = next(row for row in recent['transfers'] if row['info_hash_v1'] and row['title'])
            transfers = call(live, 'provider_library', {'service':'torbox','query':row['title'][:80].upper(),
                'info_hash_v1':row['info_hash_v1'].upper(),'ready_only':True})['transfers']
            assert any(found['transfer_id'] == row['transfer_id'] for found in transfers)
            assert all(set(found) == {'service','transfer_id','title','info_hash_v1',
                'size_bytes','readiness','file_count','evidence_source'} for found in transfers)
            audit['checks'].append('live_account_pagination_and_combined_filters')

            manifest = call(live, 'provider_files', {'service':'torbox','transfer_id':row['transfer_id']})
            assert manifest['state'] == 'provider_ready' and manifest['transfer_id'] == row['transfer_id']
            assert manifest['files'] and all('url' not in file and '_link' not in file for file in manifest['files'])
            audit['checks'].append('exact_transfer_handoff_to_existing_file_listing')
        finally:
            audit['exit_codes'].append(live.close())
        assert module.digest(config) == old_hash
        audit['profile_preserved'] = True
    finally:
        (root / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    assert audit['exit_codes'] == [0, 0]
    print(json.dumps({'checks':audit['checks'],'milliseconds':[row['milliseconds'] for row in audit['calls']]}))


if __name__ == '__main__':
    main()
