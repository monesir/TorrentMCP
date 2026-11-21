"""Offline provider wire-contract and download lifecycle regression tests."""
import json
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'skills/torrentx'))
import debrid_providers as providers
import download_execution
import execution


class FakeHTTP:
    key='TEST-KEY-DO-NOT-EXPOSE'
    def __init__(self, responses):self.responses=list(responses);self.calls=[]
    def request(self,path,method='GET',**options):
        self.calls.append((path,method,options))
        if not self.responses:raise AssertionError('Unexpected API request: '+path)
        return self.responses.pop(0)


def scenario(service, ready=True):
    files=[{'id':1,'name':'Season/E01.mkv','size':100},{'id':2,'name':'Season/E02.mkv','size':200}]
    links=['https://cdn.invalid/E01.mkv','https://cdn.invalid/E02.mkv']
    if service=='torbox':
        status={'id':7,'download_state':'completed','download_finished':ready,'files':files}
        return providers.TorBox,7,[{'torrent_id':7},status]+([links[0]] if ready else [])
    if service=='alldebrid':
        status={'magnets':{'id':7,'statusCode':4 if ready else 1,'status':'Ready' if ready else 'Downloading'}}
        manifest={'magnets':[{'id':7,'files':[{'n':'Season','e':[{'n':'E01.mkv','s':100,'l':'https://alldebrid.com/f/first'},{'n':'E02.mkv','s':200,'l':'https://alldebrid.com/f/second'}]}]}]}
        return providers.AllDebrid,7,[{'magnets':[{'id':7}]},status]+([manifest,{'link':links[0]}] if ready else [])
    if service=='debridlink':
        return providers.DebridLink,'owned',[{'id':'owned'},[{'id':'owned','downloadPercent':100 if ready else 12,'files':[{**f,'downloadPercent':100 if ready else 12,'downloadUrl':links[i]} for i,f in enumerate(files)]}]]
    if service=='premiumize':
        return providers.Premiumize,'owned',[{'id':'owned'},{'transfers':[{'id':'owned','status':'finished' if ready else 'running','folder_id':'season'}]}]+([{'content':[{'id':f['id'],'name':f['name'],'type':'file','size':f['size'],'link':links[i]} for i,f in enumerate(files)]}] if ready else [])
    if service=='offcloud':
        return providers.Offcloud,'owned',[{'requestId':'owned'},{'status':{'status':'downloaded' if ready else 'downloading'}}]+([['https://cdn.invalid/owned/Season/E01.mkv','https://cdn.invalid/owned/Season/E02.mkv']] if ready else [])
    if service=='easydebrid':
        return providers.EasyDebrid,None,[{'result':[{'cached':ready,'files':[{'folder':'Season','name':'E01.mkv','size':100},{'folder':'Season','name':'E02.mkv','size':200}]}]}]+([{'files':[{'filename':'E01.mkv','directory':['Season'],'size':100,'url':links[0]},{'filename':'E02.mkv','directory':['Season'],'size':200,'url':links[1]}]}] if ready else [])
    raise AssertionError(service)


