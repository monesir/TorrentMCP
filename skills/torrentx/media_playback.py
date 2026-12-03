"""Launch exactly the agent-selected media and subtitles, without discovery."""
import os
from pathlib import Path
import shutil
import subprocess
from urllib.parse import urlparse
import uuid

from runtime_config import config_dir, read_json

PLAYERS = ('mpv', 'mpc', 'potplayer', 'vlc')
LABELS = {'mpc':'MPC-HC', 'mpv':'MPV', 'potplayer':'PotPlayer', 'vlc':'VLC'}
SUBTITLE_EXTENSIONS = {'.srt', '.ass', '.ssa', '.vtt', '.sub', '.idx', '.sup', '.smi', '.sami'}


def checked_string(value, field):
    if not isinstance(value, str) or not value or any(c in value for c in '\r\n\x00'):
        raise ValueError(field + ' must be a nonempty string without line breaks')
    return value


def validate(request):
    """Validate every input before resolving a stream or creating player files."""
    media = request.get('media')
    if media is not None:
        checked_string(media, 'media')
        if media.startswith('https://'):
            url = urlparse(media)
            if not url.hostname or url.username or url.password:
                raise ValueError('Expected an HTTPS media URL without userinfo')
        elif not Path(media).is_file():
            raise ValueError('play requires an existing local file or HTTPS URL')
    single = request.get('subtitle_path')
    if single is not None and 'subtitle_paths' in request:
        raise ValueError('Supply subtitle_path or subtitle_paths, not both')
    subtitles = request.get('subtitle_paths', [single] if single is not None else [])
    if not isinstance(subtitles, list) or len(subtitles) > 8:
        raise ValueError('subtitle_paths must be an array of at most 8 local files')
    paths = []
    seen = set()
    for value in subtitles:
        path = Path(checked_string(value, 'subtitle path')).resolve()
        if not path.is_file() or path.suffix.lower() not in SUBTITLE_EXTENSIONS:
            raise ValueError('Each subtitle must be an existing supported local subtitle file')
        key = os.path.normcase(str(path))
        if key not in seen:
            paths.append(str(path)); seen.add(key)
    default_subtitle(paths, request.get('default_subtitle_path'))
    title = request.get('title')
    if title is not None and len(checked_string(title, 'title')) > 200:
        raise ValueError('title must be at most 200 characters')
    return paths


def default_subtitle(paths, requested=None):
    if requested is None:
        return paths[0] if paths else None
    selected = str(Path(checked_string(requested, 'default_subtitle_path')).resolve())
    match = next((p for p in paths if os.path.normcase(p) == os.path.normcase(selected)), None)
    if match is None:
        raise ValueError('default_subtitle_path must be one of the explicitly supplied subtitle files')
    return match


def mpv_default_script(folder, subtitle):
    # Lua long strings keep the exact UTF-8 path as data, including backslashes
    # and quote characters. Choose a delimiter that cannot occur in that path.
    equals = ''
    while ']' + equals + ']' in subtitle:equals += '='
    literal = '[' + equals + '[' + subtitle + ']' + equals + ']'
    script = folder / 'select-default.lua'
    source = '''local target = TARGET
local loaded, selected = false, false
local function normalize(path)
    path = path:gsub("\\\\", "/")
    if package.config:sub(1,1) == "\\\\" then path = path:lower() end
    return path
end
local function choose()
    if not loaded or selected then return end
    for _, track in ipairs(mp.get_property_native("track-list", {})) do
        if track.type == "sub" and track.external and track["external-filename"]
            and normalize(track["external-filename"]) == normalize(target) then
            selected = true
            mp.set_property_native("sid", track.id)
            mp.set_property_native("sub-visibility", true)
            mp.unobserve_property(choose)
            return
        end
    end
end
mp.observe_property("track-list", "native", choose)
mp.register_event("file-loaded", function() loaded = true; choose() end)
'''.replace('TARGET', literal, 1)
    with script.open('xb') as f:f.write(source.encode('utf-8'))
    return script


def executable(player, configured):
    path = configured.get(player)
    if path is not None:
        value = Path(checked_string(path, 'Configured player executable'))
        if not value.is_absolute() or not value.is_file() or value.suffix.lower() in ('.bat', '.cmd'):
            raise ValueError('Configured player must be an existing absolute executable')
        return str(value)
    import player_installer
    path = player_installer.get_installed_player_path(player)
    if not path and player == 'mpv':
        path = shutil.which('mpvnet')
    if path and Path(path).suffix.lower() not in ('.bat', '.cmd'):
        return path
    return None


def choose_player(requested, preferred, subtitle_count):
    settings = read_json(config_dir() / 'playback.json')
    configured = settings.get('player_paths', {})
    if not isinstance(configured, dict):
        raise ValueError('playback.json player_paths must be an object')
    aliases = {'mpc-hc':'mpc', 'mpchc':'mpc', 'harbor':'mpv', 'default':'auto', 'none':'auto'}
    requested = aliases.get(requested, requested)
    preferred = aliases.get(preferred, preferred)
    if requested not in ('auto', *PLAYERS):
        raise ValueError('Unsupported player')
    first = preferred if requested == 'auto' and preferred in PLAYERS else requested
    order = [p for p in dict.fromkeys([first, *PLAYERS]) if p in PLAYERS]
    for player in order:
        # A single explicit subtitle can be forced in VLC/PotPlayer. Their
        # multi-input CLI cannot reliably force one file independently of saved
        # language preferences / input priority. Keep every selected file by
        # falling back transparently to MPV or MPC-HC for multi-subtitle requests.
        if player in ('potplayer', 'vlc') and subtitle_count > 1:
            continue
        path = executable(player, configured)
        if path:
            return player, path, (first if player != first and first in PLAYERS else None)
    return None, None, None


