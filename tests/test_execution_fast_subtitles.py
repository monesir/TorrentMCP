"""Local timing operations remain usable without optional network dependencies."""
from pathlib import Path
import json
import subprocess
import sys
import tempfile
import unittest

SKILL = Path(__file__).resolve().parents[1] / 'skills/torrentx'
sys.path.insert(0, str(SKILL))
import subtitle_timing


class LocalTimingTests(unittest.TestCase):
    def test_shift_and_verified_fps_preserve_cues_without_loading_provider_stack(self):
        bootstrap = '''
import builtins,json,os,sys
original_import=builtins.__import__
def local_only(name,*args,**kwargs):
    if name in ('requests','urllib.request','subtitle_manager'):
        raise AssertionError('Local timing must not load network provider code: '+name)
    return original_import(name,*args,**kwargs)
builtins.__import__=local_only
sys.path.insert(0,sys.argv[1])
os.environ['TORRENTX_CONFIG_DIR']=sys.argv[2]
from execution import execute
print(json.dumps(execute(json.loads(sys.argv[3]))))
'''
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def stamp(value):
                ms=round(value*1000);h,ms=divmod(ms,3600000);m,ms=divmod(ms,60000);s,ms=divmod(ms,1000)
                return f'{h:02}:{m:02}:{s:02},{ms:03}'
            rows=[(10+i*8.13+(i*i%11)*.037, 12+i*8.13+(i*i%11)*.037, f'حوار {i}') for i in range(48)]
            def write(path,scale,offset):
                path.write_text('\n\n'.join(f'{i+1}\n{stamp(a*scale+offset)} --> {stamp(b*scale+offset)}\n{text}'
                    for i,(a,b,text) in enumerate(rows))+'\n',encoding='utf-8')
            reference=root/'reference.srt';write(reference,1,0)
            for operation,scale in [('subtitle_shift',1),('subtitle_sync',24/25)]:
                with self.subTest(operation=operation):
                    source=root/(operation+'.srt');output=root/(operation+'-new.srt');write(source,scale,7.3)
                    before=source.read_bytes()
                    request={'schema_version':1,'operation':operation,'subtitle_path':str(source),'output_path':str(output)}
                    request.update({'offset_seconds':-7.3} if operation=='subtitle_shift' else {'reference_subtitle_path':str(reference)})
                    process=subprocess.run([sys.executable,'-c',bootstrap,str(SKILL),str(root/'profile'),json.dumps(request)],
                        capture_output=True,text=True,encoding='utf-8',timeout=20)
                    self.assertEqual(process.returncode,0,process.stderr)
                    result=json.loads(process.stdout)
                    self.assertEqual(result['state'],'completed',result)
                    self.assertEqual(source.read_bytes(),before)
                    actual=subtitle_timing.cues(output);expected=subtitle_timing.cues(reference)
                    self.assertEqual([c[2] for c in actual],[c[2] for c in expected])
                    self.assertLessEqual(max(abs(a[i]-b[i]) for a,b in zip(actual,expected) for i in (0,1)),.002)


if __name__=='__main__':
    unittest.main()