class ProviderLifecycleTests(unittest.TestCase):
    def setUp(self):
        self.directory=tempfile.TemporaryDirectory();self.addCleanup(self.directory.cleanup)
        setting=patch.dict(os.environ,{'TORRENTX_CONFIG_DIR':self.directory.name});setting.start();self.addCleanup(setting.stop)
        self.manager=types.ModuleType('debrid_manager')
        self.manager.load_config=Mock(return_value={'default_service':'none','default_downloader':'aria2'})
        self.manager.send_to_downloader=Mock(return_value={'success':True,'downloader':'aria2'})
        self.manager.api_request=Mock(side_effect=AssertionError('Real-Debrid must not receive another provider ID'))
        modules=patch.dict(sys.modules,{'debrid_manager':self.manager});modules.start();self.addCleanup(modules.stop)

    def request(self,service,**extra):
        return {'schema_version':1,'operation':'download','reference':{'kind':'magnet','uri':'magnet:?xt=urn:btih:'+'a'*40},'download':{'service':service},'selection':{'paths':['Season/E01.mkv']},**extra}

    def test_six_additional_providers_add_read_select_resolve_and_submit_exact_file(self):
        for service in providers.ADAPTERS:
            with self.subTest(service=service):
                cls,identifier,responses=scenario(service);http=FakeHTTP(responses);adapter=cls(http)
                self.manager.send_to_downloader.reset_mock()
                with patch.object(download_execution,'provider',return_value=adapter):
                    result=execution.execute(self.request(service))
                self.assertEqual(result['state'],'submitted',result)
                self.assertEqual(result['service'],service)
                self.assertFalse(result['completion_confirmed'])
                self.manager.send_to_downloader.assert_called_once_with('https://cdn.invalid/owned/Season/E01.mkv' if service=='offcloud' else 'https://cdn.invalid/E01.mkv',downloader='aria2',output_dir=None,file_name='E01.mkv')
                self.assertNotIn('TEST-KEY',json.dumps(result))
                self.assertNotIn('https://',json.dumps(result))
                self.assertEqual(http.responses,[])
                expected_path={'torbox':'/torrents/createtorrent','alldebrid':'/v4/magnet/upload','premiumize':'/transfer/create','debridlink':'/seedbox/add','offcloud':'/cloud','easydebrid':'/link/lookupdetails'}[service]
                self.assertEqual(http.calls[0][0],expected_path)
                self.assertEqual(http.calls[0][1],'POST')
                options=http.calls[0][2]
                if service in ('debridlink','offcloud','easydebrid'):self.assertIn('json_body',options)
                if service=='torbox':self.assertTrue(options['multipart'])
                if service=='alldebrid':self.assertIn('magnets[]',options['data'])
                if service=='premiumize':self.assertIn('src',options['data'])

    def test_waiting_or_cache_miss_never_launches_a_local_download(self):
        for service in providers.ADAPTERS:
            with self.subTest(service=service):
                cls,identifier,responses=scenario(service,False);adapter=cls(FakeHTTP(responses))
                with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute(self.request(service))
                self.assertEqual(result['state'],'cache_miss' if service=='easydebrid' else 'waiting_provider',result)
                self.manager.send_to_downloader.assert_not_called()

    def test_status_uses_recorded_provider_and_never_creates_or_downloads(self):
        cls,_,responses=scenario('torbox',False);adapter=cls(FakeHTTP(responses))
        with patch.object(download_execution,'provider',return_value=adapter):submitted=execution.execute(self.request('torbox'))
        cls,_,responses=scenario('torbox',True);http=FakeHTTP(responses[1:2]);adapter=cls(http)
        with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute({'schema_version':1,'operation':'status','job_id':submitted['job_id']})
        self.assertEqual(result['state'],'provider_ready',result)
        self.assertEqual([c[0] for c in http.calls],['/torrents/mylist'])
        self.manager.api_request.assert_not_called();self.manager.send_to_downloader.assert_not_called()

    def test_provider_transfer_cannot_silently_change_provider(self):
        value=self.request('torbox',reference={'kind':'provider_transfer','service':'premiumize','id':'owned'})
        result=execution.execute(value);self.assertEqual(result['state'],'failed')
        self.manager.api_request.assert_not_called();self.manager.send_to_downloader.assert_not_called()

    def test_resume_existing_transfer_does_not_add_another_torrent(self):
        cls,_,responses=scenario('torbox');http=FakeHTTP(responses[1:]);adapter=cls(http)
        value=self.request('torbox',reference={'kind':'provider_transfer','service':'torbox','id':'7'})
        with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute(value)
        self.assertEqual(result['state'],'submitted',result)
        self.assertNotIn('/torrents/createtorrent',[c[0] for c in http.calls])

    def test_ambiguous_file_choice_never_requests_links_or_launches(self):
        cls,_,responses=scenario('torbox');http=FakeHTTP(responses[:2]);adapter=cls(http)
        value=self.request('torbox');value.pop('selection')
        with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute(value)
        self.assertEqual(result['state'],'needs_selection',result)
        self.manager.send_to_downloader.assert_not_called();self.assertEqual(len(http.calls),2)

    def test_status_failure_after_add_preserves_transfer_identity(self):
        adapter=Mock();adapter.add.return_value=7
        adapter.status.side_effect=providers.ProviderError('Provider HTTP request failed')
        with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute(self.request('torbox'))
        self.assertEqual(result['state'],'failed')
        self.assertEqual(result['service'],'torbox');self.assertEqual(result['transfer_id'],'7')
        self.manager.send_to_downloader.assert_not_called()

    def test_offcloud_detailed_file_manifest_preserves_paths(self):
        http=FakeHTTP([{'status':{'status':'downloaded'}},{'files':[{'id':'file1','path':'Season/E01.mkv','size':100,'url':'https://cdn.invalid/a'}]}])
        result=providers.Offcloud(http).status('owned')
        self.assertEqual(result['files'][0]['id'],'file1')
        self.assertEqual(result['files'][0]['path'],'Season/E01.mkv')
        self.assertEqual(http.calls[1][2]['params'],{'format':'detailed'})

    def test_torbox_state_label_alone_does_not_mean_download_finished(self):
        http=FakeHTTP([{'id':7,'download_state':'completed','download_finished':False,'files':[]}])
        result=providers.TorBox(http).status('7');self.assertEqual(result['state'],'waiting_provider')

    def test_torbox_pending_metadata_accepts_null_files(self):
        value={'id':7,'download_state':'metaDL','download_finished':False,'files':None}
        result=providers.TorBox(FakeHTTP([value])).status('7')
        self.assertEqual(result['state'],'waiting_provider')
        self.assertEqual(result['files'],[])
        value['download_finished']=True
        with self.assertRaises(providers.ProviderError):
            providers.TorBox(FakeHTTP([value])).status('7')

    def test_torbox_response_for_another_torrent_is_rejected(self):
        with self.assertRaises(providers.ProviderError):providers.TorBox(FakeHTTP([{'id':8}])).status('7')

    def test_unknown_transfer_is_not_the_latest_unrelated_transfer(self):
        with self.assertRaises(providers.ProviderError):providers.Premiumize(FakeHTTP([{'transfers':[{'id':'other'}]}])).status('owned')

    def test_premiumize_recurses_only_into_target_folder(self):
        http=FakeHTTP([{'transfers':[{'id':'owned','status':'finished','folder_id':'top'}]}, {'content':[{'id':'child','name':'Season','type':'folder'}]}, {'content':[{'id':'file','name':'E01.mkv','size':1,'type':'file','link':'https://cdn.invalid/e'}]}])
        result=providers.Premiumize(http).status('owned')
        self.assertEqual(result['files'][0]['path'],'Season/E01.mkv')
        self.assertEqual([c[2].get('params') for c in http.calls[1:]],[{'id':'top'},{'id':'child'}])

    def test_easydebrid_generation_checks_file_identity_again(self):
        cls,_,responses=scenario('easydebrid');responses[-1]['files'][0]['size']=999;adapter=cls(FakeHTTP(responses))
        with patch.object(download_execution,'provider',return_value=adapter):result=execution.execute(self.request('easydebrid'))
        self.assertEqual(result['state'],'failed',result);self.manager.send_to_downloader.assert_not_called()

    def test_missing_credentials_fail_before_network(self):
        for service in providers.ADAPTERS:
            with self.subTest(service=service),patch.object(providers.requests,'Session') as session:
                result=execution.execute(self.request(service));self.assertEqual(result['state'],'failed',result);session.assert_not_called()


