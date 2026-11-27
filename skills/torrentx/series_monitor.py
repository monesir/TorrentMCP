import os
import sys
import json
import re
import urllib.request
import urllib.parse
import subprocess
from datetime import datetime
from functools import wraps
from pathlib import Path
from execution_lock import locked
from runtime_config import config_dir, read_json, write_json

try:
    sys.stdout.reconfigure(encoding='utf-8', errors='replace')
except Exception:
    pass

CONFIG_PATH = str(config_dir() / "tracked_series.json")
RETRY_STATES = {'failed', 'needs_verification', 'partial', 'insufficient_space', 'sidecar_saved', 'watcher_unavailable'}
QBITTORRENT_PATH = r"C:\Program Files\qBittorrent\qbittorrent.exe"

def load_config():
    if Path(CONFIG_PATH).is_file():
        cfg = read_json(CONFIG_PATH)
        if not isinstance(cfg, dict) or not isinstance(cfg.get('tracked_shows', []), list) or not isinstance(cfg.get('private_trackers', []), list):
            raise ValueError('Invalid tracking configuration; original preserved')
        cfg.setdefault('tracked_shows', [])
        cfg.setdefault('private_trackers', [])
        return cfg
    return {'tracked_shows': [], 'private_trackers': [],
            'download_dir': str(Path.home() / 'Downloads' / 'Series'),
            'default_quality': '1080p', 'default_source': 'debrid'}


def save_config(cfg):
    write_json(CONFIG_PATH, cfg)


def locked_update(function):
    @wraps(function)
    def update(*args, **kwargs):
        with locked(Path(CONFIG_PATH).with_suffix('.lock')):
            return function(*args, **kwargs)
    return update


def get_tvmaze_schedule(title):
    """Fetches air day, time, and episode info from TVmaze public API without any key."""
    url = f"https://api.tvmaze.com/singlesearch/shows?{urllib.parse.urlencode({'q': title, 'embed': 'episodes'})}"
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    try:
        with urllib.request.urlopen(req, timeout=12) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            schedule = data.get("schedule", {})
            episodes = data.get("_embedded", {}).get("episodes", [])
            latest_ep = episodes[-1] if episodes else None
            
            return {
                "name": data.get("name"),
                "status": data.get("status"),
                "air_days": schedule.get("days", []),
                "air_time": schedule.get("time", ""),
                "latest_season": latest_ep.get("season") if latest_ep else 1,
                "latest_episode": latest_ep.get("number") if latest_ep else 1,
                "latest_airdate": latest_ep.get("airdate") if latest_ep else None
            }
    except Exception:
        return None

@locked_update
def add_tracked_show(title, season=None, current_episode=0, source_type="debrid", tracker_name=None, air_day=None, release_window=None, quality="4k web-dl", episodes_per_drop=1):
    """
    Adds a new show to weekly automatic tracker:
    - source_type: 'debrid' (Aria2 + RD) or 'private' (qBittorrent + Seeding, NO Debrid)
    - quality: e.g. '4k web-dl', '1080p web-dl', 'remux'
    - episodes_per_drop: number of episodes released simultaneously (e.g. 2 for VisionQuest)
    """
    cfg = load_config()
    source_type = source_type.lower()
    
    # Identity and season are supplied by the agent; registration does not
    # resolve the title again or silently choose a different current season.
    if not isinstance(title, str) or not title.strip():
        raise ValueError('Supply the agent-selected show title')
    if season is not None and (type(season) is not int or season < 0):
        raise ValueError('season must be a nonnegative integer')
    if type(current_episode) is not int or current_episode < 0:
        raise ValueError('current_episode must be a nonnegative integer')
    if type(episodes_per_drop) is not int or not 1 <= episodes_per_drop <= 50:
        raise ValueError('episodes_per_drop must be 1..50')
    if source_type not in ('debrid', 'public', 'private', 'private_tracker'):
        raise ValueError('Unsupported source policy')
    sched = None
    clean_title = sched["name"] if sched else title.strip()
    detected_day = sched["air_days"][0] if sched and sched.get("air_days") else (air_day or "Weekly")
    target_season = season if season is not None else 1
    
    # Check if already tracked
    for s in cfg.get("tracked_shows", []):
        if s.get("title", "").lower() == clean_title.lower() and s.get("season") == target_season:
            s["source_type"] = source_type
            s["tracker_name"] = tracker_name
            s["quality"] = quality
            s["episodes_per_drop"] = episodes_per_drop
            if release_window:
                s["release_window"] = release_window
            save_config(cfg)
            return {"success": True, "message": f"Updated existing show: {clean_title} S{target_season}", "show": s}

    show_entry = {
        "title": clean_title,
        "season": int(target_season),
        "last_downloaded_episode": int(current_episode),
        "next_expected_episode": int(current_episode) + 1,
        "episodes_per_drop": int(episodes_per_drop),
        "quality": quality,
        "air_day": detected_day,
        "release_window": release_window or "14:00 - 18:00",
        "source_type": source_type,
        "tracker_name": tracker_name if source_type in ("private", "private_tracker") else None,
        "active": True,
        "created_at": datetime.now().strftime("%Y-%m-%d %H:%M")
    }
    
    cfg["tracked_shows"].append(show_entry)
    save_config(cfg)
    return {"success": True, "message": f"Successfully tracked: {clean_title} S{target_season} ({quality})", "show": show_entry}

