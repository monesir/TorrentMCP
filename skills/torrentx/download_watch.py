"""Explicit durable post-download jobs; no search, selection, playback or retries."""
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from execution_lock import locked
from runtime_config import config_dir, read_json, write_json


class LaunchUncertain(RuntimeError):
    """The OS may have started the worker; retaining its claim prevents retries."""


def validate(request):
    identifier=request.get('download_job_id','')
    if not isinstance(identifier,str) or not re.fullmatch('[a-f0-9]{32}',identifier):
        raise ValueError('download_job_id must identify a submitted download')
    target=request.get('target_path')
    if not isinstance(target,str) or not Path(target).is_absolute() or not Path(target).parent.is_dir():
        raise ValueError('target_path must be absolute in an existing download directory')
    if type(request.get('expected_size_bytes')) is not int or not 0<request['expected_size_bytes']<=16*1024**4:
        raise ValueError('Supply the exact selected file expected_size_bytes')
    if request.get('expected_sha256') is not None and not re.fullmatch('[a-fA-F0-9]{64}',str(request['expected_sha256'])):
        raise ValueError('Invalid expected_sha256')
    if type(request.get('timeout_seconds',3600)) is not int or not 1<=request.get('timeout_seconds',3600)<=86400:
        raise ValueError('timeout_seconds must be 1..86400 for the entire watcher job')
    jobs=request.get('sync_jobs',[])
    if not isinstance(jobs,list) or len(jobs)>8:
        raise ValueError('sync_jobs must contain up to eight explicit subtitle operations')
    outputs=[]
    for job in jobs:
        if not isinstance(job,dict) or set(job)-{'subtitle_path','output_path','reference_subtitle_path','reference_stream','tool'} or not {'subtitle_path','output_path'}<=set(job):
            raise ValueError('Each sync job needs subtitle_path and NEW output_path')
        from subtitle_timing import validate_fields
        for name in ('subtitle_path','output_path','reference_subtitle_path'):
            if name in job and (not isinstance(job[name],str) or not Path(job[name]).is_absolute()):
                raise ValueError('Watcher subtitle paths must be absolute')
        if 'reference_stream' in job and (not isinstance(job['reference_stream'],str) or not re.fullmatch(r'[as]:\d{1,4}',job['reference_stream'])
                or job.get('tool','auto') not in ('auto','ffsubsync') or 'reference_subtitle_path' in job):
            raise ValueError('reference_stream requires the downloaded video and auto/ffsubsync')
        check={**job,'timeout_seconds':540}
        # The video is not complete yet; validate against a current existing
        # subtitle reference, then validate the selected video at execution time.
        if 'reference_subtitle_path' not in check:
            check.pop('reference_stream',None)
            check['reference_subtitle_path']=job['subtitle_path']
        validate_fields(check)
        outputs.append(str(Path(job['output_path']).resolve()))
    if len(set(outputs))!=len(outputs):raise ValueError('Sync output paths must be distinct')
    mux=request.get('mux_request')
    if mux is not None:
        if not isinstance(mux,dict) or set(mux)-{'output_path','subtitles','working_directories','on_insufficient_space'} or not {'output_path','subtitles'}<=set(mux):
            raise ValueError('mux_request needs explicit output_path and subtitle records')
        if not isinstance(mux['output_path'],str):raise ValueError('Invalid mux output path')
        output=Path(mux['output_path'])
        if not output.is_absolute() or output.exists() or output.suffix.lower()!='.mkv' or not output.parent.is_dir():
            raise ValueError('Mux output must be a NEW absolute MKV')
        if not isinstance(mux['subtitles'],list) or not 1<=len(mux['subtitles'])<=8:
            raise ValueError('Select 1..8 exact mux subtitle records')
        for item in mux['subtitles']:
            if not isinstance(item,dict) or set(item)-{'path','language','title'} or not {'path','language'}<=set(item):
                raise ValueError('Invalid mux subtitle record')
            if not isinstance(item['path'],str) or not Path(item['path']).is_absolute() or not isinstance(item['language'],str) or not re.fullmatch('[a-z]{2,3}',item['language']):
                raise ValueError('Mux subtitle paths must be absolute with ISO language tags')
            if str(Path(item['path']).resolve()) not in outputs and not Path(item['path']).is_file():
                raise ValueError('Mux subtitles must exist or be explicit sync outputs')
    if type(request.get('allow_unverified_mux',False)) is not bool:
        raise ValueError('allow_unverified_mux must be boolean')
    record=read_json(config_dir()/'torrentx-execution'/(identifier+'.json'))
    result=record.get('result',{})
    if record.get('operation')!='download' or result.get('state') not in ('submitted','partial'):
        raise ValueError('Watcher requires an acknowledged local download, not cloud preparation')
    matches=[s for s in result.get('submissions',[]) if s.get('state')=='submitted' and s.get('client','').lower()=='aria2'
             and s.get('target_path') and Path(s['target_path']).resolve()==Path(target).resolve()]
    if len(matches)!=1:
        raise ValueError('target_path must match exactly one recorded aria2 submission; legacy receipts need a new download submission')


