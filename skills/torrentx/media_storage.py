"""Explicit disk planning and reservations, independent of release selection."""
import os
from pathlib import Path
import re
import shutil
import time
import uuid
from execution_lock import locked
from runtime_config import config_dir, read_json, write_json


def volume(path):
    path = Path(path).resolve()
    if os.name == 'nt':
        import ctypes
        buffer = ctypes.create_unicode_buffer(32768)
        if not ctypes.windll.kernel32.GetVolumePathNameW(str(path), buffer, len(buffer)):
            raise OSError('Cannot identify storage volume')
        return buffer.value.casefold()
    return str(path.stat().st_dev)


def fixed_directories():
    if os.name != 'nt':
        return [str(Path.home())]
    import ctypes
    return [f'{letter}:\\' for letter in 'ABCDEFGHIJKLMNOPQRSTUVWXYZ'
            if ctypes.windll.kernel32.GetDriveTypeW(f'{letter}:\\') == 3]


def validate(request):
    action = request.get('action', 'plan')
    if action not in ('plan', 'reserve', 'release'):
        raise ValueError('storage.action must be plan, reserve or release')
    if action == 'release':
        if set(request) - {'schema_version', 'operation', 'action', 'reservation_id'}:
            raise ValueError('release takes only reservation_id')
        if not re.fullmatch(r'[a-f0-9]{32}', str(request.get('reservation_id', ''))):
            raise ValueError('Invalid reservation_id')
        return
    if request.get('reservation_id') is not None:
        raise ValueError('reservation_id is only for release')
    for name in ('size_bytes', 'temporary_bytes'):
        value = request.get(name, 0)
        if type(value) is not int or value < 0 or value > 16 * 1024**4:
            raise ValueError(name + ' must be a byte count up to 16 TiB')
    if request.get('size_bytes', 0) == 0:
        raise ValueError('Supply the selected file size_bytes')
    folders = request.get('directories')
    if folders is not None and (not isinstance(folders, list) or not 1 <= len(folders) <= 32
            or any(not isinstance(p, str) or not Path(p).is_absolute() or not Path(p).is_dir() for p in folders)):
        raise ValueError('directories must contain existing absolute directories')
    relative = request.get('relative_directory', 'Movies')
    if not isinstance(relative, str) or not relative or Path(relative).is_absolute() or any(
            p in ('', '.', '..') or re.search(r'[<>:"|?*\x00-\x1f]', p) for p in relative.replace('\\', '/').split('/')):
        raise ValueError('relative_directory must remain under a candidate directory')


def execute(request):
    validate(request)
    ledger = config_dir() / 'torrentx-storage' / 'reservations.json'
    with locked(ledger.with_suffix('.lock')):
        records = read_json(ledger)
        action = request.get('action', 'plan')
        if action == 'release':
            identifier = request['reservation_id']
            existed = identifier in records
            records.pop(identifier, None)
            write_json(ledger, records)
            return {'state':'completed', 'released':existed, 'reservation_id':identifier}
        # Reservations require explicit release. Age/file existence cannot prove
        # completion; sparse allocation and crashed jobs must not free a claim.
        by_volume = {}
        for record in records.values():
            by_volume[record['volume']] = by_volume.get(record['volume'], 0) + record['reserved_bytes']
        needed = request['size_bytes'] + request.get('temporary_bytes', 0)
        candidates = []
        for folder in request.get('directories') or fixed_directories():
            parent = Path(folder).resolve()
            try:
                identity = volume(parent)
                free = shutil.disk_usage(parent).free
            except OSError:
                continue
            available = max(0, free - by_volume.get(identity, 0))
            directory = parent / request.get('relative_directory', 'Movies')
            if not directory.resolve().is_relative_to(parent):
                raise ValueError('Output directory escapes its storage candidate')
            candidates.append({'directory':str(directory), 'volume':identity, 'free_bytes':free,
                               'available_bytes':available, 'required_bytes':needed, 'fits':available >= needed})
        candidates.sort(key=lambda c:c['available_bytes'], reverse=True)
        chosen = next((c for c in candidates if c['fits']), None)
        if chosen is None:
            return {'state':'insufficient_space', 'candidates':candidates, 'required_bytes':needed, 'reserved':False}
        result = {'state':'completed', **chosen, 'reserved':False, 'candidates':candidates,
                  'reservation_policy':'Explicit release; no automatic expiry or completion inference'}
        if action == 'reserve':
            Path(chosen['directory']).mkdir(parents=True, exist_ok=True)
            identifier = uuid.uuid4().hex
            records[identifier] = {**chosen, 'reserved_bytes':needed, 'created_at':time.time()}
            write_json(ledger, records)
            result.update(reserved=True, reservation_id=identifier)
        return result
