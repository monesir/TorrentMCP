"""Agent-selected storage, deduplication, fallback, mux and durable watcher contracts."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

SKILL=Path(__file__).resolve().parents[1]/'skills/torrentx'
sys.path.insert(0,str(SKILL))
import execution
import media_storage
import subtitle_duplicates
import subtitle_timing
import media_mux
import download_watch
from execution_lock import locked
from runtime_config import read_json,write_json


def subtitle(count=30):
    # Irregular onsets make near-periodic competing offsets distinguishable.
    t=10;parts=[]
    for i in range(count):
        t+=7+(i*i%11)
        def stamp(x):return f'{x//3600:02d}:{x//60%60:02d}:{x%60:02d},000'
        parts.append(f'{i+1}\n{stamp(t)} --> {stamp(t+2)}\nسطر {i}\n')
    return '\n'.join(parts)


class Files(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory();self.addCleanup(self.tmp.cleanup)
        self.root=Path(self.tmp.name).resolve()
        self.env=patch.dict(os.environ,{'TORRENTX_CONFIG_DIR':str(self.root/'profile')});self.env.start();self.addCleanup(self.env.stop)
        self.sub=self.root/'ar.srt';self.sub.write_text(subtitle(),encoding='utf-8')


class StorageTests(Files):
    def test_reservations_share_volume_and_refuse_overcommit(self):
        other=self.root/'second';other.mkdir()
        req={'action':'reserve','directories':[str(self.root)],'size_bytes':60,'temporary_bytes':20}
        with patch.object(media_storage,'volume',return_value='same-volume'),patch.object(media_storage.shutil,'disk_usage',return_value=SimpleNamespace(free=100)):
            first=media_storage.execute(req);self.assertTrue(first['reserved'])
            second=media_storage.execute({**req,'directories':[str(other)]})
            self.assertEqual(second['state'],'insufficient_space')
            media_storage.execute({'action':'release','reservation_id':first['reservation_id']})
            self.assertTrue(media_storage.execute(req)['reserved'])

    def test_traversal_and_invalid_counts_are_rejected(self):
        for options in ({'relative_directory':'../outside'},{'size_bytes':True},{'temporary_bytes':-1}):
            with self.subTest(options=options),self.assertRaises(ValueError):
                media_storage.execute({'size_bytes':10,**options})

    def test_contended_lock_never_runs_unlocked(self):
        path=self.root/'busy.lock'
        with locked(path):
            code="import sys;sys.path.insert(0,sys.argv[1]);from execution_lock import locked\nwith locked(sys.argv[2],timeout=.1):raise RuntimeError('ran unlocked')"
            p=subprocess.run([sys.executable,'-c',code,str(SKILL),str(path)],capture_output=True,text=True,timeout=5)
            self.assertNotEqual(p.returncode,0)
            self.assertIn('record is busy',p.stderr)
            self.assertNotIn('RuntimeError: ran unlocked',p.stderr)


class DuplicateTests(Files):
    def test_same_dialogue_with_different_timing_is_reported_without_deletion(self):
        shifted=self.root/'shifted.srt';subtitle_timing.shift(str(self.sub),3,str(shifted))
        different=self.root/'different.srt';different.write_text(subtitle().replace('سطر','مختلف'),encoding='utf-8')
        before={p:p.read_bytes() for p in (self.sub,shifted,different)}
        value=subtitle_duplicates.compare([str(p) for p in before])
        self.assertEqual(value['duplicate_groups'],[[0,1]])
        self.assertFalse(value['selection_applied'])
        self.assertEqual(before,{p:p.read_bytes() for p in before})


class FallbackTests(Files):
    def engine(self,name,fail=False):
        path=self.root/(name+'.py')
        code="import sys,shutil\n"+("raise SystemExit(2)\n" if fail else "shutil.copyfile(sys.argv[2],sys.argv[3])\n")
        path.write_text(code)
        return [sys.executable,str(path)]

    def test_fallback_after_failed_engine_then_independent_sample_check(self):
        reference=self.root/'ref.srt';reference.write_bytes(self.sub.read_bytes())
        commands={'lapse':self.engine('bad',True)+['{reference}','{subtitle}','{output}'],'alass':self.engine('good')}
        with patch.object(subtitle_timing,'command',side_effect=lambda n:(n,commands.get(n))):
            value=subtitle_timing.synchronize(None,str(self.sub),reference_subtitle_path=str(reference),timeout_seconds=10)
        self.assertEqual([a['tool'] for a in value['attempts']],['lapse','alass'])
        self.assertEqual(value['verification']['verdict'],'compatible_samples')
        self.assertFalse(value['whole_track_verified'])
        self.assertEqual(Path(value['output_file']).read_bytes(),self.sub.read_bytes())

    def lapse_engine(self, verdict=None, exit_code=0):
        argv=self.engine('lapse')
        path=Path(argv[1])
        with path.open('a',encoding='utf-8') as file:
            if verdict is not None:file.write('print('+repr(json.dumps({'verdict':verdict,'sigma':12.0}))+')\n')
            file.write(f'raise SystemExit({exit_code})\n')
        return argv+['{reference}','{subtitle}','{output}']

    def test_auto_stops_after_solid_lapse_without_claiming_independent_verification(self):
        video=self.root/'video.mkv';video.touch()
        commands={'lapse':self.lapse_engine('solid'),'alass':self.engine('unneeded',True)}
        with patch.object(subtitle_timing,'command',side_effect=lambda n:(n,commands.get(n))):
            value=subtitle_timing.synchronize(str(video),str(self.sub))
        self.assertEqual(value['tool'],'lapse')
        self.assertEqual([a['tool'] for a in value['attempts']],['lapse'])
        self.assertEqual(value['engine_assessment']['verdict'],'solid')
        self.assertEqual(value['verification']['verdict'],'uncertain')
        self.assertFalse(value['whole_track_verified'])

    def test_auto_falls_back_for_uncertain_or_unreported_lapse_confidence(self):
        video=self.root/'video.mkv';video.touch()
        for index,(verdict,code) in enumerate((('unsure',0),('unsure',3),(None,0))):
            with self.subTest(verdict=verdict,exit_code=code):
                commands={'lapse':self.lapse_engine(verdict,code),'alass':self.engine('fallback')}
                with patch.object(subtitle_timing,'command',side_effect=lambda n:(n,commands.get(n))):
                    value=subtitle_timing.synchronize(str(video),str(self.sub),str(self.root/f'case-{index}.srt'))
                self.assertTrue(value['success'])
                self.assertEqual(value['tool'],'alass')
                self.assertEqual([a['tool'] for a in value['attempts']],['lapse','alass'])
                if verdict=='unsure':self.assertEqual(value['attempts'][0]['error']['code'],'sync_uncertain')
                self.assertFalse(value['whole_track_verified'])

    def test_auto_uses_alass_when_independent_reference_disagrees_with_solid_lapse(self):
        reference=self.root/'reference.srt';reference.write_bytes(self.sub.read_bytes())
        argv=self.lapse_engine('solid')
        path=Path(argv[1])
        code=("import sys\n"
              f"sys.path.insert(0,{str(SKILL)!r})\n"
              "import subtitle_timing\nsubtitle_timing.shift(sys.argv[2],40,sys.argv[3])\n"
              "print('{\"verdict\":\"solid\"}')\n")
        path.write_text(code,encoding='utf-8')
        commands={'lapse':argv,'alass':self.engine('fallback')}
        with patch.object(subtitle_timing,'command',side_effect=lambda n:(n,commands.get(n))):
            value=subtitle_timing.synchronize(None,str(self.sub),reference_subtitle_path=str(reference))
        self.assertEqual(value['tool'],'alass')
        self.assertEqual([a['tool'] for a in value['attempts']],['lapse','alass'])
        self.assertEqual(value['attempts'][0]['verification']['verdict'],'uncertain')
        self.assertEqual(value['verification']['verdict'],'compatible_samples')

    def test_configured_ffsubsync_does_not_need_global_path(self):
        argv=self.engine('ffsubsync')
        write_json(self.root/'profile/sync-engines.json',{'ffsubsync':argv})
        with patch.object(subtitle_timing.shutil,'which',side_effect=AssertionError('must use configured command')):
            self.assertEqual(subtitle_timing.command('ffsubsync'),('ffsubsync',argv))

    def test_autosubsync_rejects_subtitle_reference_without_launch(self):
        with patch.object(subtitle_timing,'command',side_effect=AssertionError('must not discover engines')):
            with self.assertRaisesRegex(ValueError,'video/audio reference'):
                subtitle_timing.synchronize(None,str(self.sub),reference_subtitle_path=str(self.sub),tool='autosubsync')

    def test_auto_skips_autosubsync_for_subtitle_references(self):
        with patch.object(subtitle_timing,'command',return_value=(None,None)) as discover:
            value=subtitle_timing.synchronize(None,str(self.sub),reference_subtitle_path=str(self.sub))
        self.assertEqual(value['state'],'needs_dependency')
        self.assertNotIn('autosubsync',[c.args[0] for c in discover.call_args_list])

    def test_successful_engine_without_independent_reference_stays_unverified(self):
        video=self.root/'video.mkv';video.touch()
        with patch.object(subtitle_timing,'command',return_value=('alass',self.engine('good'))):
            value=subtitle_timing.synchronize(str(video),str(self.sub),timeout_seconds=5)
        self.assertEqual(value['timing_status'],'adjusted_unverified')
        self.assertEqual(value['verification']['verdict'],'uncertain')
        self.assertFalse(value['whole_track_verified'])

    def test_sparse_and_periodic_samples_are_not_called_verified(self):
        tiny=self.root/'tiny.srt';tiny.write_text('1\n00:00:01,000 --> 00:00:02,000\nسطر\n',encoding='utf-8')
        self.assertEqual(subtitle_timing.verify_reference_timings(tiny,tiny)['verdict'],'uncertain')
        periodic=self.root/'periodic.srt'
        periodic.write_text('\n'.join(f'{i+1}\n00:{i//6:02d}:{i%6*10:02d},000 --> 00:{i//6:02d}:{i%6*10+2:02d},000\nText\n' for i in range(30)))
        self.assertEqual(subtitle_timing.verify_reference_timings(periodic,periodic)['verdict'],'uncertain')


class MuxTests(Files):
    def request(self):
        video=self.root/'video.mkv';video.write_bytes(b'original-video')
        return {'video_path':str(video),'output_path':str(self.root/'new.mkv'),'subtitles':[{'path':str(self.sub),'language':'ar'}]}

    def test_insufficient_space_fallback_saves_all_and_preserves_inputs(self):
        request=self.request();second=self.root/'two.srt';second.write_bytes(self.sub.read_bytes());request['subtitles'].append({'path':str(second),'language':'en'});request['on_insufficient_space']='sidecar'
        with patch.object(media_mux.shutil,'disk_usage',return_value=SimpleNamespace(free=0)):
            value=media_mux.mux(request)
        self.assertEqual(value['mode'],'sidecar');self.assertEqual(len(value['outputs']),2)
        self.assertTrue(second.exists() and self.sub.exists() and Path(request['video_path']).exists())

    def test_failed_mux_never_changes_original_or_existing_output(self):
        request=self.request();original=Path(request['video_path']).read_bytes()
        with patch.object(media_mux,'program',return_value='fake-tool'),patch.object(media_mux,'probe',return_value={'streams':[]}),patch.object(media_mux,'run',side_effect=ValueError('failed')):
            with self.assertRaises(ValueError):media_mux.mux(request)
        self.assertEqual(Path(request['video_path']).read_bytes(),original)
        self.assertFalse(Path(request['output_path']).exists())
        self.assertEqual(read_json(self.root/'profile/torrentx-storage/reservations.json'),{})
        Path(request['output_path']).write_text('user output')
        with self.assertRaises(ValueError):media_mux.mux(request)
        self.assertEqual(Path(request['output_path']).read_text(),'user output')

    def test_exclusive_publication_never_replaces_an_existing_file(self):
        staged=self.root/'staged';staged.write_bytes(b'new')
        output=self.root/'existing';output.write_bytes(b'user')
        with self.assertRaises(FileExistsError):media_mux.publish(staged,output)
        self.assertEqual(output.read_bytes(),b'user')


class WatchTests(Files):
    def request(self):
        self.target=self.root/'download.mkv';self.target.write_bytes(b'complete')
        self.download='a'*32
        write_json(self.root/'profile/torrentx-execution'/(self.download+'.json'),{'operation':'download','result':{'state':'submitted','submissions':[{'state':'submitted','client':'Aria2','target_path':str(self.target)}]}})
        return {'download_job_id':self.download,'target_path':str(self.target),'expected_size_bytes':8,'timeout_seconds':5}

    def test_watcher_requires_exact_submission_and_rejects_provider_pending(self):
        req=self.request()
        with self.assertRaises(ValueError):download_watch.validate({**req,'target_path':str(self.root/'other.mkv')})
        path=self.root/'profile/torrentx-execution'/(self.download+'.json');v=read_json(path);v['result']['state']='waiting_provider';write_json(path,v)
        with self.assertRaises(ValueError):download_watch.validate(req)

    def test_duplicate_start_is_idempotent_and_worker_survives_parent_exit(self):
        req=self.request();identifier='b'*32
        # A detached real Python worker, not a timer/thread in the executor.
        value=download_watch.start(req,identifier)
        self.assertEqual(value['state'],'scheduled')
        again=download_watch.start(req,'c'*32)
        self.assertEqual(again['watch_job_id'],identifier)
        path=self.root/'profile/torrentx-execution'/(identifier+'.json')
        deadline=time.monotonic()+8
        while time.monotonic()<deadline:
            record=read_json(path)['result']
            if record['state'] in ('completed','failed'):break
            time.sleep(.1)
        self.assertEqual(record['state'],'completed',record)
        self.assertTrue(record['completion_confirmed'])
        self.assertFalse(record['integrity_verified'])
        self.assertEqual(self.target.read_bytes(),b'complete')

    def test_wrong_hash_prevents_postprocessing_and_preserves_media(self):
        req=self.request();req['expected_sha256']='0'*64
        identifier='d'*32
        with patch.object(download_watch,'detached',return_value=123):download_watch.start(req,identifier)
        manifest=self.root/'profile/torrentx-watch'/(identifier+'.json')
        download_watch.work(manifest)
        record=read_json(self.root/'profile/torrentx-execution'/(identifier+'.json'))['result']
        self.assertEqual(record['state'],'failed')
        self.assertFalse(record['completion_confirmed'])
        self.assertEqual(self.target.read_bytes(),b'complete')

    def test_size_mismatch_does_not_run_sync(self):
        req=self.request();req['expected_size_bytes']=7
        identifier='e'*32
        with patch.object(download_watch,'detached',return_value=123):download_watch.start(req,identifier)
        with patch.object(subtitle_timing,'synchronize',side_effect=AssertionError('must not run')):
            download_watch.work(self.root/'profile/torrentx-watch'/(identifier+'.json'))
        result=read_json(self.root/'profile/torrentx-execution'/(identifier+'.json'))['result']
        self.assertEqual(result['state'],'failed')

    def test_unverified_sync_blocks_mux_by_default(self):
        req=self.request();synced=self.root/'synced.srt'
        req['sync_jobs']=[{'subtitle_path':str(self.sub),'output_path':str(synced)}]
        req['mux_request']={'output_path':str(self.root/'new.mkv'),'subtitles':[{'path':str(synced),'language':'ar'}]}
        identifier='f'*32
        with patch.object(download_watch,'detached',return_value=123):download_watch.start(req,identifier)
        def adjusted(*args,**kwargs):
            synced.write_bytes(self.sub.read_bytes())
            return {'state':'completed','success':True,'output_file':str(synced),'verification':{'verdict':'uncertain'}}
        with patch.object(subtitle_timing,'synchronize',side_effect=adjusted),patch.object(media_mux,'mux',side_effect=AssertionError('Unverified mux must not run')):
            download_watch.work(self.root/'profile/torrentx-watch'/(identifier+'.json'))
        result=read_json(self.root/'profile/torrentx-execution'/(identifier+'.json'))['result']
        self.assertEqual(result['state'],'needs_verification')
        self.assertTrue(synced.exists() and self.sub.exists() and self.target.exists())

    def test_duplicate_worker_does_not_change_active_status_or_claim(self):
        req=self.request();identifier='1'*32
        with patch.object(download_watch,'detached',return_value=123):download_watch.start(req,identifier)
        manifest=self.root/'profile/torrentx-watch'/(identifier+'.json')
        claim=Path(read_json(manifest)['claim']);record=self.root/'profile/torrentx-execution'/(identifier+'.json')
        before=record.read_bytes()
        with locked(manifest.with_suffix('.worker.lock')):download_watch.work(manifest)
        self.assertEqual(record.read_bytes(),before)
        self.assertTrue(claim.exists() and manifest.exists())

    def test_ambiguous_launch_retains_claim_and_never_repeats_launch(self):
        request=self.request();identifier='2'*32
        with patch.object(download_watch,'detached',side_effect=download_watch.LaunchUncertain('no acknowledgement')) as launch:
            first=download_watch.start(request,identifier)
            second=download_watch.start(request,'3'*32)
        self.assertEqual(first['state'],'launch_unknown')
        self.assertEqual(second['watch_job_id'],identifier)
        launch.assert_called_once()
        record=read_json(self.root/'profile/torrentx-execution'/(identifier+'.json'))['result']
        self.assertEqual(record['state'],'scheduled')


if __name__=='__main__':unittest.main()
