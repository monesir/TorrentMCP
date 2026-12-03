"""Provider-specific cloud transports. No release choice, playback or polling loops.

Official API references and capability differences: docs/debrid-providers.md.
Signed URLs stay in memory. Provider failures never expose response bodies/keys.
"""
import hashlib
from pathlib import PurePosixPath
from urllib.parse import unquote, urlparse
from runtime_config import config_dir, read_json, write_json

SERVICES = ("realdebrid", "alldebrid", "offcloud", "torbox", "premiumize", "debridlink", "easydebrid")
BASES = {"alldebrid":"https://api.alldebrid.com", "offcloud":"https://offcloud.com/api",
         "torbox":"https://api.torbox.app/v1/api", "premiumize":"https://www.premiumize.me/api",
         "debridlink":"https://debrid-link.com/api/v2", "easydebrid":"https://easydebrid.com/api/v1"}


class ProviderError(RuntimeError):
    pass


def require(value, message="Invalid provider response"):
    if not value:
        raise ProviderError(message)


def https_link(value):
    require(isinstance(value, str), "Provider returned no download link")
    parsed = urlparse(value)
    require(parsed.scheme == "https" and parsed.hostname and not parsed.username and not parsed.password
            and not any(c in value for c in "\r\n\x00"), "Provider returned an invalid HTTPS link")
    return value


def file_entry(identifier, path, size=None, link=None):
    require(isinstance(path, str) and path and not any(c in path for c in "\x00\r\n"))
    result = {"id": str(identifier), "path": path, "size_bytes": size, "selected": True}
    if link is not None:
        result["_link"] = link
    return result


class CloudHTTP:
    def __init__(self, service, key, session=None):
        require(service in BASES, "Unsupported provider")
        require(isinstance(key, str) and key.strip() and not any(c in key for c in "\r\n"), "Provider API key is not configured")
        self.service, self.key = service, key
        # Local subtitle operations import the executor too. Load the HTTP
        # stack only for a configured cloud action, not for every timing edit.
        if session is None:
            import requests
            session = requests.Session()
        self.session = session
        self.session.trust_env = False

    def request(self, path, method="GET", data=None, params=None, json_body=None, multipart=False):
        params = dict(params or {})
        headers = {"Authorization": "Bearer " + self.key, "User-Agent": "torrentx/0.8.7"}
        if self.service == "offcloud":
            params["key"] = self.key
            headers.pop("Authorization")
        try:
            with self.session.request(method, BASES[self.service] + path, headers=headers,
                                      params=params, data=None if multipart else data,
                                      files={k:(None,str(v)) for k,v in (data or {}).items()} if multipart else None,
                                      json=json_body, timeout=(5, 15), allow_redirects=False, stream=True) as response:
                require(200 <= response.status_code < 300,
                        "Provider rate limited the request" if response.status_code == 429 else "Provider HTTP request failed")
                content = bytearray()
                for chunk in response.iter_content(65536):
                    content.extend(chunk)
                    require(len(content) <= 4 * 1024 * 1024, "Provider response exceeded size limit")
                import json
                value = json.loads(content)
        except ProviderError:
            raise
        except Exception:
            raise ProviderError("Provider network or JSON response failed") from None
        require(not isinstance(value, dict) or not (value.get("error") or value.get("not_available")), "Provider rejected the request")
        if self.service == "alldebrid":
            require(isinstance(value, dict) and value.get("status") == "success", "Provider rejected the request")
            return value.get("data", {})
        if self.service in ("torbox", "debridlink"):
            require(isinstance(value, dict) and value.get("success") is True, "Provider rejected the request")
            return value.get("data" if self.service == "torbox" else "value")
        if self.service == "premiumize":
            require(isinstance(value, dict) and value.get("status") == "success", "Provider rejected the request")
        return value


class Provider:
    """Common add/status/link contract; all file selection remains caller-owned."""
    service = None
    cloud_selection = False
    asynchronous = True

    def __init__(self, http):
        self.http = http

    def transfer(self, identifier, status, ready, files=None, **extra):
        require(identifier is not None and str(identifier), "Provider returned no transfer identity")
        files = files or []
        require(len(files) <= 10000, "Provider manifest exceeds limit")
        require(len({f['id'] for f in files}) == len(files), "Provider returned duplicate file identities")
        return {"service":self.service, "transfer_id":str(identifier), "state":"provider_ready" if ready else "waiting_provider",
                "provider_status":status, "files":files, "provider_download_scope":"selected_files" if self.cloud_selection else "whole_torrent",
                "capabilities":{"cloud_file_selection":self.cloud_selection,"asynchronous_transfer":self.asynchronous}, **extra}

    def links(self, identifier, chosen):
        return [{"url":https_link(f.get("_link")),"name":PurePosixPath(f['path']).name} for f in chosen]


