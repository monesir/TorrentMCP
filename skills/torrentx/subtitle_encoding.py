"""Diagnose and explicitly undo a reversible UTF-8/Windows-1252 mix-up on a copy."""
import hashlib
from pathlib import Path
import tempfile
from subtitle_timing import cues, read_text

UNDEFINED_CP1252 = {0x81, 0x8d, 0x8f, 0x90, 0x9d}
MARKERS = "ÃÂØÙÐÑâ"


def recover(text):
    if not any(marker in text for marker in MARKERS):
        raise ValueError("No reversible UTF-8 mojibake found")
    # Some upstream decoders retain CP1252's five undefined bytes as controls.
    # Map those controls back exactly; never replace or discard a character.
    original_bytes = bytearray()
    try:
        for character in text:
            if ord(character) in UNDEFINED_CP1252:
                original_bytes.append(ord(character))
            else:
                original_bytes.extend(character.encode("cp1252", errors="strict"))
        recovered = bytes(original_bytes).decode("utf-8", errors="strict")
    except UnicodeError as error:
        raise ValueError("No lossless UTF-8/Windows-1252 repair is available") from error
    if recovered == text or sum(recovered.count(c) for c in MARKERS) >= sum(text.count(c) for c in MARKERS):
        raise ValueError("Encoding repair is ambiguous; original preserved")
    return recovered


def diagnose(content):
    try:
        encoding = "utf-16" if content.startswith((b"\xff\xfe", b"\xfe\xff")) else "utf-8-sig"
        recover(content.decode(encoding, errors="strict"))
    except (UnicodeError, ValueError):
        return {"encoding_status":"not_verified"}
    return {"encoding_status":"suspected_mojibake", "encoding_repair_available":True,
            "encoding_warning":"Upstream text appears misdecoded; original bytes preserved. Use subtitle_repair_encoding explicitly to create a corrected copy."}


def validate(subtitle_path, output_path=None):
    if not isinstance(subtitle_path, str) or not Path(subtitle_path).is_file():
        raise ValueError("subtitle_path must name an existing local subtitle")
    source = Path(subtitle_path)
    if source.suffix.lower() not in (".srt", ".ass", ".ssa", ".vtt"):
        raise ValueError("Choose a supported text subtitle")
    if output_path is not None and (not isinstance(output_path, str) or not output_path.strip()):
        raise ValueError("Invalid output_path")
    output = Path(output_path) if output_path else source.with_name(source.stem + ".encoding-fixed" + source.suffix)
    if output.exists() or not output.parent.is_dir() or output.suffix.lower() != source.suffix.lower():
        raise ValueError("Choose a new output file with the original subtitle extension")
    return output


def repair(subtitle_path, output_path=None):
    output = validate(subtitle_path, output_path)
    text, encoding, prefix = read_text(subtitle_path)
    recovered = recover(text)
    before = cues(subtitle_path)
    corrected = prefix + recovered.encode(encoding, errors="strict")
    with tempfile.TemporaryDirectory(prefix="torrentx-encoding-", dir=output.parent) as temporary:
        check = Path(temporary) / ("checked" + output.suffix)
        check.write_bytes(corrected)
        after = cues(check)
        if [cue[:2] for cue in before] != [cue[:2] for cue in after]:
            raise ValueError("Encoding repair changed cue times or count; original preserved")
    with output.open("xb") as target:
        target.write(corrected)
    return {"state":"completed", "success":True, "output_file":str(output),
            "original_preserved":True, "cue_count":len(before), "timing_changed":False,
            "timing_status":"unknown", "encoding_status":"repaired_reversible_utf8_mojibake",
            "output_sha256":hashlib.sha256(corrected).hexdigest()}
