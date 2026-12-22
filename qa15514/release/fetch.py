"""Fetch public release bytes and bind them to the approved snapshot and tag run."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
from zipfile import ZipFile

REPO = 'KomeijiReimu/rustdesk'
TAG = '1.5.5-14'
SHA = '82e2ef1069904424a27a106ec122024cf7af8026'
RUN = 51050127013
RELEASE = 492750387
DIR = Path(__file__).resolve().parent
OUT = Path('packages')
BASE = f'https://github.com/{REPO}/releases/download'
OLD = {
    '12': {
        'x86_64.exe': '2ad6e3e5d0c23c2cdece1ac67c17aa1162300f61ee9173a501ca822339d25125',
        'aarch64.apk': 'f1730778823ee0387cc21e7260fb89081f5ee4406fc06d0f840813bc511742f7',
        'x86_64.apk': '81b96232541ae727b9b459250b360eb9f246dec89e3de3d617aa0f860c32c178',
    },
    '13': {
        'x86_64.exe': '668a45c4f202f9256577a7a066d8a9fc33a54806ca5d4e3bc038c3ee07cd1ce4',
        'aarch64.apk': 'f9032366493c99216d73bd34088ef0c9d4ddc4eda8bcadba7f72c60ebe1385cd',
        'x86_64.apk': '6e22844ddb29be8b042c8dc17d918b5ceef1a3138490643eed6687682babbc80',
    },
}


def require(condition, why):
    if not condition:
        raise SystemExit(why)


def api(route):
    return json.loads(subprocess.check_output(['gh', 'api', f'repos/{REPO}/{route}']))


def digest(stream):
    h = hashlib.sha256()
    for data in iter(lambda: stream.read(1024 * 1024), b''):
        h.update(data)
    return h.hexdigest()


def download(tag, name, expected, size=None, rename=None):
    dest = OUT / (rename or name)
    require(not dest.exists() and re.fullmatch('[a-f0-9]{64}', expected), name)
    subprocess.run(['curl', '-qfsSL', '--proto', '=https', '--proto-redir', '=https',
                    '--retry', '4', '--max-time', '300', '-o', str(dest), f'{BASE}/{tag}/{name}'],
                   check=True, env={k: v for k, v in os.environ.items() if k != 'GH_TOKEN'})
    with dest.open('rb') as stream:
        require(digest(stream) == expected, f'SHA256 mismatch: {name}')
    require(size is None or size == dest.stat().st_size > 0, f'Size mismatch: {name}')
    print(f'PUBLIC_OK {tag} {name} {expected} {dest.stat().st_size}', flush=True)


def from_run(artifact, members):
    listing = api(f'actions/runs/{RUN}/artifacts?per_page=100')
    item, = [a for a in listing['artifacts'] if a['name'] == artifact and not a['expired']]
    origin = item['workflow_run']
    require(origin['id'] == RUN and origin['head_sha'] == SHA and origin['head_branch'] == TAG
            and origin['repository_id'] == origin['head_repository_id'] == run['repository']['id'], artifact)
    archive = OUT / f'{artifact}.zip'
    with archive.open('xb') as stream:
        subprocess.run(['gh', 'api', f"repos/{REPO}/actions/artifacts/{item['id']}/zip"],
                       stdout=stream, check=True)
    with archive.open('rb') as stream:
        require('sha256:' + digest(stream) == item['digest'], 'Bad artifact digest')
    with ZipFile(archive) as z:
        require(sorted(z.namelist()) == sorted(members), f'Unexpected contents of {artifact}')
        for name in members:
            if name == 'WindowInjection.dll':
                (OUT / name).write_bytes(z.read(name))
            with z.open(name) as member, (OUT / name).open('rb') as file:
                require(digest(member) == digest(file), name)
            print('TAG_ARTIFACT_OK', item['id'], name)


env = os.environ
require(env.get('GITHUB_ACTIONS') == 'true' and env.get('RUNNER_ENVIRONMENT') == 'github-hosted'
        and env['GITHUB_REPOSITORY'] == REPO and env['GITHUB_EVENT_NAME'] == 'push'
        and env['GITHUB_REF'] == 'refs/heads/qa/continuity-release-15514', 'Wrong runner')
task = env['TASK']
run = api(f'actions/runs/{RUN}')
require(run['head_sha'] == SHA and run['head_branch'] == TAG and run['event'] == 'push'
        and run['repository']['full_name'] == run['head_repository']['full_name'] == REPO
        and run['path'] == '.github/workflows/flutter-tag.yml'
        and api('git/ref/tags/' + TAG)['object']['sha'] == SHA, 'Unexpected source')
release = api('releases/tags/' + TAG)
require(release['id'] == RELEASE and not release['draft'] and release['tag_name'] == TAG, 'Wrong release')
snapshot = json.loads((DIR / 'assets.json').read_text())
expected = set((DIR / 'expected-names').read_text().splitlines())
current = {a['name']: [a['id'], a['size'], a['digest']] for a in release['assets'] if a['state'] == 'uploaded'}
require(len(expected) == 28 and set(snapshot) <= expected and set(current) <= expected
        and all(current.get(k) == v for k, v in snapshot.items()), 'Changed release snapshot')
print('SOURCE', SHA, RUN, RELEASE, task)
OUT.mkdir()
if task == 'public':
    require(set(snapshot) == expected and len(release['assets']) == 28, 'Incomplete release')
    selected = sorted(expected)
elif task == 'mac':
    selected = ['rustdesk-1.5.5-' + arch + '.dmg' for arch in ['x86_64', 'aarch64']]
elif task == 'signatures':
    selected = sorted(n for n in expected if n.endswith(('.msi', '.exe')))
else:
    old = env['OLD_BUILD']
    primary = {'windows': 'x86_64.exe', 'data': 'x86_64.apk', 'android': 'aarch64.apk'}[task]
    download('1.5.5-' + old, 'rustdesk-1.5.5-' + primary, OLD[old][primary], rename='previous' + Path(primary).suffix)
    selected = ['rustdesk-1.5.5-' + primary]
    if task == 'data':
        selected.append('rustdesk-1.5.5-universal.apk')
for name in selected:
    asset_id, size, sha = snapshot[name]
    require(sha.startswith('sha256:'), name)
    download(TAG, name, sha[7:], size)
if task == 'windows':
    from_run('topmostwindow-artifacts-x64', ['WindowInjection.dll'])
elif task == 'public':
    from_run('android-verified', [n for n in selected if n.endswith('.apk')])
    bom = json.loads((OUT / 'rustdesk.sbom.json').read_bytes())
    require(bom['bomFormat'] == 'CycloneDX' and bom['components'], 'Invalid SBOM')
    print('SBOM_OK', bom['specVersion'], len(bom['components']))
    folders = {'windows-x86_64', 'windows-aarch64', 'windows-x86', 'msi-template'}
    images = {n for n in selected if n.endswith('.dmg')}
    with tarfile.open(OUT / 'rustdesk-1.5.5-unsigned.tar.gz', 'r|gz') as archive:
        for member in archive:
            if not member.isfile():
                continue
            folder, _, basename = member.name.partition('/')
            if basename.endswith(('.exe', '.msi')) and member.size > 0:
                folders.discard(folder)
            elif member.name in images:
                # This fork ships the original DMGs without a subsequent Developer ID signing step.
                with (OUT / member.name).open('rb') as file:
                    require(digest(archive.extractfile(member)) == digest(file), 'Archive DMG mismatch')
                images.remove(member.name)
    require(not folders and not images, f'Missing archive payloads: {folders} {images}')
    print('ARCHIVE_OK both DMGs identical to downloads, Windows x86/x64/ARM64 payloads and MSI templates present')
    print('COMPLETE', len(selected), 'assets')
