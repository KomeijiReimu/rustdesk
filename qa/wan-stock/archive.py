"""Hosted download-only step. Never execute extracted files with the Actions token."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from zipfile import ZipFile


api = 'repos/KomeijiReimu/rustdesk/actions/'
server_url = 'https://github.com/rustdesk/rustdesk-server/releases/download/1.1.16/rustdesk-server-windows-x86_64-unsigned.zip'
server_digest = 'b865a3a62fc8755b45480c508f1c4871c3338590408dda8c58c7e9c373b7adb0'


def meta(endpoint):
    return json.loads(subprocess.check_output(['gh', 'api', api + endpoint], stderr=subprocess.DEVNULL))


def download(dest, cmd, digest):
    with dest.open('xb') as f:
        subprocess.run(cmd, stdout=f, stderr=subprocess.DEVNULL, check=True, timeout=120)
    with dest.open('rb') as f:
        assert hashlib.file_digest(f, 'sha256').hexdigest() == digest


def main():
    assert sys.platform == 'win32' and os.environ['GITHUB_ACTIONS'] == 'true'
    assert os.environ['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk'
    pins = json.loads(Path(__file__).with_name('pins.json').read_text())
    stage = Path(os.environ['RUNNER_TEMP']) / 'lan-builds'
    stage.mkdir()
    for which in (['candidate', 'old'] if os.environ['LAN_SCENARIO'] == 'old' else ['candidate']):
        pin = pins[which]
        endpoint = f'artifacts/{pin["artifact"]}'
        a = meta(endpoint)
        assert not a['expired'] and a['id'] == pin['artifact'] and a['size_in_bytes'] > 0
        assert a['name'] == pin['name'] and a['workflow_run']['id'] == pin['run']
        assert a['workflow_run']['head_sha'] == pin['head'] and a['digest'] == 'sha256:' + pin['digest']
        run = meta(f'runs/{pin["run"]}')
        assert run['head_sha'] == pin['head'] and run['event'] == 'push'
        if which == 'candidate':
            assert run['conclusion'] == 'success' and run['path'] == '.github/workflows/qa-lan-ice.yml'
        else:
            # This tag's unrelated release jobs failed. Require the actual x64 build and upload.
            assert run['path'] == '.github/workflows/flutter-tag.yml' and run['head_branch'] == '1.5.5-4'
            [job] = [j for j in meta(f'runs/{pin["run"]}/jobs?per_page=100')['jobs']
                     if j['name'] == 'run-flutter-tag-build / x86_64-pc-windows-msvc']
            assert job['conclusion'] == 'success'
            assert {'Build rustdesk', 'Upload unsigned'} <= {s['name'] for s in job['steps'] if s['conclusion'] == 'success'}
        archive = stage / (which + '.zip')
        download(archive, ['gh', 'api', api + endpoint + '/zip'], pin['digest'])
        product = stage / which
        with ZipFile(archive) as z:
            z.extractall(product)
        if which == 'candidate':
            assert (product / 'lan-build-sha.txt').read_text(encoding='utf-8-sig').strip() == pins['product']
        for name in ('rustdesk.exe', 'librustdesk.dll', 'WindowInjection.dll', 'data/flutter_assets/AssetManifest.json'):
            assert (product / name).stat().st_size > 0
        print(which + ' archive: provenance, digest and release payload verified')
    server = stage / 'server.zip'
    download(server, ['curl.exe', '-qfsSL', '--proto', '=https', '--proto-redir', '=https', server_url], server_digest)
    with ZipFile(server) as z:
        for name in ('hbbs.exe', 'hbbr.exe'):
            [entry] = [i for i in z.infolist() if Path(i.filename).name.lower() == name]
            (stage / name).write_bytes(z.read(entry))
    print('OSS server: pinned archive verified')


if __name__ == '__main__':
    try:
        main()
    except Exception:
        sys.exit('Archive acquisition or provenance check failed')
