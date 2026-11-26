"""Verify the Kitsu and TVmaze MCP adapter against the live public catalogs."""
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
    parser.add_argument('--expected-tools', type=int, default=39)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    loader = importlib.util.spec_from_file_location(
        'mcp_test_client', Path(__file__).with_name('benchmark-subtitle-paths.py'))
    module = importlib.util.module_from_spec(loader)
    loader.loader.exec_module(module)
    profile = dict(os.environ, TORRENTX_CONFIG_DIR=str(args.output.resolve() / 'profile'))
    client = module.Mcp(args.bundle.resolve(), args.output.resolve(), profile)
    audit = {'sha256': module.digest(args.bundle / 'torrentx.exe'), 'calls': [], 'checks': []}

    def call(arguments, failed=False):
        start = time.perf_counter()
        raw = client.request('tools/call', {'name': 'media_identity', 'arguments': arguments})
        value = raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        audit['calls'].append({'arguments': arguments, 'milliseconds': round((time.perf_counter() - start) * 1000, 2), 'result': value})
        assert raw.get('isError', False) == failed, value
        return value

    try:
        client.request('initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                                      'clientInfo': {'name': 'media-identity-verifier', 'version': '1'}})
        names = {tool['name'] for tool in client.request('tools/list', {})['tools']}
        assert len(names) == args.expected_tools and {'media_identity', 'audit_season', 'compare_subtitle_text'} <= names
        anime = call({'action': 'search', 'kind': 'anime', 'query': 'Mushoku Tensei', 'limit': 12})
        assert anime['state'] == 'completed' and anime['selection_owner'] == 'agent'
        identities = {value['id']: value for value in anime['candidates']}
        assert {42323, 43907, 45950} <= set(identities), identities
        assert all(value['episode_count_scope'] == 'kitsu_entry' for value in identities.values())
        assert 'season' not in identities[45950] and 'imdb' not in identities[45950]['ids']
        selected = call({'action': 'details', 'provider': 'kitsu', 'id': 45950})
        assert selected['identity']['ids']['kitsu'] == 45950
        assert selected['identity']['year'] == 2023 and selected['identity']['episode_count'] == 12
        audit['checks'].append('live_kitsu_distinct_parts_and_exact_entry')

        shows = call({'action': 'search', 'kind': 'tv', 'query': 'Shogun'})
        by_imdb = {value['ids']['imdb']: value for value in shows['candidates']}
        older, newer = by_imdb['tt0080274'], by_imdb['tt2788316']
        assert older['year'] == 1980 and newer['year'] == 2024 and older['id'] != newer['id']
        selected = call({'action': 'details', 'provider': 'tvmaze', 'id': newer['id'], 'season': 1})
        assert selected['state'] == 'completed', selected
        identity = selected['identity']
        assert identity['ids']['imdb'] == 'tt2788316' and identity['id'] == newer['id']
        assert identity['requested_season']['number'] == 1
        listing = identity['requested_season']['listing']
        assert [ep['number'] for ep in listing['episodes'] if ep['type'] == 'regular'] == list(range(1, 11)), listing
        assert isinstance(identity['aliases'], list)
        audit['checks'].append('live_tvmaze_remakes_and_selected_season_episode_order')
        invalid = call({'action': 'details', 'provider': 'kitsu', 'id': 45950, 'season': 2}, failed=True)
        assert invalid['error'] == 'kitsu_requires_exact_anime_entry'
        audit['checks'].append('rejects_inferred_kitsu_season')
    finally:
        audit['mcp_exit'] = client.close()
        (args.output / 'audit.json').write_text(json.dumps(audit, ensure_ascii=False, indent=2), encoding='utf-8')
    assert audit['mcp_exit'] == 0
    print(json.dumps({'checks': audit['checks'], 'milliseconds': [row['milliseconds'] for row in audit['calls']]}))


if __name__ == '__main__':
    main()
