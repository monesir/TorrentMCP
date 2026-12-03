"""Shared per-user paths. Reading configuration never creates or changes it."""
import json
import os
import re
from tempfile import NamedTemporaryFile
from pathlib import Path


def config_dir():
    return Path(os.environ.get("TORRENTX_CONFIG_DIR", str(Path.home() / ".gemini" / "config")))


def read_json(path, default=None):
    try:
        return json.loads(Path(path).read_text(encoding="utf-8-sig"))
    except FileNotFoundError:
        return {} if default is None else default


def write_json(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = None
    try:
        with NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent,
                                prefix=path.name + ".", suffix=".tmp", delete=False) as stream:
            temporary = Path(stream.name)
            json.dump(value, stream, ensure_ascii=False, indent=2)
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def safe_filename(value):
    """One Windows filename, never a relative/absolute path or command."""
    name = re.sub(r'[\x00-\x1f\\/:*?"<>|]', "_", str(value)).strip(" .")[:180]
    if not name or re.fullmatch(r"(?i)(con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\..*)?", name):
        name = "media_" + name
    return name
