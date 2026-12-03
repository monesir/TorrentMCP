"""Read an existing cloud transfer and resolve only its explicitly chosen file.

No magnet addition, cloud selection, title search or local download occurs here.
Signed links are returned only on the private native-reader subprocess channel.
"""
import json
import re
import sys

from debrid_providers import SERVICES, ProviderError, https_link, provider, public_transfer, require
from download_execution import checked, read_transfer


def validate(request, resolve=False):
    allowed = {'service', 'transfer_id', 'file_id'} if resolve else {'service', 'transfer_id', 'info_hash_v1'}
    if not isinstance(request, dict) or set(request) - allowed or request.get('service') not in SERVICES:
        raise ValueError('Supply a supported service and an existing transfer identity')
    identifier, info_hash = request.get('transfer_id'), request.get('info_hash_v1')
    if (identifier is None) == (info_hash is None):
        raise ValueError('Supply exactly one transfer_id or info_hash_v1')
    if identifier is not None and (not isinstance(identifier, str) or not re.fullmatch(r'[A-Za-z0-9_-]{1,128}', identifier)):
        raise ValueError('Invalid existing transfer ID')
    if info_hash is not None and (not isinstance(info_hash, str) or not re.fullmatch(r'[a-fA-F0-9]{40}', info_hash)):
        raise ValueError('info_hash_v1 must be a hexadecimal v1 torrent identity')
    if info_hash is not None and request['service'] != 'torbox':
        raise ValueError('Hash lookup currently supports the existing TorBox library; other providers require transfer_id')
    if resolve and (not isinstance(request.get('file_id'), str) or not request['file_id'] or
                    len(request['file_id']) > 4096 or any(ord(c) < 32 for c in request['file_id'])):
        raise ValueError('Select the exact file_id returned by provider_files')


def transfer(request, manager):
    service = request['service']
    adapter = None if service == 'realdebrid' else provider(service, manager)
    identifier = request.get('transfer_id')
    if identifier is None:
        library = adapter.http.request('/torrents/mylist', params={'bypass_cache':'true'})
        require(isinstance(library, list), 'Provider library is unavailable')
        matches = [row for row in library if isinstance(row, dict) and
                   str(row.get('hash', '')).lower() == request['info_hash_v1'].lower()]
        if len(matches) != 1:
            return {'service':service, 'state':'needs_transfer_selection' if matches else 'not_in_library',
                    'info_hash_v1':request['info_hash_v1'].lower(),
                    'transfers':[{'transfer_id':str(row['id']), 'name':row.get('name')} for row in matches],
                    'cloud_download_started':False}, adapter
        identifier = str(matches[0]['id'])
        require(re.fullmatch(r'[A-Za-z0-9_-]{1,128}', identifier), 'Invalid provider transfer identity')
    if adapter is None:
        result = read_transfer(manager, identifier, service)
        require(str(result['_raw'].get('id')) == identifier, 'Provider transfer identity changed')
    else:
        result = adapter.status(identifier)
    return result, adapter


def catalog(request, manager):
    validate(request)
    result, _ = transfer(request, manager)
    public = public_transfer(result)
    for file in public.get('files', []):
        file['id'] = str(file['id'])
    return {**public, 'cloud_download_started':False, 'links_generated':False}


def resolve(request, manager):
    validate(request, resolve=True)
    result, adapter = transfer(request, manager)
    if result['state'] != 'provider_ready':
        return {**public_transfer(result), 'cloud_download_started':False}
    matches = [file for file in result.get('files', []) if str(file['id']) == request['file_id']]
    require(len(matches) == 1, 'Selected provider file was not uniquely found')
    selected = matches[0]
    if adapter is not None:
        links = adapter.links(result['transfer_id'], [selected])
        require(len(links) == 1, 'Provider returned incomplete selected file links')
        url = https_link(links[0]['url'])
    else:
        # RD links correspond to selected files in manifest order. Never select
        # an unavailable file as a side effect of a read-only inspection.
        selected_files = [file for file in result['files'] if file.get('selected')]
        links = result['_raw'].get('links') or []
        require(len(links) == len(selected_files), 'Provider selected link manifest is inconsistent')
        positions = [i for i,file in enumerate(selected_files) if str(file['id']) == request['file_id']]
        require(len(positions) == 1, 'File is not ready without changing cloud selection')
        value = checked(manager.api_request('unrestrict/link', data={'link':links[positions[0]]}, method='POST'))
        url = https_link(value.get('download'))
    torrent_hash = result.get('_info_hash_v1') if adapter is not None else result['_raw'].get('hash')
    identity = {'_info_hash_v1':torrent_hash.lower()} if isinstance(torrent_hash, str) and re.fullmatch(r'[a-fA-F0-9]{40}', torrent_hash) else {}
    return {'state':'ready', 'url':url, **identity, 'stream':{
        'service':request['service'], 'transfer_id':result['transfer_id'],
        'file_id':request['file_id'], 'filename':selected['path'],
        'size_bytes':selected.get('size_bytes'), 'evidence_source':'provider_manifest'},
        'cloud_download_started':False}


def main():
    try:
        raw = sys.stdin.buffer.read(16385)
        if len(raw) > 16384:
            raise ValueError('Provider file request exceeds its limit')
        request = json.loads(raw)
        if not isinstance(request, dict) or set(request) != {'schema_version', 'operation', 'provider_file'} or request['schema_version'] != 1 or request['operation'] != 'resolve_provider_file':
            raise ValueError('Invalid private provider file request')
        import debrid_manager
        result = resolve(request['provider_file'], debrid_manager)
    except Exception as error:
        result = {'state':'failed','error':{'code':type(error).__name__,
                  'message':str(error) if isinstance(error, (ValueError, ProviderError)) else 'Provider file resolution failed'}}
    print(json.dumps(result,ensure_ascii=False))


if __name__ == '__main__':
    main()
