"""Downloader acknowledgement must represent successful process creation."""
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'skills/torrentx'))
import debrid_manager


class Aria2LaunchTests(unittest.TestCase):
    def launch(self, response, fallback_error=None):
        with patch.object(debrid_manager,'load_config',return_value={}), \
             patch('shutil.which',return_value=r'C:\Tools\aria2c.exe'), \
             patch.object(debrid_manager.sys,'platform','win32'), \
             patch.object(subprocess,'run',return_value=response) as run, \
             patch.object(subprocess,'Popen',side_effect=fallback_error,return_value=Mock(pid=456)) as popen:
            result=debrid_manager.send_to_downloader('https://example.invalid/secret','aria2','C:\\A Folder\\','chosen.mp4')
            return result, run, popen

    def test_wmi_requires_success_and_nonzero_pid(self):
        result,run,popen=self.launch(Mock(returncode=0,stdout=json.dumps({'ReturnValue':0,'ProcessId':123})))
        self.assertTrue(result['success'])
        self.assertEqual(result['process_id'],123)
        self.assertEqual(result['launch_method'],'wmi')
        self.assertEqual(result['target_path'],str(Path('C:\\A Folder\\')/'chosen.mp4'))
        popen.assert_not_called()
        self.assertIn('ConvertTo-Json',run.call_args.args[0][-1])

    def test_wmi_failure_uses_hidden_fallback(self):
        for body in ({'ReturnValue':9,'ProcessId':None},{'ReturnValue':0,'ProcessId':None}):
            result,_,popen=self.launch(Mock(returncode=0,stdout=json.dumps(body)))
            self.assertTrue(result['success'])
            self.assertEqual(popen.call_args.kwargs['creationflags'],subprocess.CREATE_NO_WINDOW)
            argv=popen.call_args.args[0]
            self.assertEqual(argv[argv.index('-o')+1],'chosen.mp4')
            self.assertIn('--async-dns=false',argv)

    def test_failed_wmi_and_fallback_never_acknowledge_submission(self):
        result,_,_=self.launch(Mock(returncode=0,stdout='ProcessId ReturnValue\n 9'),OSError('private URL'))
        self.assertFalse(result['success'])
        self.assertNotIn('private',json.dumps(result))

    def test_missing_aria2_fails_before_launch(self):
        with patch.object(debrid_manager,'load_config',return_value={}),patch('shutil.which',return_value=None),patch.object(subprocess,'Popen') as popen:
            result=debrid_manager.send_to_downloader('https://example.invalid/secret','aria2')
            self.assertFalse(result['success'])
            popen.assert_not_called()


if __name__=='__main__':unittest.main()
