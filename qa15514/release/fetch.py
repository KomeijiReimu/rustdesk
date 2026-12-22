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


def artifact_zip(artifact):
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
    return item['id'], archive


def from_run(artifact, members):
    artifact_id, archive = artifact_zip(artifact)
    with ZipFile(archive) as z:
        require(sorted(z.namelist()) == sorted(members), f'Unexpected contents of {artifact}')
        for name in members:
            if name == 'WindowInjection.dll':
                (OUT / name).write_bytes(z.read(name))
            with z.open(name) as member, (OUT / name).open('rb') as file:
                require(digest(member) == digest(file), name)
            print('TAG_ARTIFACT_OK', artifact_id, name)


def check_unsigned():
    # Compare every archived file against its tag job, including both MSI templates.
    manifest = {}
    for platform, arches in [('macos', ['x86_64', 'aarch64']), ('windows', ['x86', 'x86_64', 'aarch64']),
                             ('msi-template', ['x86_64', 'aarch64'])]:
        for arch in arches:
            name = f'{platform}-{arch}'
            prefix = {'windows': name + '/', 'macos': '', 'msi-template': 'msi-template/'}[platform]
            artifact_id, archive = artifact_zip('rustdesk-unsigned-' + name)
            with ZipFile(archive) as z:
                files = [f for f in z.infolist() if not f.is_dir()]
                require(files, f'Empty tag payload {name}')
                for f in files:
                    path = prefix + f.filename
                    require(path not in manifest, f'Duplicate tag payload {path}')
                    with z.open(f) as member:
                        manifest[path] = digest(member)
            print('UNSIGNED_SOURCE', artifact_id, name, len(files))
    for arch in ['x86_64', 'aarch64']:
        image = f'rustdesk-1.5.5-{arch}.dmg'
        require('msi-template/rustdesk-template-' + arch + '.msi' in manifest, 'Missing MSI template')
        require('sha256:' + manifest[image] == snapshot[image][2], 'Archive DMG differs from public DMG')
    total = len(manifest)
    with tarfile.open(OUT / 'rustdesk-1.5.5-unsigned.tar.gz', 'r|gz') as archive:
        for member in archive:
            if member.isdir():
                continue
            require(member.isfile() and member.name in manifest, f'Unexpected file {member.name}')
            stream = archive.extractfile(member)
            if stream is None:
                raise SystemExit(f'Unreadable file {member.name}')
            with stream:
                require(digest(stream) == manifest.pop(member.name), f'Archive mismatch {member.name}')
    require(not manifest, f'Missing files in archive: {len(manifest)}')
    print('ARCHIVE_OK', total, 'files match seven tag artifacts, both DMGs identical to downloads')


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
elif task in ('mac', 'maccompare'):
    selected = ['rustdesk-1.5.5-' + arch + '.dmg' for arch in ['x86_64', 'aarch64']]
    if task == 'maccompare':
        download('1.5.5-12', selected[0], '8634e5c68d704a91d35ec5f96bb2ad12ea4e2cb8a3c98d53d3f771fb8931e355',
                 38435832, 'old-x86_64.dmg')
        download('1.5.5-12', selected[1], 'a4a9ca4f839a8054775ea992091d08d9ebc8469dcf500794c1258cfd5e644f90',
                 31883460, 'old-aarch64.dmg')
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
    # A failed Gradle download left a same-named x86_64 native artifact on attempt 1.
    # Inspect the actual distributed libraries rather than assuming which ID was used.
    with ZipFile(OUT / 'rustdesk-1.5.5-universal.apk') as universal:
        for arch, abi in [('aarch64', 'arm64-v8a'), ('armv7', 'armeabi-v7a'), ('x86_64', 'x86_64')]:
            path = f'lib/{abi}/librustdesk.so'
            with ZipFile(OUT / f'rustdesk-1.5.5-{arch}.apk') as single:
                with single.open(path) as a, universal.open(path) as b:
                    sha = digest(a)
                    require(sha == digest(b), f'Universal and split APK native library mismatch: {abi}')
                    print('APK_NATIVE_OK', abi, sha)
    bom = json.loads((OUT / 'rustdesk.sbom.json').read_bytes())
    require(bom['bomFormat'] == 'CycloneDX' and bom['components'], 'Invalid SBOM')
    print('SBOM_OK', bom['specVersion'], len(bom['components']))
    check_unsigned()
    print('COMPLETE', len(selected), 'assets')