class Response:
    def __init__(self,data,status=200):self.data=data;self.status_code=status
    def __enter__(self):return self
    def __exit__(self,*_):pass
    def iter_content(self,_):yield self.data if isinstance(self.data,bytes) else json.dumps(self.data).encode()


class TransportTests(unittest.TestCase):
    def test_wire_envelopes_and_authentication_are_provider_specific(self):
        cases={'torbox':({'success':True,'data':{'id':1}},{'id':1}), 'alldebrid':({'status':'success','data':{'id':1}},{'id':1}), 'debridlink':({'success':True,'value':{'id':1}},{'id':1}), 'premiumize':({'status':'success','id':1},{'status':'success','id':1}), 'offcloud':({'id':1},{'id':1}), 'easydebrid':({'files':[]},{'files':[]})}
        for service,(raw,expected) in cases.items():
            with self.subTest(service=service):
                session=Mock();session.request.return_value=Response(raw);http=providers.CloudHTTP(service,'PRIVATE',session)
                self.assertEqual(http.request('/chosen'),expected)
                args,kwargs=session.request.call_args
                self.assertEqual(args[1],providers.BASES[service]+'/chosen')
                self.assertFalse(kwargs['allow_redirects'])
                if service=='offcloud':self.assertEqual(kwargs['params']['key'],'PRIVATE')
                else:self.assertEqual(kwargs['headers']['Authorization'],'Bearer PRIVATE')

    def test_failures_never_expose_credentials_or_third_party_error_body(self):
        for raw,status in [({'success':False,'error':'PRIVATE'},200),({'detail':'PRIVATE'},429),(b'PRIVATE malformed',200),(b'x'*(4*1024*1024+1),200)]:
            session=Mock();session.request.return_value=Response(raw,status);http=providers.CloudHTTP('torbox','PRIVATE',session)
            with self.assertRaises(providers.ProviderError) as error:http.request('/chosen')
            self.assertNotIn('PRIVATE',str(error.exception))

    def test_unsigned_or_credential_in_url_is_not_accepted_as_download(self):
        for url in ['http://cdn.invalid/a','https://secret:password@cdn.invalid/a','file:///C:/x','https://cdn.invalid/a\nInjected']:
            with self.subTest(url=url),self.assertRaises(providers.ProviderError):providers.https_link(url)


if __name__=='__main__':unittest.main()