def detached(arguments):
    if os.name=='nt':
        encoded=base64.b64encode(subprocess.list2cmdline(arguments).encode('utf-8')).decode('ascii')
        code=("$si=New-CimInstance Win32_ProcessStartup -Property @{ShowWindow=[uint16]0} -ClientOnly; "
              "$r=Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{CommandLine="
              "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('"+encoded+"'));ProcessStartupInformation=$si}; "
              "$r | Select-Object ReturnValue,ProcessId | ConvertTo-Json -Compress")
        try:
            value=subprocess.run(['powershell','-NoProfile','-WindowStyle','Hidden','-Command',code],capture_output=True,text=True,timeout=10,
                                 creationflags=subprocess.CREATE_NO_WINDOW)
            result=json.loads(value.stdout)
        except (subprocess.TimeoutExpired,ValueError):
            raise LaunchUncertain('Worker launch acknowledgement unavailable; read existing job before retrying') from None
        if not isinstance(result,dict) or type(result.get('ReturnValue')) is not int:
            raise LaunchUncertain('Worker launch acknowledgement invalid; read existing job before retrying')
        if result['ReturnValue']!=0:
            raise ValueError('Background worker was not acknowledged; no retry performed')
        if value.returncode!=0 or type(result.get('ProcessId')) is not int or result['ProcessId']<=0:
            raise LaunchUncertain('Worker may have started; read existing job before retrying')
        return result['ProcessId']
    with open(os.devnull,'wb') as null:
        return subprocess.Popen(arguments,stdin=subprocess.DEVNULL,stdout=null,stderr=null,start_new_session=True).pid


def start(request,identifier):
    validate(request)
    folder=config_dir()/'torrentx-watch';folder.mkdir(parents=True,exist_ok=True)
    manifest=folder/(identifier+'.json')
    # Exclusive claim prevents two calls scheduling the same download/file.
    identity=hashlib.sha256((request['download_job_id']+'\0'+str(Path(request['target_path']).resolve())).encode()).hexdigest()
    claim=folder/(identity+'.claim')
    try:
        with claim.open('x',encoding='utf-8') as stream:stream.write(identifier)
    except FileExistsError:
        existing=claim.read_text(encoding='utf-8')
        return {'state':'already_scheduled','watch_job_id':existing,'download_job_id':request['download_job_id']}
    result={'state':'scheduled','job_id':identifier,'download_job_id':request['download_job_id'],
            'target_path':request['target_path'],'deadline_at':time.time()+request.get('timeout_seconds',3600),
            'completion_confirmed':False,'postprocessing_requested':bool(request.get('sync_jobs') or request.get('mux_request'))}
    record=config_dir()/'torrentx-execution'/(identifier+'.json')
    try:
        write_json(manifest,{'request':request,'job_id':identifier,'claim':str(claim),'config_directory':str(config_dir().resolve())})
        write_json(record,{'operation':'download_watch','result':result})
        # -c restores sibling imports for portable Python's isolated _pth.
        bootstrap="import runpy,sys;from pathlib import Path;p=sys.argv[1];m=sys.argv[2];sys.stderr=open(str(Path(m).with_suffix('.worker.log')),'a',encoding='utf-8');sys.argv=[p,m];sys.path.insert(0,str(Path(p).parent));runpy.run_path(p,run_name='__main__')"
        pid=detached([sys.executable,'-c',bootstrap,str(Path(__file__).resolve()),str(manifest.resolve())])
        return {**result,'worker_pid':pid}
    except LaunchUncertain:
        # Do not overwrite a worker that already published its progress. Keep the
        # pre-launch scheduled record and exclusive claim for safe status checks.
        return {**result,'state':'launch_unknown','side_effects_unknown':True,
                'next_action':'Read execution_status with this job_id; do not repeat launch'}
    except Exception:
        claim.unlink(missing_ok=True)
        manifest.unlink(missing_ok=True)
        raise


