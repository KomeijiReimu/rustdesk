"""Hosted token-scoped download step. No product execution here."""
from importlib import import_module
import json
import os
from pathlib import Path
import re
import sys
from zipfile import ZipFile

sys.path.insert(0, str(Path(__file__).resolve().parent))
archive = import_module('archive')  # Staged by prepare.py from the green LAN probe.


def validate(pin, source, run, artifact, jobs):
    assert run['repository']['full_name'] == 'KomeijiReimu/rustdesk'
    assert run['id'] == source['run'] and run['event'] == 'push' and run['path'] == pin['workflow']
    assert run['head_sha'] == source['head'] and run['head_branch'] == source['branch']
    if 'source' in pin:
        build, = [j for j in jobs if j['name'] == 'x86_64-pc-windows-msvc']
        assert build['head_sha'] == source['head'] and build['run_id'] == source['run']
        assert build['conclusion'] == 'success'
        assert {'Build rustdesk', 'Bind QA payload to the product SHA', 'Upload Windows QA build'} <= {
            s['name'] for s in build['steps'] if s['conclusion'] == 'success'}
    assert artifact['workflow_run']['head_sha'] == source['head'] and artifact['workflow_run']['id'] == source['run']
    assert artifact['name'] == pin['name'] and artifact['id'] == source['artifact']
    assert not artifact['expired'] and artifact['size_in_bytes'] > 0
    assert re.fullmatch('sha256:[0-9a-f]{64}', artifact['digest'])
    digest = artifact['digest'][7:]
    if 'source' in pin:
        assert digest == source['digest']
    return digest


def main():
    assert __debug__ and sys.platform == 'win32' and os.environ['GITHUB_ACTIONS'] == 'true'
    assert os.environ['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk'
    pin = json.loads(Path(__file__).with_name('pins.json').read_text())
    if 'source' in pin:
        source = pin['source']
        jobs = archive.meta(f'runs/{source["run"]}/jobs?per_page=100')['jobs']
    else:
        source = dict(run=int(os.environ['GITHUB_RUN_ID']), head=os.environ['GITHUB_SHA'],
                      branch=os.environ['GITHUB_REF_NAME'], artifact=int(os.environ['QA_ARCHIVE']))
        jobs = []
    endpoint = f'artifacts/{source["artifact"]}'
    digest = validate(pin, source, archive.meta(f'runs/{source["run"]}'), archive.meta(endpoint), jobs)
    stage = Path(os.environ['RUNNER_TEMP']) / 'lan-builds'
    stage.mkdir()
    candidate = stage / 'candidate.zip'
    archive.download(candidate, ['gh', 'api', archive.api + endpoint + '/zip'], digest)
    product = stage / 'candidate'
    with ZipFile(candidate) as z:
        z.extractall(product)
    assert (product / 'recovery-build-sha.txt').read_text(encoding='utf-8-sig').strip() == pin['product']
    for name in ('rustdesk.exe', 'librustdesk.dll', 'WindowInjection.dll', 'data/flutter_assets/AssetManifest.json'):
        assert (product / name).stat().st_size > 0
    print('Candidate provenance, digest, release payload and product revision verified')
    print('Verified product:', pin['product'], 'archive:', source['artifact'], 'sha256:', digest)
    server = stage / 'server.zip'
    archive.download(server, ['curl.exe', '-qfsSL', '--proto', '=https', '--proto-redir', '=https',
                              archive.server_url], archive.server_digest)
    with ZipFile(server) as z:
        for name in ('hbbs.exe', 'hbbr.exe'):
            entry, = [i for i in z.infolist() if Path(i.filename).name.lower() == name]
            (stage / name).write_bytes(z.read(entry))
    print('Pinned OSS 1.1.16 archive verified')


if __name__ == '__main__':
    if not __debug__:
        sys.exit('Assertions required')
    try:
        main()
    except Exception:
        sys.exit('FAILED: archive acquisition or provenance')
