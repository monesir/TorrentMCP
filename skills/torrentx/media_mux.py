"""Explicit lossless mux to a NEW MKV, verified before exclusive publication."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
from subtitle_timing import cues, stop_process


def program(name):
    # Prefer the portable runtime, then the user's installed executable.
    runtime = Path(__file__).resolve().parents[2] / 'runtime' / 'media' / (name + ('.exe' if os.name == 'nt' else ''))
    return str(runtime) if runtime.is_file() else shutil.which(name)


def validate(request):
    video = request.get('video_path')
    output = request.get('output_path')
    if not isinstance(video, str) or not Path(video).is_file():
        raise ValueError('video_path must name an existing local video')
    if not isinstance(output, str) or not Path(output).is_absolute() or Path(output).suffix.lower() != '.mkv' or Path(output).exists() or not Path(output).parent.is_dir():
        raise ValueError('output_path must be a NEW absolute .mkv in an existing directory')
    items = request.get('subtitles')
    if not isinstance(items, list) or not 1 <= len(items) <= 8:
        raise ValueError('Choose 1..8 subtitle records explicitly')
    for item in items:
        if not isinstance(item, dict) or set(item)-{'path','language','title'} or not {'path','language'} <= set(item):
            raise ValueError('Each subtitle needs path and language; optional title')
        if not isinstance(item['path'],str) or not Path(item['path']).is_file():
            raise ValueError('Selected subtitle file does not exist')
        cues(item['path'])
        if not isinstance(item['language'], str) or not re.fullmatch('[a-z]{2,3}', item['language']):
            raise ValueError('Use ISO subtitle language tags')
        if not isinstance(item.get('title',''),str) or any(ord(c)<32 for c in item.get('title','')):
            raise ValueError('Invalid subtitle title')
    if type(request.get('timeout_seconds',300)) is not int or not 1<=request.get('timeout_seconds',300)<=1800:
        raise ValueError('timeout_seconds must be 1..1800')
    if request.get('on_insufficient_space','fail') not in ('fail','sidecar'):
        raise ValueError('on_insufficient_space must be fail or sidecar')
    directories = request.get('working_directories',[])
    if not isinstance(directories,list) or len(directories)>32 or any(not isinstance(p,str) or not Path(p).is_absolute() or not Path(p).is_dir() for p in directories):
        raise ValueError('working_directories must be existing absolute directories')


def run(arguments, deadline, output=None):
    remaining = deadline-time.monotonic()
    if remaining<=0:
        raise ValueError('Media operation exceeded its shared deadline')
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        process = subprocess.Popen(arguments,stdin=subprocess.DEVNULL,stdout=stdout,stderr=stderr,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name=='nt' else 0,start_new_session=os.name!='nt')
        try:
            code = process.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            stop_process(process)
            raise ValueError('Media operation exceeded its shared deadline') from None
        if code!=0:
            raise ValueError('Media tool failed; originals preserved')
        if output=='json':
            stdout.seek(0)
            raw=stdout.read(4*1024*1024+1)
            if len(raw)>4*1024*1024:
                raise ValueError('Media tool response exceeds limit')
            return json.loads(raw)


def probe(path, ffprobe, deadline):
    return run([ffprobe,'-v','error','-show_streams','-show_format','-of','json',str(path)],deadline,'json')


def publish(source, target):
    # source is staged on target's volume. link provides no-replace semantics
    # on Windows and POSIX; failure never removes an existing destination.
    os.link(source,target)


def companions(video, items):
    outputs=[]
    try:
        for index,item in enumerate(items,1):
            path=Path(item['path'])
            target=Path(video).with_name(Path(video).stem+f'.{item["language"]}.{index:02d}'+path.suffix)
            with target.open('xb') as stream:
                outputs.append(target)
                stream.write(path.read_bytes());stream.flush();os.fsync(stream.fileno())
        return {'state':'completed','mode':'sidecar','outputs':[str(p) for p in outputs],
                'originals_preserved':True,'timing_status':'unknown','mux_performed':False}
    except Exception:
        for path in outputs:path.unlink(missing_ok=True)
        raise


def mux(request):
    validate(request)
    video=Path(request['video_path']).resolve();target=Path(request['output_path']).resolve()
    items=request['subtitles'];estimated=video.stat().st_size+sum(Path(i['path']).stat().st_size for i in items)+2*1024*1024
    destination_free=shutil.disk_usage(target.parent).free
    working=None
    from media_storage import volume, execute as storage
    if destination_free>=estimated:
        for folder in [target.parent]+[Path(p) for p in request.get('working_directories',[])]:
            needed=estimated*(2 if volume(folder)==volume(target.parent) else 1)
            if shutil.disk_usage(folder).free>=needed:
                working=folder;break
    if working is None:
        if request.get('on_insufficient_space')=='sidecar':
            return companions(video,items)
        return {'state':'insufficient_space','originals_preserved':True,'required_staging_bytes':estimated,
                'reason':'Need room for a verified output while keeping original video'}
    ffmpeg,ffprobe=program('ffmpeg'),program('ffprobe')
    if not ffmpeg or not ffprobe:
        return {'state':'needs_dependency','error':{'code':'mux_tools_unavailable','message':'Install ffmpeg and ffprobe; no files changed'}}
    # Reservation spans both scratch and destination volumes and is released on
    # every exit. All writers using this executor share the same ledger.
    reservation=storage({'action':'reserve','directories':[str(working)],'relative_directory':'.torrentx-work',
                         'size_bytes':estimated*(2 if volume(working)==volume(target.parent) else 1)})
    if not reservation.get('reserved'):
        return reservation
    destination_reservation=None
    try:
        if volume(working)!=volume(target.parent):
            destination_reservation=storage({'action':'reserve','directories':[str(target.parent)],'relative_directory':'.torrentx-work','size_bytes':estimated})
            if not destination_reservation.get('reserved'):return destination_reservation
        deadline=time.monotonic()+request.get('timeout_seconds',300)
        before=probe(video,ffprobe,deadline)
        subtitle_count=sum(s.get('codec_type')=='subtitle' for s in before['streams'])
        with tempfile.TemporaryDirectory(prefix='torrentx-mux-',dir=working) as scratch:
            result=Path(scratch)/'result.mkv'
            arguments=[ffmpeg,'-nostdin','-v','error','-n','-i',str(video)]
            for item in items:arguments+=['-i',item['path']]
            arguments+=['-map','0']
            for index in range(len(items)):arguments+=['-map',f'{index+1}:0']
            arguments+=['-c','copy']
            languages={'ar':'ara','en':'eng','ja':'jpn','fr':'fra','de':'deu','es':'spa'}
            for index,item in enumerate(items):
                stream=subtitle_count+index
                arguments += [f'-metadata:s:s:{stream}','language='+languages.get(item['language'],item['language']),
                              f'-metadata:s:s:{stream}','title='+item.get('title',''),f'-disposition:s:{stream}','0']
            run(arguments+[str(result)],deadline)
            after=probe(result,ffprobe,deadline)
            if len(after['streams'])!=len(before['streams'])+len(items):
                raise ValueError('Mux verification failed: stream count changed unexpectedly')
            for first,last in zip(before['streams'],after['streams']):
                for name in ('codec_type','codec_name','width','height','channels','sample_rate'):
                    if first.get(name)!=last.get(name):raise ValueError('Mux verification failed: original stream properties changed')
            added=after['streams'][len(before['streams']):]
            if any(s.get('codec_type')!='subtitle' or s.get('tags',{}).get('language')!=languages.get(i['language'],i['language'])
                   for s,i in zip(added,items)):
                raise ValueError('Mux verification failed: selected subtitle tracks missing')
            # Stage a complete destination copy before publication, even when
            # scratch lives on another drive. Never unlink the source video.
            with tempfile.TemporaryDirectory(prefix='torrentx-publish-',dir=target.parent) as staged:
                local=Path(staged)/'output.mkv'
                with result.open('rb') as source,local.open('xb') as output:
                    shutil.copyfileobj(source,output,1024*1024);output.flush();os.fsync(output.fileno())
                if local.stat().st_size!=result.stat().st_size:
                    raise ValueError('Incomplete destination copy; original preserved')
                if time.monotonic()>deadline:raise ValueError('Media operation exceeded its shared deadline')
                publish(local,target)
        return {'state':'completed','success':True,'output_file':str(target),'tool':'ffmpeg_stream_copy',
                'subtitle_tracks_added':len(added),'streams_verified':True,'originals_preserved':True,
                'timing_status':'unknown','full_file_integrity_verified':False,'cross_volume_scratch':volume(working)!=volume(target.parent)}
    finally:
        storage({'action':'release','reservation_id':reservation['reservation_id']})
        if destination_reservation and destination_reservation.get('reserved'):
            storage({'action':'release','reservation_id':destination_reservation['reservation_id']})
