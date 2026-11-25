"""Real portable-MCP storage, dedupe, sync, mux and detached watcher verification.

Run external download checks only on the user's authorized network host. All media
is controlled local test data; optional download is the CC BY Sintel subtitle.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import queue
import subprocess
import threading
import time
import urllib.request


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--program',type=Path,required=True)
    parser.add_argument('--ffmpeg',type=Path,required=True)
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--alass',type=Path)
    parser.add_argument('--aria2',type=Path)
    parser.add_argument('--network-download',action='store_true')
    args=parser.parse_args();root=args.output.resolve();root.mkdir(parents=True,exist_ok=False)
    profile=root/'profile';env=dict(os.environ,TORRENTX_CONFIG_DIR=str(profile))
    additions=[str(args.ffmpeg.resolve().parent)]
    if args.alass:additions.append(str(args.alass.resolve().parent))
    if args.aria2:additions.append(str(args.aria2.resolve().parent))
    env['PATH']=os.pathsep.join(additions+[env.get('PATH','')])
    rows=[];clients=[];flags=getattr(subprocess,'CREATE_NO_WINDOW',0)
    def save():
        (root/'audit.json').write_text(json.dumps({'checks':rows,'all_mcp_stopped':all(c.p.poll() is not None for c in clients)},ensure_ascii=False,indent=2),encoding='utf-8')
    class Client:
        def __init__(self):
            self.log=(root/f'mcp-{len(clients)}.stderr.log').open('wb')
            self.p=subprocess.Popen([str(args.program.resolve()),'mcp'],env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=self.log,text=True,encoding='utf-8',creationflags=flags)
            clients.append(self);self.q=queue.Queue();self.counter=0
            def reader():
                for line in self.p.stdout:self.q.put(json.loads(line))
            threading.Thread(target=reader,daemon=True).start()
            self.request('initialize',{'protocolVersion':'2025-06-18','capabilities':{},'clientInfo':{'name':'media-operations-verifier','version':'1'}})
            tools=self.request('tools/list',{})['tools'];assert len(tools)==37
            assert {'storage','subtitle_deduplicate','media_mux','download_watch'}<={t['name'] for t in tools}
        def request(self,method,params):
            self.counter+=1;self.p.stdin.write(json.dumps({'jsonrpc':'2.0','id':self.counter,'method':method,'params':params})+'\n');self.p.stdin.flush()
            value=self.q.get(timeout=100);assert value.get('id')==self.counter and not value.get('error'),value
            return value['result']
        def call(self,name,arguments):
            value=self.request('tools/call',{'name':name,'arguments':arguments})
            result=value.get('structuredContent') or json.loads(value['content'][0]['text'])
            (root/f'{len(clients)}-{self.counter:02d}-{name}.json').write_text(json.dumps(result,ensure_ascii=False,indent=2),encoding='utf-8')
            return result.get('result') or result
        def stop(self):
            if self.p.stdin.closed:return
            self.p.stdin.close()
            try:self.p.wait(timeout=10)
            except subprocess.TimeoutExpired:self.p.terminate();self.p.wait(timeout=5)
            self.log.close();assert self.p.returncode==0
    sha=lambda p:hashlib.sha256(p.read_bytes()).hexdigest()
    try:
        c=Client()
        reserve=c.call('storage',{'action':'reserve','directories':[str(root)],'relative_directory':'Movies','size_bytes':1000000,'temporary_bytes':1000000})
        assert reserve['reserved'] and Path(reserve['directory']).is_dir()
        released=c.call('storage',{'action':'release','reservation_id':reserve['reservation_id']});assert released['released']
        rows.append({'name':'storage_real_volume_reserve_release','passed':True})
        ref=root/'reference.srt';parts=[];at=10
        def stamp(value):
            return f'{value//3600:02d}:{value//60%60:02d}:{value%60:02d},000'
        for i in range(40):
            at+=7+(i*i%11);parts.append(f'{i+1}\n{stamp(at)} --> {stamp(at+2)}\nسطر {i}\n')
        ref.write_text('\n'.join(parts),encoding='utf-8')
        before=sha(ref);shifted=root/'delayed.srt'
        result=c.call('subtitle_shift',{'subtitle_path':str(ref),'offset_seconds':7.3,'output_path':str(shifted)});assert result['state']=='completed'
        duplicate=c.call('subtitle_deduplicate',{'paths':[str(ref),str(shifted)]});assert duplicate['duplicate_groups']==[[0,1]]
        rows.append({'name':'dialogue_dedup_ignores_offset_preserves_files','passed':sha(ref)==before})
        if args.alass:
            synced=c.call('subtitle_sync',{'subtitle_path':str(shifted),'reference_subtitle_path':str(ref),'output_path':str(root/'corrected.srt'),'tool':'alass','timeout_seconds':30})
            assert synced['state']=='completed' and synced['verification']['verdict']=='compatible_samples',synced
            assert sha(ref)==before and sha(root/'corrected.srt')==before
            rows.append({'name':'real_alass_offset_correction_independently_checked','passed':True,'verification':synced['verification']['verdict'],'whole_track_verified':False})
        else:rows.append({'name':'real_alass_offset_correction_independently_checked','tested':False,'reason':'No installed alass supplied'})
        english=root/'english.srt';english.write_text('1\n00:00:00,100 --> 00:00:01,000\nHello\n',encoding='utf-8')
        arabic=root/'arabic.srt';arabic.write_text('1\n00:00:00,100 --> 00:00:01,000\nمرحبا\n',encoding='utf-8')
        video=root/'source.mkv'
        command=[str(args.ffmpeg.resolve()),'-v','error','-y','-f','lavfi','-i','testsrc=size=160x90:rate=10','-f','lavfi','-i','sine=frequency=440:sample_rate=8000','-i',str(english),'-map','0:v','-map','1:a','-map','2:s','-t','2','-c:v','mpeg4','-q:v','5','-c:a','pcm_s16le','-c:s','srt','-metadata:s:s:0','language=eng',str(video)]
        subprocess.run(command,check=True,env=env,capture_output=True,timeout=30,creationflags=flags)
        originals={p:sha(p) for p in (video,english,arabic)}
        mux_request={'video_path':str(video),'output_path':str(root/'with-arabic.mkv'),'subtitles':[{'path':str(arabic),'language':'ar','title':'Arabic test'}],'timeout_seconds':30}
        merged=c.call('media_mux',mux_request);assert merged['state']=='completed' and merged['streams_verified'],merged
        assert all(sha(p)==h for p,h in originals.items())
        output_hash=sha(root/'with-arabic.mkv')
        refused=c.call('media_mux',mux_request);assert refused['state']=='failed' and sha(root/'with-arabic.mkv')==output_hash
        inspected=c.call('inspect_media',{'media':{'input':{'kind':'local_file','path':str(root/'with-arabic.mkv')}}})
        assert len(inspected['streams'])==4 and any(s['kind']=='subtitle' and s.get('language')=='ar' for s in inspected['streams']),inspected
        rows.append({'name':'actual_ffmpeg_mux_verified_by_native_inspector_originals_and_collisions_preserved','passed':True})
        if args.network_download:
            assert args.aria2,'Real aria2 is required for download verification'
            url='https://webtorrent.io/torrents/Sintel/Sintel.en.srt'
            with urllib.request.urlopen(url,timeout=20) as response:expected=response.read(65537)
            assert len(expected)==1514 and b'-->' in expected
            downloaded=c.call('download',{'reference':{'kind':'https','uri':url},'filename':'sintel.en.srt','download':{'service':'none','client':'aria2','output_dir':str(root)}})
            assert downloaded['state']=='submitted',downloaded
            watch=c.call('download_watch',{'download_job_id':downloaded['job_id'],'target_path':str(root/'sintel.en.srt'),'expected_size_bytes':len(expected),'expected_sha256':hashlib.sha256(expected).hexdigest(),'timeout_seconds':30})
            assert watch['state']=='scheduled',watch
            c.stop()  # Completion must persist AFTER the MCP/executor has exited.
            record=profile/'torrentx-execution'/(watch['job_id']+'.json');deadline=time.monotonic()+35
            while time.monotonic()<deadline:
                result=json.loads(record.read_text(encoding='utf-8'))['result']
                if result['state'] in ('completed','failed'):break
                time.sleep(.25)
            assert result['state']=='completed' and result['integrity_verified'],result
            c=Client();status=c.call('execution_status',{'job_id':watch['job_id']});assert status['state']=='completed'
            rows.append({'name':'real_aria2_download_detached_watcher_survives_mcp_exit_and_checks_sha256','passed':True,'bytes':len(expected),'job_id':watch['job_id']})
        else:rows.append({'name':'real_aria2_download_detached_watcher_survives_mcp_exit_and_checks_sha256','tested':False,'reason':'Network check not requested'})
        c.stop();assert all(row.get('passed',True) for row in rows)
    finally:
        for client in clients:client.stop()
        save()
    print(json.dumps({'success':True,'checks':rows,'all_mcp_stopped':True,'audit':str(root/'audit.json')},ensure_ascii=False))


if __name__=='__main__':main()