class TorBox(Provider):
    service = "torbox"

    def add(self, magnet):
        value = self.http.request("/torrents/createtorrent", "POST", data={"magnet":magnet,"allow_zip":"false"}, multipart=True)
        return value.get("torrent_id")

    def status(self, identifier):
        value = self.http.request("/torrents/mylist", params={"id":identifier,"bypass_cache":"true"})
        if isinstance(value, list):
            matches = [v for v in value if str(v.get("id")) == str(identifier)]
            require(len(matches) == 1, "Provider transfer was not found")
            value = matches[0]
        require(isinstance(value,dict) and str(value.get("id")) == str(identifier), "Provider transfer identity changed")
        status = value.get("download_state")
        require(status not in ("error", "missingFiles", "unknown"), "Cloud transfer failed")
        manifest = value.get("files")
        if manifest is None and value.get("download_finished") is not True:
            manifest = []
        require(isinstance(manifest, list), "Provider manifest unavailable")
        files = [file_entry(f["id"], f["name"], f.get("size")) for f in manifest]
        return self.transfer(identifier, status, value.get("download_finished") is True, files,
                             _info_hash_v1=value.get("hash"))

    def links(self, identifier, chosen):
        return [{"name":PurePosixPath(f['path']).name,"url":https_link(self.http.request("/torrents/requestdl", params={"token":self.http.key,"torrent_id":identifier,"file_id":f['id'],"redirect":"false"}))} for f in chosen]


class AllDebrid(Provider):
    service = "alldebrid"

    def add(self, magnet):
        magnets = self.http.request("/v4/magnet/upload", "POST", data={"magnets[]":magnet}).get("magnets", [])
        require(len(magnets) == 1 and not magnets[0].get("error"), "Provider rejected the magnet")
        return magnets[0].get("id")

    def status(self, identifier):
        value = self.http.request("/v4.1/magnet/status", params={"id":identifier}).get("magnets")
        if isinstance(value,list):
            value = next((v for v in value if str(v.get("id"))==str(identifier)),None)
        require(isinstance(value,dict) and str(value.get("id"))==str(identifier), "Provider transfer was not found")
        code = value.get("statusCode")
        require(isinstance(code,int) and code < 5, "Cloud transfer failed")
        files=[]
        if code == 4:
            magnets = self.http.request("/v4/magnet/files", "POST", data={"id[]":identifier}).get("magnets", [])
            matches=[m for m in magnets if str(m.get('id'))==str(identifier)]
            require(len(matches)==1 and not matches[0].get('error'), "Provider manifest unavailable")
            def walk(nodes, prefix="", depth=0):
                require(depth <= 24 and len(files) <= 10000, "Provider manifest exceeds limit")
                for node in nodes:
                    path=prefix+node['n']
                    if 'e' in node: walk(node['e'],path+'/',depth+1)
                    else: files.append(file_entry(len(files),path,node.get('s'),node.get('l')))
            walk(matches[0].get('files',[]))
        return self.transfer(identifier, value.get("status"), code==4, files)

    def links(self, identifier, chosen):
        return [{"name":PurePosixPath(f['path']).name,"url":https_link(self.http.request('/v4/link/unlock','POST',data={'link':f['_link']}).get('link'))} for f in chosen]


class DebridLink(Provider):
    service="debridlink"

    def add(self, magnet):
        value=self.http.request('/seedbox/add','POST',json_body={'url':magnet})
        return value.get('id')

    def status(self, identifier):
        items=self.http.request('/seedbox/list',params={'ids':identifier})
        require(isinstance(items,list), "Provider manifest unavailable")
        matches=[v for v in items if str(v.get('id'))==str(identifier)]
        require(len(matches)==1, "Provider transfer was not found")
        value=matches[0]
        require(not value.get('error'), "Cloud transfer failed")
        files=[file_entry(f['id'],f['name'],f.get('size'), f.get('downloadUrl') if f.get('downloadPercent')==100 else None) for f in value.get('files',[])]
        return self.transfer(identifier,str(value.get('downloadPercent')),value.get('downloadPercent')==100,files)


