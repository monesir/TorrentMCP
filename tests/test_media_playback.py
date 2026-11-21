"""Agent-selected playback: argv, subtitle preservation and honest acknowledgement."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

SKILL=Path(__file__).resolve().parents[1]/'skills/torrentx'
sys.path.insert(0,str(SKILL))
import media_playback as playback
import mpc_control
from runtime_config import write_json


class PlaybackTests(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.addCleanup(self.temp.cleanup)
        self.root=Path(self.temp.name).resolve()
        env=patch.dict(os.environ,{'TORRENTX_CONFIG_DIR':str(self.root/'profile')});env.start();self.addCleanup(env.stop)
        self.media=self.root/'selected.mkv';self.media.write_bytes(b'controlled video')
        self.ar=self.root/'عربي, original.srt';self.ar.write_bytes('1\r\n00:00:01,000 --> 00:00:02,000\r\nنص \r\nآخر\r\n'.encode('utf-16'))
        self.en=self.root/'alternate#;two.ass';self.en.write_bytes(b'[Script Info]\nTitle: original\n')
        self.subs=[str(self.ar),str(self.en)]

    def test_validates_and_deduplicates_only_explicit_paths(self):
        unrelated=self.root/'not-selected.srt';unrelated.write_text('do not discover')
        self.assertEqual(playback.validate({'media':str(self.media),'subtitle_paths':self.subs+[str(self.ar)]}),self.subs)
        self.assertEqual(playback.validate({'media':str(self.media)}),[])
        cases=[{'subtitle_path':str(self.ar),'subtitle_paths':self.subs}, {'subtitle_paths':'not an array'},
               {'subtitle_paths':self.subs*5}, {'subtitle_paths':[str(unrelated)+'missing']},
               {'subtitle_paths':[str(self.media)]}, {'title':'line\nbreak'}, {'title':''}, {'title':'x'*201}]
        for case in cases:
            with self.subTest(case=case),self.assertRaises(ValueError):playback.validate({'media':str(self.media),**case})
        for media in ('https:///missing','https://user:password@example.invalid/file','https://example.invalid/file\nextra','http://example.invalid/file'):
            with self.subTest(media=media),self.assertRaises(ValueError):playback.validate({'media':media})

    def test_mpv_uses_repeated_options_and_literal_media_argument(self):
        url='https://example.invalid/movie?token=$(literal)&x=1'
        args,playlist=playback.command('mpv','player.exe',url,self.subs,'اختيار الإيجنت')
        self.assertEqual([a for a in args if a.startswith('--sub-file=')],['--sub-file='+s for s in self.subs])
        self.assertEqual(args[-2:],['--',url]);self.assertIsNone(playlist)
        self.assertIn('--sub-auto=no',args)

    def test_mpc_playlist_has_all_exact_subtitles_and_no_double_crlf(self):
        original={p:Path(p).read_bytes() for p in self.subs}
        args,playlist=playback.command('mpc','player.exe',str(self.media),self.subs,'عنوان, محدد')
        raw=playlist.read_bytes();self.assertTrue(raw.startswith(b'\xef\xbb\xbf'))
        self.assertNotIn(b'\r\r\n',raw)
        lines=raw.decode('utf-8-sig').splitlines()
        self.assertIn('1,filename,'+str(self.media),lines)
        self.assertEqual([s.split(',',2)[2] for s in lines if s.startswith('1,subtitle,')],self.subs)
        self.assertIn('1,label,عنوان, محدد',lines)
        self.assertEqual(args,['player.exe',str(playlist),'/new','/play'])
        self.assertEqual(original,{p:Path(p).read_bytes() for p in self.subs})
        _,second=playback.command('mpc','player.exe',str(self.media),self.subs,None)
        self.assertNotEqual(playlist,second)

    def test_vlc_forces_the_one_supplied_subtitle_without_autodetection(self):
        args,_=playback.command('vlc','player.exe',str(self.media),self.subs[1:],None)
        self.assertIn('--sub-file='+self.subs[1],args)
        self.assertIn('--no-sub-autodetect-file',args)
        self.assertIn('--input-slave=',args)

    def test_default_subtitle_is_explicit_and_cannot_discover_another_file(self):
        self.assertEqual(playback.default_subtitle(self.subs),self.subs[0])
        self.assertEqual(playback.default_subtitle(self.subs,self.subs[1]),self.subs[1])
        with self.assertRaises(ValueError):playback.validate({'subtitle_paths':self.subs,'default_subtitle_path':str(self.root/'other.srt')})
        with self.assertRaises(ValueError):playback.validate({'default_subtitle_path':self.subs[0]})

    def test_mpc_track_labels_are_unambiguous_and_embedded_tracks_are_excluded(self):
        self.assertEqual(mpc_control.track_names(r'English\| SDH|Arabic|1'),(['English| SDH','Arabic'],1))
        names=['ترجمة عربية, محفوظة','English#; selected','ترجمة عربية, محفوظة']
        path='D:/Subs/ترجمة عربية, محفوظة.srt'
        self.assertIsNone(mpc_control.matching_track(names,path))
        self.assertEqual(mpc_control.matching_track(names,path,{1,2}),2)
        self.assertIsNone(mpc_control.matching_track(['Arabic'],'D:/ar.srt'))

    def test_potplayer_single_subtitle_is_not_an_extra_media_argument(self):
        args,_=playback.command('potplayer','player.exe',str(self.media),self.subs[:1],None)
        self.assertEqual(args,['player.exe',str(self.media),'/sub='+self.subs[0]])

    def test_missing_or_incompatible_player_falls_back_without_dropping_subtitles(self):
        with patch.object(playback,'executable',side_effect=lambda name,config:'mpv.exe' if name=='mpv' else None):
            self.assertEqual(playback.choose_player('potplayer','potplayer',2),('mpv','mpv.exe','potplayer'))
            self.assertEqual(playback.choose_player('vlc','vlc',2),('mpv','mpv.exe','vlc'))
        with patch.object(playback,'executable',return_value=None):
            self.assertEqual(playback.choose_player('mpv','mpc',2),(None,None,None))

    def test_configured_native_path_is_used_without_installing_anything(self):
        exe=self.root/'player.exe';exe.write_bytes(b'test fixture')
        write_json(self.root/'profile/playback.json',{'player_paths':{'mpv':str(exe)}})
        self.assertEqual(playback.choose_player('mpv','mpc',2),('mpv',str(exe),None))
        with self.assertRaises(ValueError):playback.executable('mpv',{'mpv':'relative.exe'})

    def test_process_start_does_not_claim_playback_or_loaded_subtitles_or_leak_url(self):
        process=Mock(pid=1234);process.wait.side_effect=subprocess.TimeoutExpired('player',.15)
        original={p:Path(p).read_bytes() for p in self.subs}
        url='https://example.invalid/chosen?token=private-placeholder'
        with patch.object(playback,'choose_player',return_value=('mpv','player.exe',None)),patch.object(playback.subprocess,'Popen',return_value=process) as launch:
            result=playback.play(url,player='mpv',subtitle_paths=self.subs,default_subtitle_path=self.subs[1])
        self.assertEqual(result['state'],'submitted');self.assertFalse(result['playback_confirmed'])
        self.assertEqual(result['submitted_subtitle_paths'],self.subs)
        self.assertEqual(result['default_subtitle_path'],self.subs[1])
        self.assertNotIn('private-placeholder',json.dumps(result))
        self.assertNotIn('shell',launch.call_args.kwargs)
        self.assertEqual(original,{p:Path(p).read_bytes() for p in self.subs})

    def test_launch_failure_never_becomes_success(self):
        with patch.object(playback,'choose_player',return_value=('mpv','player.exe',None)),patch.object(playback.subprocess,'Popen',side_effect=OSError('cannot launch')):
            self.assertFalse(playback.play(str(self.media))['success'])
        process=Mock(pid=1234);process.wait.return_value=2
        with patch.object(playback,'choose_player',return_value=('mpv','player.exe',None)),patch.object(playback.subprocess,'Popen',return_value=process):
            value=playback.play(str(self.media));self.assertFalse(value['success']);self.assertEqual(value['error']['code'],'player_exited')

    def test_unconfirmed_mpc_is_stopped_before_mpv_fallback_keeps_requested_default(self):
        control=Mock();control.select.side_effect=ValueError('unconfirmed');control.names=[];control.player=None;control.current=None
        first=Mock(pid=1001);first.wait.side_effect=[subprocess.TimeoutExpired('mpc',.15),0]
        second=Mock(pid=1002);second.wait.side_effect=subprocess.TimeoutExpired('mpv',.15)
        choices=[('mpc','mpc.exe',None),('mpv','mpv.exe',None),('mpv','mpv.exe',None)]
        with patch.object(playback,'choose_player',side_effect=choices),patch.object(playback.subprocess,'Popen',side_effect=[first,second]),patch.object(mpc_control,'Control',return_value=control):
            value=playback.play(str(self.media),player='mpc',subtitle_paths=self.subs,default_subtitle_path=self.subs[1])
        self.assertTrue(value['success']);self.assertEqual(value['player'],'MPV')
        self.assertEqual(value['default_subtitle_path'],self.subs[1]);self.assertEqual(value['requested_player'],'mpc')
        self.assertEqual(value['player_fallback_reason'],'default_subtitle_unconfirmed')
        first.terminate.assert_called_once();control.close.assert_called_once()

    def test_confirmed_mpc_selection_is_reported_separately_from_playback(self):
        control=Mock();control.select.return_value={'index':23,'name':'chosen'}
        process=Mock(pid=1001);process.wait.side_effect=subprocess.TimeoutExpired('mpc',.15)
        with patch.object(playback,'choose_player',return_value=('mpc','mpc.exe',None)),patch.object(playback.subprocess,'Popen',return_value=process),patch.object(mpc_control,'Control',return_value=control):
            value=playback.play(str(self.media),player='mpc',subtitle_paths=self.subs,default_subtitle_path=self.subs[1])
        self.assertTrue(value['default_subtitle_confirmed']);self.assertFalse(value['playback_confirmed'])
        self.assertEqual(value['default_subtitle_path'],self.subs[1]);control.close.assert_called_once()