@locked_update
def add_private_tracker(name, rss_url=None, passkey=None, base_url=None):
    """Registers a private tracker. Never routes through Debrid services to protect user ratio and passkey."""
    cfg = load_config()
    clean_name = name.strip()
    
    tracker_entry = {
        "name": clean_name,
        "rss_url": rss_url.strip() if rss_url else "",
        "passkey": passkey.strip() if passkey else "",
        "base_url": base_url.strip() if base_url else "",
        "client": "qbittorrent",
        "seeding_required": True,
        "use_debrid": False # Strictly forbidden for private trackers
    }
    
    cfg["private_trackers"] = [t for t in cfg.get("private_trackers", []) if t.get("name").lower() != clean_name.lower()]
    cfg["private_trackers"].append(tracker_entry)
    save_config(cfg)
    return {"success": True, "message": f"Private tracker '{clean_name}' registered. Mode: Direct qBittorrent seeding (No Debrid)."}

def list_tracked():
    cfg = load_config()
    return {
        "total_shows": len(cfg.get("tracked_shows", [])),
        "tracked_shows": cfg.get("tracked_shows", []),
        "private_trackers": cfg.get("private_trackers", [])
    }

def _job(identifier, operation):
    if not isinstance(identifier, str) or not re.fullmatch(r'[a-f0-9]{32}', identifier):
        raise ValueError('Supply an existing execution job ID')
    record = read_json(config_dir() / 'torrentx-execution' / (identifier + '.json'))
    if not isinstance(record, dict) or record.get('operation') != operation or not isinstance(record.get('result'), dict):
        raise ValueError('Execution record does not match the required operation')
    return record['result']


@locked_update
def record_submission(title, season, episode, download_job_id, watch_job_id, replace_failed=False):
    return _record_submission(title, season, episode, download_job_id, watch_job_id, replace_failed)


def _record_submission(title, season, episode, download_job_id, watch_job_id, replace_failed):
    cfg = load_config()
    shows = [show for show in cfg.get('tracked_shows', [])
             if show.get('title', '').casefold() == title.strip().casefold() and show.get('season') == season]
    if len(shows) != 1:
        raise ValueError('Choose exactly one registered show and season')
    show = shows[0]
    first = int(show.get('last_downloaded_episode', 0)) + 1
    count = int(show.get('episodes_per_drop', 1))
    if type(replace_failed) is not bool or type(episode) is not int or not first <= episode < first + count or episode in show.get('completed_episodes', []):
        raise ValueError('Episode is outside the currently requested release range')
    download = _job(download_job_id, 'download')
    watch = _job(watch_job_id, 'download_watch')
    if download.get('state') not in ('submitted', 'partial') or watch.get('download_job_id') != download_job_id:
        raise ValueError('Watcher must belong to the acknowledged selected download')
    pending = show.setdefault('pending_downloads', [])
    existing = next((item for item in pending if item['episode'] == episode), None)
    entry = {'episode': episode, 'download_job_id': download_job_id, 'watch_job_id': watch_job_id}
    if existing == entry:
        return {'state': 'already_recorded', **entry}
    if existing:
        try:
            previous_state = _job(existing['watch_job_id'], 'download_watch').get('state')
        except (OSError, ValueError):
            previous_state = 'watcher_unavailable'
        if not replace_failed or previous_state not in RETRY_STATES:
            raise ValueError('A pending download already exists; explicitly replace only a failed or unavailable watcher')
        pending.remove(existing)
    pending.append(entry)
    show['last_submitted_episode'] = episode
    save_config(cfg)
    return {'state': 'waiting_download', **entry, 'completion_confirmed': False}