def command(player, path, media, subtitles, title, default_subtitle_path=None):
    playlist = None
    default = default_subtitle(subtitles, default_subtitle_path)
    if player == 'mpv':
        args = [path, '--force-window=yes', '--sub-auto=no']
        if title:args.append('--title=' + title)
        args.extend('--sub-file=' + sub for sub in subtitles)
        if default:
            folder = config_dir() / 'torrentx-playback' / uuid.uuid4().hex
            folder.mkdir(parents=True, exist_ok=False)
            args.append('--script=' + str(mpv_default_script(folder, default)))
        args.extend(['--', media])
    elif player == 'mpc':
        if subtitles or title:
            folder = config_dir() / 'torrentx-playback' / uuid.uuid4().hex
            folder.mkdir(parents=True, exist_ok=False)
            playlist = folder / 'selected.mpcpl'
            lines = ['MPCPLAYLIST', '1,type,0']
            if title:lines.append('1,label,' + title)
            lines.append('1,filename,' + media)
            lines.extend('1,subtitle,' + sub for sub in subtitles)
            # MPC-HC splits only the first two commas; Unicode and commas in
            # selected paths remain intact. Write bytes to avoid CRCRLF on Windows.
            with playlist.open('xb') as f:f.write(('\r\n'.join(lines)+'\r\n').encode('utf-8-sig'))
            args = [path, str(playlist), '/new', '/play']
        else:
            args = [path, media, '/new', '/play']
            if subtitles:args.extend(['/sub', subtitles[0]])
    elif player == 'vlc':
        args = [path, media, '--no-sub-autodetect-file', '--input-slave=']
        if default:args.append('--sub-file=' + default)
    else:
        args = [path, media]
        if subtitles:args.append('/sub=' + subtitles[0])
    return args, playlist


def play(media, subtitle_path=None, player=None, *, subtitle_paths=None, title=None, default_subtitle_path=None, preferred='mpc'):
    request = {'media':media}
    if subtitle_path is not None:request['subtitle_path'] = subtitle_path
    if subtitle_paths is not None:request['subtitle_paths'] = subtitle_paths
    if title is not None:request['title'] = title
    if default_subtitle_path is not None:request['default_subtitle_path'] = default_subtitle_path
    subtitles = validate(request)
    default = default_subtitle(subtitles, default_subtitle_path)
    chosen, path, fallback = choose_player((player or 'auto').lower(), preferred.lower(), len(subtitles))
    if chosen is None:
        return {'success':False, 'state':'failed', 'error':{'code':'player_unavailable',
                'message':'Install or configure a player that supports all selected subtitles; no player was launched'}}
    target = media if media.startswith('https://') else str(Path(media).resolve())
    args, playlist = command(chosen, path, target, subtitles, title, default)
    control = None
    default_confirmed = False
    open_file = None
    if chosen == 'mpc' and default:
        from mpc_control import Control
        control = Control()
        open_file = str(playlist)
        args = [path, '/new']
    try:
        flags = subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP if os.name == 'nt' else 0
        startup = None
        if os.name == 'nt':
            # MCP's executor is hidden. The user-requested player is an
            # interactive application and must not inherit SW_HIDE from it.
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = 1 # SW_SHOWNORMAL
        process = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   close_fds=True, creationflags=flags, start_new_session=os.name != 'nt', startupinfo=startup)
        try:
            code = process.wait(timeout=.15)
        except subprocess.TimeoutExpired:
            code = None
        if code not in (None, 0):
            return {'success':False, 'state':'failed', 'error':{'code':'player_exited',
                    'message':'The selected player exited unsuccessfully during launch'}, 'exit_code':code}
        if control:
            try:
                control.select(process.pid, default, subtitles, open_file)
                default_confirmed = True
            except Exception as error:
                process.terminate();process.wait(timeout=5)
                if not isinstance(error, ValueError):raise
                alternative,_,_ = choose_player('mpv', 'mpv', len(subtitles))
                if alternative == 'mpv':
                    result = play(media, subtitle_path, 'mpv', subtitle_paths=subtitle_paths, title=title,
                                  default_subtitle_path=default, preferred='mpv')
                    result['requested_player'] = player or 'auto'
                    result['player_fallback_from'] = 'mpc'
                    result['player_fallback_reason'] = 'default_subtitle_unconfirmed'
                    return result
                return {'success':False,'state':'failed','error':{'code':'default_subtitle_unconfirmed',
                        'message':'MPC-HC could not confirm the requested subtitle; the new player was stopped',
                        'available_track_names':control.names[:64], 'native_api_connected':bool(control.player),
                        'native_track_state':control.current}}
    except OSError:
        return {'success':False, 'state':'failed', 'error':{'code':'player_launch_failed','message':'Could not start the selected player'}}
    finally:
        if control:control.close()
    # A launch acknowledgement proves neither playback nor subtitle loading.
    # Do not return/persist signed URLs or the full process command line.
    result = {'success':True, 'state':'submitted', 'player':LABELS[chosen], 'requested_player':player or 'auto',
              'process_id':process.pid, 'evidence_source':'player_process_started', 'playback_confirmed':False,
              'submitted_subtitle_paths':subtitles, 'subtitle_count':len(subtitles),
              'default_subtitle_path':default, 'default_subtitle_confirmed':default_confirmed,
              'media_kind':'https' if media.startswith('https://') else 'local_file'}
    if playlist:result['playlist_file'] = str(playlist)
    if fallback:
        result['player_fallback_from'] = fallback
        result['player_fallback_reason'] = 'subtitle_selection_capability' if fallback in ('vlc','potplayer') and len(subtitles)>1 else 'player_unavailable'
    return result
