"""Report content duplicates among caller-selected files; never delete or rank."""
import hashlib
from pathlib import Path
import re
import unicodedata
from subtitle_timing import cues


def validate(request):
    paths = request.get('paths')
    if not isinstance(paths, list) or not 1 <= len(paths) <= 32 or any(
            not isinstance(p, str) or not Path(p).is_file() for p in paths):
        raise ValueError('paths must contain 1..32 existing text subtitles')


def compare(paths):
    validate({'paths':paths})
    groups = {}
    records = []
    for path in paths:
        content = cues(path)
        lines = []
        for _, _, text in content:
            # Compare dialogue without serialization/styles; keep Arabic letters,
            # diacritics and punctuation so differing translations are not erased.
            text = re.sub(r'\{[^{}]*\}|<[^<>]*>', '', text).replace('\\N', '\n').replace('\\n', '\n')
            lines.append(re.sub(r'\s+', ' ', unicodedata.normalize('NFC', text)).strip())
        signature = hashlib.sha256('\n'.join(lines).encode('utf-8')).hexdigest()
        identifier = len(records)
        groups.setdefault(signature, []).append(identifier)
        records.append({'index':identifier, 'path':str(Path(path).resolve()), 'cue_count':len(content), 'dialogue_sha256':signature})
    return {'state':'completed', 'files':records, 'duplicate_groups':[indices for indices in groups.values() if len(indices)>1],
            'files_changed':False, 'basis':'Same ordered normalized cue dialogue, timing ignored; no fuzzy deletion',
            'timing_status':'unknown', 'selection_applied':False}