def _refresh_progress(show):
    completed = set(show.get('completed_episodes', []))
    pending = []
    states = []
    for entry in show.get('pending_downloads', []):
        try:
            watch = _job(entry['watch_job_id'], 'download_watch')
            if watch.get('download_job_id') != entry['download_job_id']:
                raise ValueError('Watcher identity changed')
            state = watch.get('state')
            confirmed = state == 'completed' and watch.get('completion_confirmed') is True
        except (OSError, ValueError):
            state, confirmed = 'watcher_unavailable', False
        states.append({'episode': entry['episode'], 'state': state, 'completion_confirmed': confirmed,
                       'download_job_id': entry['download_job_id'], 'watch_job_id': entry['watch_job_id']})
        if confirmed:
            completed.add(entry['episode'])
        else:
            pending.append(entry)
    last = int(show.get('last_downloaded_episode', 0))
    while last + 1 in completed:
        last += 1
        completed.remove(last)
    show.update(last_downloaded_episode=last, next_expected_episode=last+1,
                completed_episodes=sorted(episode for episode in completed if episode > last),
                pending_downloads=pending)
    return states


def manage(request):
    if request["action"] == "record" and "watch_job_id" not in request:
        from execution import status
        download = _job(request["download_job_id"], "download")
        if not download.get("remote_host"):
            raise ValueError("Local downloads require a matching watch_job_id")
        completed = status({"job_id": request["download_job_id"]})
        if completed.get("state") != "completed" or completed.get("completion_confirmed") is not True:
            raise ValueError("Remote download completion has not been confirmed")
        return _record_remote_progress(request)
    return _manage(request)


@locked_update
def _record_remote_progress(request):
    config = load_config()
    matches = [item for item in config["tracked_shows"]
               if item.get("title", "").strip().casefold() == request["title"].strip().casefold()
               and item.get("season") == request["season"]]
    if len(matches) != 1:
        raise ValueError("Choose exactly one registered show and season")
    show = matches[0]
    episode = request["episode"]
    first = int(show.get("last_downloaded_episode", 0)) + 1
    if episode < first or episode in show.get("completed_episodes", []):
        return {"state": "already_recorded", "episode": episode}
    if episode >= first + int(show.get("episodes_per_drop", 1)):
        raise ValueError("Episode is outside the currently requested release range")
    if any(item["episode"] == episode for item in show.get("pending_downloads", [])):
        raise ValueError("An existing watcher already tracks this episode")
    job_id = request["download_job_id"]
    if any(job_id in item.get("remote_episode_jobs", {}).values() for item in config["tracked_shows"]):
        raise ValueError("This remote download already supports another recorded episode")
    show.setdefault("remote_episode_jobs", {})[str(episode)] = job_id
    show.setdefault("completed_episodes", []).append(episode)
    _refresh_progress(show)
    save_config(config)
    return {"state": "completed", "episode": episode,
            "next_expected_episode": show["next_expected_episode"], "completion_confirmed": True}


@locked_update
def _manage(request):
    """Mutate one exact title and season while preserving tracker credentials."""
    action = request["action"]
    title = request["title"].strip()
    season = request["season"]
    if action == "record":
        # record_submission also has a public, independently locked entry point.
        return _record_submission(title, season, request["episode"], request["download_job_id"],
                                  request["watch_job_id"], request.get("replace_failed", False))
    config = load_config()
    matches = [item for item in config["tracked_shows"]
               if item.get("title", "").strip().casefold() == title.casefold() and item.get("season") == season]
    if len(matches) > 1 or (action == "add" and matches) or (action != "add" and not matches):
        raise ValueError("Select one existing follow-up, or add a title and season that are not tracked")
    if action == "add":
        last = request.get("current_episode", 0)
        show = {"title": title, "season": season, "active": True,
                "last_downloaded_episode": last, "next_expected_episode": last + 1,
                "episodes_per_drop": 1, "source_type": "debrid"}
        config["tracked_shows"].append(show)
    else:
        show = matches[0]
    if action in ("add", "update"):
        for key in ("quality", "source_type", "tracker_name", "episodes_per_drop", "air_day", "release_window"):
            if key in request:
                show[key] = request[key]
        if show.get("source_type") not in ("private", "private_tracker"):
            show.pop("tracker_name", None)
    elif action in ("pause", "resume"):
        show["active"] = action == "resume"
    elif action == "refresh":
        _refresh_progress(show)
    save_config(config)
    return {"state": "completed", "action": action,
            "show": {key: show[key] for key in ("title", "season", "active", "last_downloaded_episode",
                     "next_expected_episode", "episodes_per_drop", "quality", "source_type") if key in show}}