def work(manifest):
    data=read_json(manifest);request=data['request'];identifier=data['job_id']
    os.environ['TORRENTX_CONFIG_DIR']=data['config_directory']
    record=config_dir()/'torrentx-execution'/(identifier+'.json')
    deadline=time.monotonic()+request.get('timeout_seconds',3600)
    result={'job_id':identifier,'download_job_id':request['download_job_id'],'worker_pid':os.getpid(),
            'target_path':request['target_path'],'deadline_at':time.time()+request.get('timeout_seconds',3600),
            'completion_confirmed':False,'originals_preserved':True}
    def update(state,**values):
        result.update(state=state,updated_at=time.time(),**values)
        # Windows readers/scanners can briefly deny atomic replacement. Keep
        # the worker's durable status publish bounded rather than losing it.
        for attempt in range(20):
            try:
                write_json(record,{'operation':'download_watch','result':result})
                break
            except PermissionError:
                if attempt==19:raise
                time.sleep(.05)
    target=Path(request['target_path']);last=None;stable=0
    # A duplicate worker must not overwrite the active worker's status or claim.
    guard=locked(Path(manifest).with_suffix('.worker.lock'),timeout=.1)
    try:
        guard.__enter__()
    except ValueError:
        return
    try:
        update('waiting_download')
        while time.monotonic()<deadline:
            if target.is_file() and not target.with_name(target.name+'.aria2').exists():
                stat=target.stat();current=(stat.st_size,stat.st_mtime_ns)
                stable=stable+1 if current==last else 0;last=current
                if stat.st_size>request['expected_size_bytes']:
                    raise ValueError('Downloaded file exceeds the selected size; no postprocessing')
                if stat.st_size==request['expected_size_bytes'] and stable>=2:break
            else:stable=0;last=None
            time.sleep(min(1,max(0,deadline-time.monotonic())))
        else:raise ValueError('Download watcher deadline expired; no postprocessing')
        if request.get('expected_sha256'):
            digest=hashlib.sha256()
            with target.open('rb') as stream:
                while chunk:=stream.read(1024*1024):
                    if time.monotonic()>=deadline:raise ValueError('Watcher deadline expired during integrity check')
                    digest.update(chunk)
            if digest.hexdigest().lower()!=request['expected_sha256'].lower():raise ValueError('Downloaded SHA256 does not match selected content')
        update('download_completed',completion_confirmed=True,integrity_verified=bool(request.get('expected_sha256')),
               completion_basis='Exact selected size, absent aria2 control file and stable file; optional SHA256')
        synced=[]
        for job in request.get('sync_jobs',[]):
            from subtitle_timing import synchronize
            remaining=int(deadline-time.monotonic())
            if remaining<1:raise ValueError('Watcher deadline expired before synchronization')
            update('synchronizing',sync_results=synced)
            options={k:v for k,v in job.items() if k not in ('subtitle_path','output_path')}
            video=None if options.get('reference_subtitle_path') else str(target)
            value=synchronize(video,job['subtitle_path'],job['output_path'],timeout_seconds=min(540,remaining),**options)
            synced.append(value)
            if not value.get('success'):
                update('failed',sync_results=synced,error={'code':'sync_failed','message':'Selected subtitle could not be adjusted; inputs preserved'})
                return
        if request.get('mux_request'):
            if synced and not request.get('allow_unverified_mux',False) and any(
                    s.get('verification',{}).get('verdict')!='compatible_samples' for s in synced):
                update('needs_verification',sync_results=synced,reason='Timing evidence insufficient; no mux performed')
                return
            remaining=int(deadline-time.monotonic())
            if remaining<1:raise ValueError('Watcher deadline expired before muxing')
            update('muxing',sync_results=synced)
            from media_mux import mux
            merged=mux({**request['mux_request'],'video_path':str(target),'timeout_seconds':min(1800,remaining)})
            if merged['state']!='completed':
                update(merged['state'],sync_results=synced,mux_result=merged)
                return
            update('completed',sync_results=synced,mux_result=merged)
        else:update('completed',sync_results=synced)
    except Exception as error:
        update('failed',error={'code':'watch_failed','message':str(error) if isinstance(error,ValueError) else type(error).__name__})
    finally:
        # Own manifests/claims only. Downloaded media and subtitle inputs remain.
        Path(data['claim']).unlink(missing_ok=True)
        Path(manifest).unlink(missing_ok=True)
        guard.__exit__(None,None,None)


if __name__=='__main__':
    work(sys.argv[1])
