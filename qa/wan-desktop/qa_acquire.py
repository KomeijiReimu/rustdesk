"""Consume a pinned non-release Linux QA build, on its disposable desktop worker only."""
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
from zipfile import ZipFile

SHA = '5670b4b9baf7491f09a1245c81d2be8afbba459d'
REPO = 'KomeijiReimu/rustdesk'
NAME = 'rustdesk-1.5.5-x86_64.deb'


def verify(data, meta, run, rev, archive_id):
    assert meta['id'] == archive_id and meta['name'] == 'wan-desktop-linux-x64' and not meta['expired']
    src = meta['workflow_run']
    assert src['id'] == run and src['head_sha'] == rev
    assert src['head_branch'].startswith('qa/wan-desktop-' + SHA[:12] + '-')
    assert src['repository_id'] == src['head_repository_id'] == 1484441685
    assert len(data) == meta['size_in_bytes'] and meta['digest'] == 'sha256:' + hashlib.sha256(data).hexdigest()
    with ZipFile(io.BytesIO(data)) as z:
        assert sorted(z.namelist()) == sorted([NAME, 'build-sha.txt', 'deb-sha256.txt'])
        assert z.read('build-sha.txt') == (SHA + '\n').encode()
        package = z.read(NAME)
        digest = hashlib.sha256(package).hexdigest()
        assert package and z.read('deb-sha256.txt') == (digest + '\n').encode()
    print('PASS isolated QA source, archive and DEB:', SHA, run, archive_id, meta['digest'], digest)
    return package


if __name__ == '__main__':
    env = os.environ
    assert __debug__ and env['GITHUB_ACTIONS'] == 'true' and env['GITHUB_REPOSITORY'] == REPO
    assert env['RUNNER_ENVIRONMENT'] == 'github-hosted' and env['ImageOS'] == 'ubuntu24'
    assert env['GITHUB_REF'].startswith('refs/heads/qa/wan-desktop-' + SHA[:12] + '-')
    rev, run, aid = env['GITHUB_SHA'], int(env['GITHUB_RUN_ID']), int(env['ARCHIVE_ID'])
    assert re.fullmatch('[a-f0-9]{40}', rev) and run > 0 and aid > 0
    assert env['GITHUB_REF_NAME'] == 'qa/wan-desktop-5670b4b9baf7-combo' and env['GITHUB_REF'] == 'refs/heads/qa/wan-desktop-5670b4b9baf7-combo'
    commit = json.loads(subprocess.check_output(['gh','api',f'repos/{REPO}/commits/{rev}'], timeout=45))
    assert commit['sha']==rev and [p['sha'] for p in commit['parents']]==[SHA]
    print('PASS single product parent:', SHA)
    api = ['gh', 'api', f'repos/{REPO}/actions/artifacts/{aid}']
    meta = json.loads(subprocess.check_output(api, timeout=45))
    assert meta['workflow_run']['head_branch'] == env['GITHUB_REF_NAME']
    data = subprocess.check_output([*api[:-1], api[-1] + '/zip'], timeout=120)
    package = verify(data, meta, run, rev, aid)
    out = Path(env['RUNNER_TEMP']) / 'deb-input'
    out.mkdir(mode=0o700)
    with (out/NAME).open('xb') as target:
        target.write(package)