def process_show_episode(show_entry):
    """Plan the next agent request; never choose or download a release here."""
    season = show_entry.get('season', 1)
    first = int(show_entry.get('last_downloaded_episode', 0)) + 1
    pending = {entry['episode'] for entry in show_entry.get('pending_downloads', [])}
    completed = set(show_entry.get('completed_episodes', []))
    episodes = [episode for episode in range(first, first + int(show_entry.get('episodes_per_drop', 1)))
                if episode not in pending and episode not in completed]
    private = show_entry.get('source_type') in ('private', 'private_tracker')
    return {'state': 'needs_agent_decision' if episodes else 'waiting_download',
            'show': show_entry['title'], 'season': season, 'episodes': episodes,
            'query': show_entry['title'] + f' S{season:02d}E{first:02d}',
            'quality_request': show_entry.get('quality'),
            'source_policy': {'private_tracker': private, 'tracker_name': show_entry.get('tracker_name'),
                              'use_debrid': False if private else 'agent_selected', 'keep_seeding': private},
            'pending_downloads': show_entry.get('pending_downloads', []),
            'message': 'The agent researches, searches and selects the release and exact files. Record the acknowledged download and its completion watcher; submission alone does not advance progress.'}


@locked_update
def check_all_tracked():
    cfg = load_config()
    results = []
    for show in cfg.get('tracked_shows', []):
        if show.get('active', True):
            states = _refresh_progress(show)
            result = process_show_episode(show)
            result['watchers'] = states
            result['retryable_episodes'] = [item['episode'] for item in states if item['state'] in RETRY_STATES]
            if result['retryable_episodes']:
                result['state'] = 'needs_agent_decision'
            results.append(result)
    save_config(cfg)
    return {'state': 'completed', 'total_shows': len(results), 'results': results,
            'search_performed': False, 'download_submitted': False}


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print("Usage:")
        print("  python series_monitor.py add <title> [season] [current_ep] [debrid|private] [tracker_name] [window]")
        print("  python series_monitor.py add-tracker <name> <rss_url> [passkey]")
        print("  python series_monitor.py list")
        print("  python series_monitor.py check")
        print("  python series_monitor.py record <title> <season> <episode> <download_job_id> <watch_job_id>")
        sys.exit(1)
        
    action = sys.argv[1].lower()
    if action == "add" and len(sys.argv) >= 3:
        tit = sys.argv[2]
        s_num = int(sys.argv[3]) if len(sys.argv) > 3 and sys.argv[3] != "none" else None
        c_ep = int(sys.argv[4]) if len(sys.argv) > 4 else 0
        src = sys.argv[5] if len(sys.argv) > 5 else "debrid"
        t_name = sys.argv[6] if len(sys.argv) > 6 and sys.argv[6] != "none" else None
        win = sys.argv[7] if len(sys.argv) > 7 else "14:00 - 18:00"
        res = add_tracked_show(tit, season=s_num, current_episode=c_ep, source_type=src, tracker_name=t_name, release_window=win)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "add-tracker" and len(sys.argv) >= 4:
        tname = sys.argv[2]
        rurl = sys.argv[3]
        pkey = sys.argv[4] if len(sys.argv) > 4 else None
        res = add_private_tracker(tname, rss_url=rurl, passkey=pkey)
        print(json.dumps(res, indent=2, ensure_ascii=False))
        
    elif action == "list":
        print(json.dumps(list_tracked(), indent=2, ensure_ascii=False))
        
    elif action == "record" and (len(sys.argv) == 7 or (len(sys.argv) == 8 and sys.argv[7] == "--replace-failed")):
        res = record_submission(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5], sys.argv[6], replace_failed=len(sys.argv) == 8)
        print(json.dumps(res, indent=2, ensure_ascii=False))

    elif action == "check":
        res = check_all_tracked()
        print(json.dumps(res, indent=2, ensure_ascii=False))
    else:
        print("Invalid command")
