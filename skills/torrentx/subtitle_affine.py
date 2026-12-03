"""Conservative uniform-FPS correction against all parsed reference boundaries.

Only equal, chronological cue sequences that agree within 2 ms at EVERY start
and end qualify. Different cuts, durations, cue counts or piecewise offsets keep
the existing external-engine path. This checks timing, never translation text
or completeness of the supplied reference file.
"""
import math
import statistics


FPS_SCALES = (
    24 / 25, 25 / 24,
    (24000 / 1001) / 25, 25 / (24000 / 1001),
    1000 / 1001, 1001 / 1000,
)
MAX_RESIDUAL_SECONDS = 0.002


def fit_uniform_fps(reference, candidate):
    """Return a scale/offset and retimed cues, or None without changing anything."""
    if len(reference) != len(candidate) or not 24 <= len(reference) <= 10000:
        return None
    for rows in (reference, candidate):
        if any(not math.isfinite(a) or not math.isfinite(b) or a < 0 or b <= a
               for a, b, _ in rows):
            return None
        if any(b[0] < a[0] for a, b in zip(rows, rows[1:])):
            return None
    source = [time for cue in candidate for time in cue[:2]]
    target = [time for cue in reference for time in cue[:2]]
    if candidate[-1][1] - candidate[0][0] < 120 or reference[-1][1] - reference[0][0] < 120:
        return None
    x_mean, y_mean = statistics.fmean(source), statistics.fmean(target)
    variance = sum((x - x_mean) ** 2 for x in source)
    if not variance:
        return None
    slope = sum((x-x_mean)*(y-y_mean) for x, y in zip(source, target)) / variance
    scale = min(FPS_SCALES, key=lambda rate: abs(rate-slope))
    if abs(scale-slope) > 0.000002:
        return None
    offset = statistics.median(y-scale*x for x, y in zip(source, target))
    if not math.isfinite(offset) or abs(offset) > 120:
        return None
    residual = max(abs(scale*x+offset-y) for x, y in zip(source, target))
    if residual > MAX_RESIDUAL_SECONDS:
        return None
    adjusted = [(scale*a+offset, scale*b+offset, text) for a, b, text in candidate]
    if any(a < 0 or b <= a for a, b, _ in adjusted):
        return None
    return {'scale': scale, 'offset_seconds': offset, 'cue_pairs': len(candidate),
            'max_boundary_residual_ms': round(residual*1000, 4), 'adjusted': adjusted}