class Premiumize(Provider):
    service="premiumize"

    def add(self, magnet):
        return self.http.request('/transfer/create','POST',data={'src':magnet}).get('id')

    def status(self, identifier):
        transfers=self.http.request('/transfer/list').get('transfers',[])
        matches=[v for v in transfers if str(v.get('id'))==str(identifier)]
        require(len(matches)==1, "Provider transfer was not found")
        value=matches[0];status=value.get('status')
        require(status!='error', "Cloud transfer failed")
        ready=status in ('finished','seeding');files=[];visited=set()
        def walk(folder, prefix='', depth=0):
            require(depth<=24 and str(folder) not in visited and len(files)<=10000, "Provider manifest exceeds limit")
            visited.add(str(folder))
            for item in self.http.request('/folder/list',params={'id':folder}).get('content',[]):
                if item.get('type')=='folder':walk(item['id'],prefix+item['name']+'/',depth+1)
                else:files.append(file_entry(item['id'],prefix+item['name'],item.get('size'),item.get('link')))
        if ready:
            if value.get('folder_id'):walk(value['folder_id'])
            elif value.get('file_id'):
                item=self.http.request('/item/details',params={'id':value['file_id']})
                files=[file_entry(value['file_id'],item.get('name',value.get('name')),item.get('size'),item.get('link'))]
            else:raise ProviderError('Provider returned no owned cloud file identity')
        return self.transfer(identifier,status,ready,files)


class Offcloud(Provider):
    service="offcloud"

    def add(self, magnet):
        return self.http.request('/cloud','POST',json_body={'url':magnet}).get('requestId')

    def status(self, identifier):
        value=self.http.request('/cloud/status','POST',json_body={'requestId':identifier})
        value=value['status'] if isinstance(value.get('status'),dict) else value
        require(isinstance(value,dict), "Provider status unavailable")
        status=value.get('status');require(status not in ('error','failed','canceled','cancelled'), "Cloud transfer failed")
        ready=status=='downloaded';files=[]
        if ready:
            manifest=self.http.request('/cloud/explore/'+str(identifier), params={'format':'detailed'})
            if isinstance(manifest,dict):
                entries=manifest.get('files')
                require(isinstance(entries,list), "Provider manifest unavailable")
                files=[file_entry(f['id'],f['path'],f.get('size'),https_link(f.get('url'))) for f in entries]
                return self.transfer(identifier,status,ready,files)
            require(isinstance(manifest,list), "Provider manifest unavailable")
            for index,url in enumerate(manifest):
                parsed=urlparse(https_link(url))
                # The explore endpoint names files relative to this transfer.
                marker='/'+str(identifier)+'/'
                path=unquote(parsed.path.split(marker,1)[1] if marker in parsed.path else parsed.path.rsplit('/',1)[-1])
                files.append(file_entry(index,path,None,url))
        return self.transfer(identifier,status,ready,files)


class EasyDebrid(Provider):
    service="easydebrid"
    asynchronous=False

    def _path(self, identifier):
        import re
        require(isinstance(identifier,str) and re.fullmatch('[a-f0-9]{64}',identifier), "Unknown EasyDebrid source identity")
        return config_dir()/'torrentx-provider-transfers'/'easydebrid'/(identifier+'.json')

    def add(self, magnet):
        identifier=hashlib.sha256(magnet.encode('utf-8')).hexdigest()
        write_json(self._path(identifier),{'source':magnet})
        return identifier

    def source(self, identifier):
        value=read_json(self._path(identifier)).get('source')
        require(isinstance(value,str) and value.startswith('magnet:?'), "Unknown EasyDebrid source identity")
        return value

    def status(self, identifier):
        items=self.http.request('/link/lookupdetails','POST',json_body={'urls':[self.source(identifier)]}).get('result',[])
        require(len(items)==1, "Provider cache response unavailable")
        value=items[0];ready=value.get('cached') is True
        files=[file_entry(index, str(PurePosixPath(f.get('folder') or '')/f['name']),f.get('size')) for index,f in enumerate(value.get('files',[]))] if ready else []
        return self.transfer(identifier,'cached' if ready else 'not_cached',ready,files, **({} if ready else {'state':'cache_miss'}))

    def links(self, identifier, chosen):
        files=self.http.request('/link/generate','POST',json_body={'url':self.source(identifier)}).get('files',[])
        paths={str(PurePosixPath(*(f.get('directory') or []))/f['filename']):f for f in files}
        require(len(paths)==len(files), "Provider returned ambiguous paths")
        result=[]
        for chosen_file in chosen:
            require(chosen_file['path'] in paths, "Provider file identity changed")
            actual=paths[chosen_file['path']]
            require(chosen_file.get('size_bytes') in (None,actual.get('size')), "Provider file size changed")
            result.append({'url':https_link(actual.get('url')),'name':PurePosixPath(chosen_file['path']).name})
        return result


ADAPTERS={cls.service:cls for cls in (TorBox, AllDebrid, Premiumize, DebridLink, Offcloud, EasyDebrid)}


def provider(service, manager):
    require(service in ADAPTERS, 'Unsupported cloud provider')
    key=manager.load_config().get('services',{}).get(service,{}).get('api_key')
    return ADAPTERS[service](CloudHTTP(service,key))


def public_transfer(transfer):
    return {**{k:v for k,v in transfer.items() if not k.startswith('_')},
            'files':[{k:v for k,v in f.items() if not k.startswith('_')} for f in transfer.get('files',[])]}
