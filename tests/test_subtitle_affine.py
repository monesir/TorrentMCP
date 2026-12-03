"""A uniform FPS shortcut must verify every boundary before avoiding engines."""
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'skills/torrentx'))
import subtitle_affine
import subtitle_timing


class AffineTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.rows = []
        for i in range(48):
            start = 10 + i*8.13 + (i*i % 11)*0.037
            self.rows.append((start, start + 1.23 + (i % 3)*0.17, f'Line {i}'))

    def shifted(self, rows=None):
        return [(a*24/25+7.3, b*24/25+7.3, text) for a, b, text in (rows or self.rows)]

    def write(self, name, rows, utf16=False):
        def stamp(value):
            ticks = round(value*1000)
            h, ticks = divmod(ticks, 3600000)
            m, ticks = divmod(ticks, 60000)
            s, ms = divmod(ticks, 1000)
            return f'{h:02}:{m:02}:{s:02},{ms:03}'
        text = '\r\n\r\n'.join(f'{i}\r\n{stamp(a)} --> {stamp(b)}\r\n{text}'
                                for i, (a, b, text) in enumerate(rows, 1)) + '\r\n'
        path = self.root/name
        path.write_bytes(text.encode('utf-16' if utf16 else 'utf-8'))
        return path

    def test_all_boundaries_fit_and_roundtrip_preserves_utf16_and_text(self):
        source = self.write('candidate.srt', self.shifted(), utf16=True)
        reference = self.write('reference.srt', self.rows)
        original = source.read_bytes()
        output = self.root/'new.srt'
        with patch.object(subtitle_timing, 'command', side_effect=AssertionError('must avoid engine discovery')):
            result = subtitle_timing.synchronize(None, str(source), str(output), reference_subtitle_path=str(reference))
        self.assertTrue(result['success'])
        self.assertEqual(result['tool'], 'torrentx_verified_affine')
        self.assertTrue(result['verification']['every_parsed_boundary_checked'])
        self.assertFalse(result['whole_track_verified'])
        self.assertEqual(source.read_bytes(), original)
        self.assertTrue(output.read_bytes().startswith(b'\xff\xfe'))
        scrub = lambda p: re.sub(r'(?m)^\d+:\d+:\d+,\d+ --> \d+:\d+:\d+,\d+', '<TIMES>', p.read_bytes().decode('utf-16'))
        self.assertEqual(scrub(source), scrub(output))
        actual, expected = subtitle_timing.cues(output), subtitle_timing.cues(reference)
        self.assertLessEqual(max(abs(a[i]-b[i]) for a, b in zip(actual, expected) for i in (0, 1)), .0011)

    def test_each_common_fps_ratio_and_both_directions(self):
        for scale in subtitle_affine.FPS_SCALES:
            with self.subTest(scale=scale):
                source = [(a/scale+7.3, b/scale+7.3, text) for a, b, text in self.rows]
                result = subtitle_affine.fit_uniform_fps(self.rows, source)
                self.assertIsNotNone(result)
                self.assertLessEqual(result['max_boundary_residual_ms'], .0001)

    def test_single_bad_end_piecewise_count_and_order_cannot_pass(self):
        good = self.shifted()
        bad_end = list(good)
        a, b, text = bad_end[27]
        bad_end[27] = (a, b+.1, text)
        step = [(a+(9 if i>23 else 0), b+(9 if i>23 else 0), text)
                for i, (a, b, text) in enumerate(good)]
        for rows in (bad_end, step, good[:-1], list(reversed(good)), good[:12],
                     [(a*.993, b*.993, text) for a, b, text in good]):
            with self.subTest(rows=rows[:1]):
                self.assertIsNone(subtitle_affine.fit_uniform_fps(self.rows, rows))

    def test_piecewise_keeps_default_lapse_route_and_explicit_engine_is_respected(self):
        source_rows = self.shifted()
        reference = self.write('reference.srt', self.rows)
        for case in ('piecewise', 'explicit_lapse'):
            with self.subTest(case=case):
                rows = [(a+(9 if case=='piecewise' and i>23 else 0),
                         b+(9 if case=='piecewise' and i>23 else 0), text)
                        for i, (a, b, text) in enumerate(source_rows)]
                source = self.write(case+'.srt', rows)
                def engine(video, subtitle, output, **kwargs):
                    Path(output).write_bytes(subtitle_timing.retimed_bytes(subtitle, subtitle_timing.cues(reference)))
                    return {'success':True, 'state':'completed', 'tool':'lapse'}
                with patch.object(subtitle_timing, 'command', return_value=('lapse', ['configured'])), \
                     patch.object(subtitle_timing, '_synchronize_once', side_effect=engine) as external:
                    result = subtitle_timing.synchronize(None, str(source), str(self.root/(case+'-out.srt')),
                        reference_subtitle_path=str(reference), tool='lapse' if case=='explicit_lapse' else 'auto')
                self.assertEqual(result['tool'], 'lapse')
                external.assert_called_once()

    def test_periodic_reference_never_bypasses_engine(self):
        rows = [(i*10+10, i*10+12, str(i)) for i in range(48)]
        source = self.write('periodic.srt', self.shifted(rows))
        reference = self.write('periodic-ref.srt', rows)
        with patch.object(subtitle_timing, 'command', return_value=(None, None)):
            result = subtitle_timing.synchronize(None, str(source), str(self.root/'periodic-out.srt'),
                                                 reference_subtitle_path=str(reference))
        self.assertEqual(result['state'], 'needs_dependency')
        self.assertFalse((self.root/'periodic-out.srt').exists())

    def test_existing_outputs_remain_untouched(self):
        source = self.write('candidate.srt', self.shifted())
        reference = self.write('reference.srt', self.rows)
        output = self.root/'exists.srt'
        output.write_bytes(b'preserve')
        with self.assertRaises(ValueError):
            subtitle_timing.synchronize(None, str(source), str(output), reference_subtitle_path=str(reference))
        self.assertEqual(output.read_bytes(), b'preserve')


if __name__ == '__main__':
    unittest.main()
