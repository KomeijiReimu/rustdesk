"""Restore verified QA and release payloads on a disposable runner only."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
from zipfile import ZipFile

PRODUCT = '5670b4b9baf7491f09a1245c81d2be8afbba459d'
SOURCE = '3eb97cf3dd231ee4a7644ad14ef8e94c95df4ecd'
RUN, JOB, ART = 49963918192, 154005592354, 17076558664
ARCHIVE = '0499eac56f69484cccb93d2d752ba5e53c1eca0ba7d32b86d731b47e920f591e'
DEB = 'b97d6c1824682f32a352ee34f3b8de26098bb64bc4bd80d58a0b57cc9ec113f1'
LEGACY = '7f1a07302e57aba7e3980d36cc325aef4022db2643624c15cfbb8d0e991eee7e'
STOCK = '0565c41affe6c3f409b0bddfaf5a24ccbf3f64f5f8e3fec250b69a0d5f6bdbcf'
NAME = 'rustdesk-1.5.5-x86_64.deb'
REPO = 'KomeijiReimu/rustdesk'
REF = 'qa/wan-desktop-5670b4b9baf7-supplement'


def api(path):
    return json.loads(subprocess.check_output(['gh','api',f'repos/{REPO}/{path}'],timeout=45))


def check_source(job, artifact):
    assert (job['id'],job['run_id'],job['run_attempt'],job['head_sha'],job['conclusion'])==(JOB,RUN,1,SOURCE,'success')
    assert job['name']=='build rustdesk linux x86_64-unknown-linux-gnu'
    assert {'Build rustdesk','Check the deb carries libdrmtap','Bind QA payload to the product SHA','Upload Linux QA build'} <= {
        s['name'] for s in job['steps'] if s['conclusion']=='success'}
    src = artifact['workflow_run']
    assert (src['id'],src['head_sha'],src['head_branch'])==(RUN,SOURCE,'qa/wan-desktop-5670b4b9baf7-combo')
    assert src['repository_id']==src['head_repository_id']==1484441685
    assert (artifact['id'],artifact['name'],artifact['size_in_bytes'],artifact['digest'],artifact['expired']) == (
        ART,'wan-desktop-linux-x64',25972054,'sha256:'+ARCHIVE,False)


def legacy(url, digest, size):
    data=subprocess.check_output(['curl','-qfsSL','--proto','=https','--proto-redir','=https','--retry','2',url],timeout=120)
    assert len(data)==size and hashlib.sha256(data).hexdigest()==digest
    return data


if __name__=='__main__':
    env=os.environ
    assert __debug__ and env['GITHUB_ACTIONS']=='true' and env['RUNNER_ENVIRONMENT']=='github-hosted'
    assert env['GITHUB_REPOSITORY']==REPO and env['ImageOS']=='ubuntu24' and env['RUNNER_ARCH']=='X64'
    assert env['GITHUB_REF']=='refs/heads/'+REF and int(env['GITHUB_RUN_ID'])!=RUN
    for rev in (SOURCE,env['GITHUB_SHA']):
        commit=api('commits/'+rev)
        assert commit['sha']==rev and [p['sha'] for p in commit['parents']]==[PRODUCT]
    art=api(f'actions/artifacts/{ART}')
    check_source(api(f'actions/jobs/{JOB}'),art)
    data=subprocess.check_output(['gh','api',f'repos/{REPO}/actions/artifacts/{ART}/zip'],timeout=120)
    assert len(data)==art['size_in_bytes'] and hashlib.sha256(data).hexdigest()==ARCHIVE
    with ZipFile(io.BytesIO(data)) as archive:
        assert sorted(archive.namelist())==sorted([NAME,'build-sha.txt','deb-sha256.txt'])
        assert archive.read('build-sha.txt')==(PRODUCT+'\n').encode()
        assert archive.read('deb-sha256.txt')==(DEB+'\n').encode()
        payload=archive.read(NAME)
        assert hashlib.sha256(payload).hexdigest()==DEB
    dest=Path(env['RUNNER_TEMP'])/'deb-input'
    dest.mkdir(mode=0o700)
    (dest/NAME).write_bytes(payload)
    print('PASS same QA payload',PRODUCT,RUN,ART,ARCHIVE,DEB)
    rel=api('releases/tags/1.5.5-7')
    assert rel['id']==485018309 and not rel['draft'] and not rel['prerelease']
    assert api('git/ref/tags/1.5.5-7')['object']['sha']=='f5a5fdb04b281fc40264d62f0ff2757d703305aa'
    old,=[a for a in rel['assets'] if a['name']==NAME]
    assert old['id']==891255107 and old['digest']=='sha256:'+LEGACY and old['size']==25865220
    (dest/'legacy.deb').write_bytes(legacy(f'https://github.com/{REPO}/releases/download/1.5.5-7/{NAME}',LEGACY,old['size']))
    path='https://github.com/rustdesk/rustdesk-server/releases/download/1.1.16/rustdesk-server-linux-amd64.zip'
    with ZipFile(io.BytesIO(legacy(path,STOCK,6013895))) as server:
        for name in ('hbbs','hbbr'):
            assert server.namelist().count('amd64/'+name)==1
            (dest/name).write_bytes(server.read('amd64/'+name))
    print('PASS original DEB and OSS server archive',LEGACY,STOCK)
