"""Agent-owned episode selection, durable watchers and contiguous progress."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'skills/torrentx'))
import series_monitor
from runtime_config import write_json


class MonitorTests(unittest.TestCase):
    def setUp(self):
        temporary=tempfile.TemporaryDirectory();self.addCleanup(temporary.cleanup)
        self.root=Path(temporary.name)
        environment=patch.dict(os.environ,TORRENTX_CONFIG_DIR=str(self.root))
        environment.start();self.addCleanup(environment.stop)
        config=patch.object(series_monitor,'CONFIG_PATH',str(self.root/'tracked_series.json'))
        config.start();self.addCleanup(config.stop)

    def add(self,**options):
        with patch.object(series_monitor.urllib.request,'urlopen',side_effect=AssertionError('Agent owns research')):
            return series_monitor.add_tracked_show('Chosen show',season=2,**options)

    def jobs(self,download='a'*32,watch='b'*32,state='scheduled',confirmed=False,**extra):
        store=self.root/'torrentx-execution'
        write_json(store/(download+'.json'),{'operation':'download','result':{'state':'submitted'}})
        write_json(store/(watch+'.json'),{'operation':'download_watch','result':{
            'state':state,'download_job_id':download,'completion_confirmed':confirmed,**extra}})
        return download,watch

    def test_check_plans_research_without_search_download_or_provider_calls(self):
        self.add(episodes_per_drop=2,quality='BluRay Remux')
        with patch.object(series_monitor.urllib.request,'urlopen',side_effect=AssertionError('No hidden search')):
            result=series_monitor.check_all_tracked()
        self.assertFalse(result['search_performed']);self.assertFalse(result['download_submitted'])
        self.assertEqual(result['results'][0]['episodes'],[1,2])
        self.assertEqual(result['results'][0]['quality_request'],'BluRay Remux')

    def test_acknowledgement_does_not_advance_and_actual_completed_watch_does(self):
        self.add();download,watch=self.jobs()
        series_monitor.record_submission('Chosen show',2,1,download,watch)
        result=series_monitor.check_all_tracked()
        self.assertEqual(result['results'][0]['state'],'waiting_download')
        self.assertEqual(series_monitor.load_config()['tracked_shows'][0]['last_downloaded_episode'],0)
        self.jobs(state='completed',confirmed=True)
        series_monitor.check_all_tracked()
        saved=series_monitor.load_config()['tracked_shows'][0]
        self.assertEqual((saved['last_downloaded_episode'],saved['next_expected_episode']),(1,2))
        self.assertEqual(saved['pending_downloads'],[])

    def test_wrong_watcher_identity_and_path_traversal_are_rejected(self):
        self.add();download,watch=self.jobs(download_job_id='c'*32)
        before=Path(series_monitor.CONFIG_PATH).read_bytes()
        for arguments in [(download,watch),('../outside',watch)]:
            with self.assertRaises(ValueError):series_monitor.record_submission('Chosen show',2,1,*arguments)
        self.assertEqual(Path(series_monitor.CONFIG_PATH).read_bytes(),before)

    def test_bulk_progress_waits_for_gaps_and_never_replans_completed_episode(self):
        self.add(episodes_per_drop=2)
        first=self.jobs();second=self.jobs('c'*32,'d'*32,state='completed',confirmed=True)
        series_monitor.record_submission('Chosen show',2,1,*first)
        series_monitor.record_submission('Chosen show',2,2,*second)
        result=series_monitor.check_all_tracked()
        self.assertEqual(series_monitor.load_config()['tracked_shows'][0]['last_downloaded_episode'],0)
        self.assertEqual(result['results'][0]['episodes'],[])
        with self.assertRaises(ValueError):series_monitor.record_submission('Chosen show',2,2,*second)
        self.jobs(state='completed',confirmed=True)
        series_monitor.check_all_tracked()
        self.assertEqual(series_monitor.load_config()['tracked_shows'][0]['last_downloaded_episode'],2)

    def test_failed_watch_requires_explicit_retry_and_never_auto_requeues(self):
        self.add();first=self.jobs(state='failed')
        series_monitor.record_submission('Chosen show',2,1,*first)
        result=series_monitor.check_all_tracked()['results'][0]
        self.assertEqual(result['retryable_episodes'],[1])
        self.assertEqual(result['state'],'needs_agent_decision')
        second=self.jobs('c'*32,'d'*32)
        with self.assertRaises(ValueError):series_monitor.record_submission('Chosen show',2,1,*second)
        series_monitor.record_submission('Chosen show',2,1,*second,replace_failed=True)
        self.assertEqual(series_monitor.load_config()['tracked_shows'][0]['pending_downloads'][0]['watch_job_id'],second[1])

    def test_private_tracker_policy_preserves_p2p_seeding_and_excludes_debrid(self):
        self.add(source_type='private_tracker',tracker_name='User selected tracker')
        policy=series_monitor.check_all_tracked()['results'][0]['source_policy']
        self.assertFalse(policy['use_debrid']);self.assertTrue(policy['keep_seeding'])
        self.assertEqual(policy['tracker_name'],'User selected tracker')

    def test_setup_and_monitor_share_the_configured_profile_without_gui(self):
        import importlib
        import setup_wizard
        setup_wizard=importlib.reload(setup_wizard)
        self.assertEqual(Path(setup_wizard.TRACKED_CONFIG_PATH),Path(series_monitor.CONFIG_PATH))
        setup_wizard.save_json(setup_wizard.DEBRID_CONFIG_PATH,{'default_player':'mpv'})
        self.assertEqual(json.loads((self.root/'debrid.json').read_text()),{'default_player':'mpv'})

    def test_corrupt_configuration_is_preserved(self):
        path=Path(series_monitor.CONFIG_PATH);path.write_text('{bad json')
        with self.assertRaises(ValueError):series_monitor.check_all_tracked()
        self.assertEqual(path.read_text(),'{bad json')


if __name__=='__main__':unittest.main()
