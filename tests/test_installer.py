"""Windows installer entry points, integrity and concurrent portable staging."""
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]


@unittest.skipUnless(os.name == 'nt' and shutil.which('node'), 'Windows and Node.js required')
class InstallerTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.node = shutil.which('node')

    def fake_launcher(self):
        destination = self.root/'npm/bin/torrentx.js'
        destination.parent.mkdir(parents=True)
        destination.write_text('console.log(JSON.stringify(process.argv.slice(2))); process.exit(Number(process.env.FIXTURE_EXIT || 0));')

    def test_root_entry_forwards_setup_arguments_and_exit_code(self):
        self.fake_launcher()
        entry = self.root/'bin/setup.js'
        entry.parent.mkdir()
        shutil.copy2(ROOT/'bin/setup.js', entry)
        for arguments, expected in [(['--yes'], ['setup','--yes']), (['setup','--yes'], ['setup','--yes'])]:
            result = subprocess.run([self.node,str(entry),*arguments],capture_output=True,text=True,
                                    env=dict(os.environ,FIXTURE_EXIT='23'),timeout=10)
            self.assertEqual(result.returncode,23)
            self.assertEqual(json.loads(result.stdout),expected)

    def test_powershell_propagates_failure_without_false_success(self):
        self.fake_launcher()
        script = self.root/'install.ps1'
        shutil.copy2(ROOT/'install.ps1',script)
        for code in [0,23]:
            result = subprocess.run(['powershell','-NoProfile','-File',str(script),'-Yes'],
                capture_output=True,text=True,env=dict(os.environ,FIXTURE_EXIT=str(code)),timeout=15)
            self.assertEqual(json.loads(result.stdout),['setup','--yes'])
            self.assertEqual(result.returncode==0,code==0)
            if code:
                self.assertIn('exit code 23',result.stderr)

    def test_incomplete_bundle_is_rejected_before_registration(self):
        result = subprocess.run(['powershell','-NoProfile','-File',str(ROOT/'install.ps1'),
            '-BundlePath',str(self.root),'-Yes'],capture_output=True,text=True,timeout=10)
        self.assertNotEqual(result.returncode,0)
        self.assertIn('Incomplete portable bundle',result.stderr)

    def release_fixture(self, wrong_digest=False, concurrent=False):
        launcher = self.root/'package/bin/torrentx.js'
        launcher.parent.mkdir(parents=True)
        shutil.copy2(ROOT/'npm/bin/torrentx.js',launcher)
        data = io.BytesIO()
        with zipfile.ZipFile(data,'w') as archive:
            # A native system program prints help and exits; no agent setup or
            # user configuration is touched by the installed fixture.
            archive.write(Path(os.environ['SystemRoot'])/'System32/whoami.exe','fixture/torrentx.exe')
        body = data.getvalue()
        two_requests = threading.Event()
        lock = threading.Lock()
        calls = []
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*args): pass
            def do_GET(self):
                with lock:
                    calls.append(self.path)
                    if len(calls)>=2:two_requests.set()
                if concurrent and not two_requests.wait(10):
                    self.send_error(500)
                    return
                self.send_response(200)
                self.send_header('Content-Length',str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        server = ThreadingHTTPServer(('127.0.0.1',0),Handler)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        release = dict(version='fixture-v1',folder='fixture',size=len(body),
                       sha256='0'*64 if wrong_digest else hashlib.sha256(body).hexdigest(),
                       url=f'http://127.0.0.1:{server.server_port}/fixture.zip')
        (launcher.parent.parent/'release.json').write_text(json.dumps(release))
        environment = dict(os.environ,TORRENTX_HOME=str(self.root/'installed'))
        return launcher,environment,calls

    def test_wrong_digest_leaves_no_executable_or_staging(self):
        launcher,environment,calls=self.release_fixture(wrong_digest=True)
        result=subprocess.run([self.node,str(launcher),'/?'],env=environment,capture_output=True,text=True,timeout=15)
        self.assertNotEqual(result.returncode,0)
        self.assertIn('expected',result.stderr)
        self.assertEqual(len(calls),1)
        self.assertEqual(list((self.root/'installed/versions').iterdir()),[])

    def test_simultaneous_installers_keep_each_others_active_staging(self):
        launcher,environment,calls=self.release_fixture(concurrent=True)
        processes=[]
        try:
            processes.append(subprocess.Popen([self.node,str(launcher),'/?'],env=environment,
                stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True))
            # Let the first installer reach its live download before starting
            # the second; simultaneous startup can miss the original race.
            deadline=time.monotonic()+5
            while not calls and time.monotonic()<deadline:
                time.sleep(.01)
            self.assertEqual(len(calls),1)
            processes.append(subprocess.Popen([self.node,str(launcher),'/?'],env=environment,
                stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True))
            outputs=[process.communicate(timeout=20) for process in processes]
        finally:
            for process in processes:
                if process.poll() is None:process.kill();process.wait()
        self.assertEqual(len(calls),2)
        self.assertTrue(all(process.returncode==0 for process in processes),outputs)
        self.assertTrue(all('installed in ' in stderr for _,stderr in outputs))
        installed=self.root/'installed/versions'
        self.assertEqual([p.name for p in installed.iterdir()],['fixture-v1'])
        self.assertTrue((installed/'fixture-v1/torrentx.exe').is_file())


if __name__=='__main__':
    unittest.main()
