"""Existing-transfer inspection must never add or select cloud downloads."""
import json
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0,str(Path(__file__).resolve().parents[1]/'skills/torrentx'))
import execution
import provider_stream
from debrid_providers import ADAPTERS, ProviderError
from test_debrid_providers import FakeHTTP, scenario


class ProviderStreamTests(unittest.TestCase):
    def setUp(self):
        temporary=tempfile.TemporaryDirectory();self.addCleanup(temporary.cleanup)
        environment=patch.dict(os.environ,TORRENTX_CONFIG_DIR=temporary.name)
        environment.start();self.addCleanup(environment.stop)
        self.manager=types.ModuleType('debrid_manager')
        self.manager.load_config=Mock(side_effect=AssertionError('No unrelated configuration access'))
        self.manager.api_request=Mock(side_effect=AssertionError('No cross-provider RD calls'))
        modules=patch.dict(sys.modules,{'debrid_manager':self.manager})
        modules.start();self.addCleanup(modules.stop)

    def adapter(self,service):
        cls,identifier,responses=scenario(service)
        adapter=cls(FakeHTTP(responses))
        # Arrange a previously existing transfer using the offline wire fixture.
        identifier=adapter.add('magnet:?xt=urn:btih:'+'a'*40)
        adapter.http.calls.clear()
        return adapter,str(identifier)

    def test_six_cloud_adapters_catalog_and_resolve_only_selected_existing_file(self):
        for service in ADAPTERS:
            with self.subTest(service=service):
                adapter,identifier=self.adapter(service)
                request={'service':service,'transfer_id':identifier}
                with patch.object(provider_stream,'provider',return_value=adapter):
                    public=execution.execute({'schema_version':1,'operation':'provider_files',**request})
                self.assertEqual(public['state'],'provider_ready',public)
                self.assertEqual(len(public['files']),2)
                self.assertNotIn('https://',json.dumps(public))
                self.assertNotIn('TEST-KEY',json.dumps(public))
                self.assertFalse(public['cloud_download_started'])
                self.assertFalse(public['links_generated'])
                self.assertTrue(all(isinstance(file['id'],str) for file in public['files']))
                self.assertFalse(any('upload' in call[0] or 'create' in call[0] or 'requestdl' in call[0] or 'generate' in call[0] for call in adapter.http.calls))
                adapter,identifier=self.adapter(service)
                with patch.object(provider_stream,'provider',return_value=adapter):
                    resolved=provider_stream.resolve({**request,'file_id':public['files'][0]['id']},self.manager)
                self.assertEqual(resolved['state'],'ready')
                self.assertEqual(resolved['stream']['file_id'],public['files'][0]['id'])
                self.assertEqual(resolved['stream']['size_bytes'],public['files'][0]['size_bytes'])
                self.assertTrue(resolved['url'].startswith('https://cdn.invalid/'))
                self.assertFalse(resolved['cloud_download_started'])

    def test_real_debrid_preserves_selected_link_order_and_never_selects_files(self):
        info={'id':'7','status':'downloaded','hash':'A'*40,'files':[
            {'id':1,'path':'/unselected.mkv','bytes':5,'selected':0},
            {'id':2,'path':'/chosen.mkv','bytes':100,'selected':1}], 'links':['https://real-debrid.com/d/owned']}
        self.manager.api_request=Mock(side_effect=[info,{'download':'https://cdn.invalid/chosen.mkv'}])
        result=provider_stream.resolve({'service':'realdebrid','transfer_id':'7','file_id':'2'},self.manager)
        self.assertEqual(result['state'],'ready')
        self.assertEqual(result['_info_hash_v1'], 'a'*40)
        self.assertNotIn('_info_hash_v1',result['stream'])
        self.assertEqual(self.manager.api_request.call_args_list[1].args,('unrestrict/link',))
        self.assertEqual(self.manager.api_request.call_args_list[1].kwargs['data'],{'link':info['links'][0]})
        self.manager.api_request=Mock(return_value=info)
        with self.assertRaises(ProviderError):
            provider_stream.resolve({'service':'realdebrid','transfer_id':'7','file_id':'1'},self.manager)
        self.assertEqual(self.manager.api_request.call_count,1)

    def test_pending_wrong_file_and_wrong_identity_never_generate_links(self):
        adapter=Mock()
        adapter.status.return_value={'service':'torbox','transfer_id':'7','state':'waiting_provider','files':[]}
        with patch.object(provider_stream,'provider',return_value=adapter):
            result=provider_stream.resolve({'service':'torbox','transfer_id':'7','file_id':'1'},self.manager)
            self.assertEqual(result['state'],'waiting_provider')
            adapter.links.assert_not_called()
            adapter.status.return_value.update(state='provider_ready')
            with self.assertRaises(ProviderError):
                provider_stream.resolve({'service':'torbox','transfer_id':'7','file_id':'1'},self.manager)
            adapter.links.assert_not_called()
        self.manager.api_request=Mock(return_value={'id':'other','status':'downloaded','files':[]})
        with self.assertRaises(ProviderError):
            provider_stream.catalog({'service':'realdebrid','transfer_id':'7'},self.manager)

    def test_exact_torbox_hash_lookup_has_no_add_or_link_side_effect(self):
        adapter,identifier=self.adapter('torbox')
        adapter.http.responses.insert(0,[{'id':identifier,'hash':'A'*40}])
        with patch.object(provider_stream,'provider',return_value=adapter):
            result=provider_stream.catalog({'service':'torbox','info_hash_v1':'a'*40},self.manager)
        self.assertEqual(result['transfer_id'],identifier)
        self.assertFalse(result['links_generated'])
        self.assertEqual(adapter.http.calls[0][0],'/torrents/mylist')
        self.assertEqual(len(adapter.http.calls),2)

    def test_hash_miss_and_duplicates_are_explicit_without_choosing_a_transfer(self):
        for matches,state in [([], 'not_in_library'),([{'id':1,'hash':'a'*40},{'id':2,'hash':'a'*40}], 'needs_transfer_selection')]:
            adapter=Mock();adapter.http.request.return_value=matches
            with patch.object(provider_stream,'provider',return_value=adapter):
                result=provider_stream.catalog({'service':'torbox','info_hash_v1':'a'*40},self.manager)
            self.assertEqual(result['state'],state)
            adapter.status.assert_not_called();adapter.links.assert_not_called();adapter.add.assert_not_called()

    def test_invalid_or_conflicting_fields_are_rejected_before_provider_access(self):
        cases=[{'service':'unknown','transfer_id':'7'}, {'service':'torbox'},
               {'service':'torbox','transfer_id':'../7'},
               {'service':'torbox','transfer_id':'7','info_hash_v1':'a'*40},
               {'service':'realdebrid','info_hash_v1':'a'*40},
               {'service':'torbox','transfer_id':'7','allow_provider_download':True}]
        with patch.object(provider_stream,'provider') as factory:
            for request in cases:
                result=execution.execute({'schema_version':1,'operation':'provider_files',**request})
                self.assertEqual(result['state'],'failed',result)
            factory.assert_not_called()


if __name__=='__main__':unittest.main()
