"""Paired local MCP overhead benchmark; no external requests or user-file changes.

Supply two portable bundles and a NEW output directory. Uses controlled subtitles
and job receipts, alternating order. Verifies fresh status reads, protocol parity,
Python-independent completed status and preservation of the provider refresh path.
"""
import argparse
from pathlib import Path
import hashlib
import importlib.util
import json
import os
import statistics
import subprocess
import time


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--before-bundle',type=Path,required=True)
    parser.add_argument('--after-bundle',type=Path,required=True)
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--repeats',type=int,default=7,choices=range(1,32))
    parser.add_argument('--boot-repeats',type=int,default=5,choices=range(1,32))
    args=parser.parse_args()
    BASELINE=args.before_bundle.resolve();CURRENT=args.after_bundle.resolve();OUT=args.output.resolve();OUT.mkdir(parents=True,exist_ok=False)
    SOURCE=Path(__file__).resolve().parent
    after_sha256=hashlib.sha256((CURRENT/'torrentx.exe').read_bytes()).hexdigest()
    spec=importlib.util.spec_from_file_location('benchmark',SOURCE/'benchmark-subtitle-paths.py')
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
    profile=OUT/'profile';records=profile/'torrentx-execution';records.mkdir(parents=True)
    identifier='a'*32
    def store(value):
        path=records/(identifier+'.json');temporary=path.with_suffix('.tmp')
        temporary.write_text(json.dumps({'operation':'download_watch','result':value},ensure_ascii=False),encoding='utf-8')
        os.replace(temporary,path)
    store({'state':'completed','completion_confirmed':True,'bytes':123,'details':{'label':'اختبار'}})
    environment=dict(os.environ,TORRENTX_CONFIG_DIR=str(profile))
    rows=[];boot=[];clients={};services=[]
    def start(bundle,path):
        path.mkdir(exist_ok=False)
        client=module.Mcp(bundle,path,environment)
        services.append(client)
        client.request('initialize',{'protocolVersion':'2025-06-18','capabilities':{},'clientInfo':{'name':'project-overhead-audit','version':'1'}})
        tools=client.request('tools/list',{})['tools']
        names={tool['name'] for tool in tools}
        assert len(names)==len(tools) and {'search','execution_status','subtitle_shift','subtitle_sync','compare_subtitles'}<=names
        return client,tools
    try:
        for repeat in range(args.boot_repeats):
            order=('before','after') if repeat%2==0 else ('after','before')
            for version in order:
                begin=time.perf_counter();client,tools=start(BASELINE if version=='before' else CURRENT,OUT/f'boot-{repeat}-{version}')
                elapsed=time.perf_counter()-begin
                assert client.close()==0
                boot.append({'version':version,'repeat':repeat+1,'seconds':round(elapsed,6)})
        for version,bundle in [('before',BASELINE),('after',CURRENT)]:
            clients[version],_=start(bundle,OUT/('active-'+version))
        def stamp(value):
            ms=round(value*1000);h,ms=divmod(ms,3600000);m,ms=divmod(ms,60000);s,ms=divmod(ms,1000)
            return f'{h:02}:{m:02}:{s:02},{ms:03}'
        def subtitle(path,scale=1,offset=0,broken=False):
            lines=[]
            for i in range(48):
                a=10+i*8.13+(i*i%11)*.037;b=a+1.23+(i%3)*.17;text='مرحبا'
                if broken:text=text.encode('utf-8').decode('cp1252')
                lines.append(f'{i+1}\n{stamp(a*scale+offset)} --> {stamp(b*scale+offset)}\n{text}')
            path.write_text('\n\n'.join(lines)+'\n',encoding='utf-8')
        reference=OUT/'reference.srt';delayed=OUT/'delayed.srt';fps=OUT/'fps.srt';broken=OUT/'broken.srt'
        subtitle(reference);subtitle(delayed,offset=7.3);subtitle(fps,24/25,7.3);subtitle(broken,broken=True)
        protected={str(p):hashlib.sha256(p.read_bytes()).hexdigest() for p in [reference,delayed,fps,broken]}
        for operation in ['execution_status','subtitle_deduplicate','storage','subtitle_shift','subtitle_repair_encoding','subtitle_sync']:
            for repeat in range(args.repeats):
                replies=[]
                order=('before','after') if repeat%2==0 else ('after','before')
                for version in order:
                    output=OUT/f'{operation}-{repeat}-{version}.srt'
                    arguments={
                        'execution_status':{'job_id':identifier},
                        'subtitle_deduplicate':{'paths':[str(reference),str(delayed)]},
                        'storage':{'action':'plan','directories':[str(OUT)],'size_bytes':1000000,'temporary_bytes':1000000},
                        'subtitle_shift':{'subtitle_path':str(delayed),'offset_seconds':-7.3,'output_path':str(output)},
                        'subtitle_repair_encoding':{'subtitle_path':str(broken),'output_path':str(output)},
                        'subtitle_sync':{'subtitle_path':str(fps),'reference_subtitle_path':str(reference),'output_path':str(output)},
                    }[operation]
                    begin=time.perf_counter();result=clients[version].call(operation,arguments);elapsed=time.perf_counter()-begin
                    assert result['state']=='completed',result
                    rows.append({'operation':operation,'version':version,'repeat':repeat+1,'seconds':round(elapsed,6),'state':result['state']})
                    replies.append(result)
                if operation in ('execution_status','subtitle_deduplicate'):
                    assert replies[0]==replies[1],(operation,replies)
        (OUT/'timings.json').write_text(json.dumps({'boot':boot,'rows':rows},indent=2),encoding='utf-8')
        def read_status(client):
            raw=client.request('tools/call',{'name':'execution_status','arguments':{'job_id':identifier}})
            return raw.get('structuredContent') or json.loads(raw['content'][0]['text'])
        parity=[]
        for state in ['scheduled','running','completed','failed','cancelled','submitted']:
            store({'state':state,'completion_confirmed':state=='completed','details':{'state_version':state}})
            before=read_status(clients['before'])
            after=read_status(clients['after'])
            assert before==after and after['state']==state
            parity.append(state)
    finally:
        exits=[client.close() for client in clients.values()]
        assert all(code==0 for code in exits)
        assert all(client.process.poll() is not None for client in services)

    # Prove the new local status route does not quietly invoke Python. A cloud
    # preparation state must still take the refresh route, never return stale ready.
    store({'state':'completed','completion_confirmed':True})
    requests=[{'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2025-06-18','capabilities':{},'clientInfo':{'name':'no-python-status-proof','version':'1'}}},
        {'jsonrpc':'2.0','id':2,'method':'tools/call','params':{'name':'execution_status','arguments':{'job_id':identifier}}}]
    def no_python():
        process=subprocess.Popen([str(CURRENT/'torrentx.exe'),'--python',str(OUT/'missing-python.exe'),'mcp'],
            stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,encoding='utf-8',env=environment)
        replies=[]
        try:
            for request in requests:
                process.stdin.write(json.dumps(request)+'\n');process.stdin.flush()
                reply=json.loads(process.stdout.readline());assert reply.get('id')==request['id'];replies.append(reply)
        finally:
            process.stdin.close();assert process.wait(timeout=30)==0
        result=next(row['result'] for row in replies if row.get('id')==2)
        return result.get('structuredContent') or json.loads(result['content'][0]['text'])
    native=no_python();assert native['state']=='completed' and native['completion_confirmed']
    store({'state':'waiting_provider','service':'torbox','transfer_id':'owned'})
    refresh=no_python();assert refresh['state']=='failed' and refresh['error']['code']=='ProviderError' and refresh['error']['message']=='Provider API key is not configured',refresh
    summary=[]
    for operation,measurements in [('mcp_initialize_and_tools_list',boot)]+[(operation,[row for row in rows if row['operation']==operation]) for operation in sorted({row['operation'] for row in rows})]:
        values={version:[row['seconds'] for row in measurements if row['version']==version] for version in ['before','after']}
        before,after=[statistics.median(values[version]) for version in ['before','after']]
        summary.append({'operation':operation,'before_seconds':before,'after_seconds':after,
            'before_trials':len(values['before']),'after_trials':len(values['after']),
            'reduction_percent':round(100*(1-after/before),2)})
    assert all(hashlib.sha256(Path(path).read_bytes()).hexdigest()==digest for path,digest in protected.items())
    audit={'success':True,'baseline_program_sha256':hashlib.sha256((BASELINE/'torrentx.exe').read_bytes()).hexdigest(),
        'current_program_sha256':after_sha256,'summary':summary,'boot_trials':boot,'operation_trials':rows,
        'status_protocol_parity_states':parity,'same_live_mcp_observed_all_state_updates':True,
        'completed_status_works_without_python':True,'cloud_preparation_uses_native_refresh':True,
        'originals_preserved':True,'all_mcp_stopped':True,'network_host':'ssh pc',
        'external_network_or_account_actions':False,'scope':'Local operation overhead; no claim about search/CDN/swarm/model end-to-end speed'}
    (OUT/'audit.json').write_text(json.dumps(audit,ensure_ascii=False,indent=2),encoding='utf-8')
    print(json.dumps({'success':True,'summary':summary},indent=2),flush=True)

if __name__=='__main__':
    main()
