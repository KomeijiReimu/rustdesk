"""Fetch verified inputs only; never run a package in the token-bearing step."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
from zipfile import ZipFile


REPO = 'KomeijiReimu/rustdesk'
BRANCH = 'work/continuity-15514'
OUT = Path('packages')
OLD_SHA = '668a45c4f202f9256577a7a066d8a9fc33a54806ca5d4e3bc038c3ee07cd1ce4'


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def api(path):
    return json.loads(subprocess.check_output(['gh', 'api', f'repos/{REPO}/{path}']))


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return digest.hexdigest()


def fetch(artifacts, name, payload, commit=None):
    matches = [a for a in artifacts if a['name'] == name]
    require(len(matches) == 1, f'Missing or ambiguous artifact: {name}')
    artifact = matches[0]
    source = artifact['workflow_run']
    require(not artifact['expired'] and source['id'] == run['id'] and
            source['head_sha'] == sha and source['head_branch'] == BRANCH and
            source['repository_id'] == source['head_repository_id'] == run['repository']['id'],
            f'Unexpected artifact provenance: {name}')
    artifact_id = artifact['id']
    archive = OUT / f'{name}.zip'
    with archive.open('xb') as stream:
        subprocess.run(['gh', 'api', f'repos/{REPO}/actions/artifacts/{artifact_id}/zip'],
                       stdout=stream, check=True)
    digest = sha256(archive)
    require(artifact['digest'] == f'sha256:{digest}', f'Artifact digest mismatch: {name}')
    print(f'Artifact {name} id={artifact_id} sha256={digest}')
    with ZipFile(archive) as files:
        expected = [payload] if commit is None else [payload, 'COMMIT.txt', 'SHA256SUMS']
        require(sorted(files.namelist()) == sorted(expected), f'Unexpected archive members: {name}')
        destination = OUT / payload
        with destination.open('xb') as output:
            output.write(files.read(payload))
        digest = sha256(destination)
        if commit is not None:
            for member, value in [('COMMIT.txt', commit), ('SHA256SUMS', f'{digest}  {payload}')]:
                require(files.read(member) in (f'{value}\n'.encode(), f'{value}\r\n'.encode()),
                        f'{member} mismatch: {name}')
    print(f'Verified {payload} sha256={digest}')


env = os.environ
require(env.get('GITHUB_ACTIONS') == 'true' and env.get('RUNNER_ENVIRONMENT') == 'github-hosted'
        and env.get('GITHUB_REPOSITORY') == REPO and env.get('GITHUB_EVENT_NAME') == 'push'
        and env.get('GITHUB_REF') == 'refs/heads/qa/continuity-install-15514', 'Unexpected QA runner or ref')
run_id, sha = env['CANDIDATE_RUN_ID'], env['CANDIDATE_SHA']
require(re.fullmatch('[1-9][0-9]*', run_id) and re.fullmatch('[0-9a-f]{40}', sha),
        'Set the numeric candidate run ID and exact commit SHA')
run = api(f'actions/runs/{run_id}')
require(run['id'] == int(run_id) and run['repository']['full_name'] == run['head_repository']['full_name'] == REPO
        and run['event'] == 'workflow_dispatch' and run['path'] == '.github/workflows/flutter-ci.yml'
        and run['head_branch'] == BRANCH and run['head_sha'] == sha
        and run['status'] == 'completed' and run['conclusion'] == 'success', 'Unexpected candidate run')
print(f'Source {REPO} run={run_id} sha={sha}')
listing = api(f'actions/runs/{run_id}/artifacts?per_page=100')
artifacts = listing['artifacts']
require(len(artifacts) == listing['total_count'], 'Incomplete artifact listing')
OUT.mkdir()
if env['RUNNER_OS'] == 'Windows':
    fetch(artifacts, 'candidate-1.5.5-14-windows-x64', 'rustdesk-1.5.5-14-x86_64-install.exe', sha)
    fetch(artifacts, 'topmostwindow-artifacts-x64', 'WindowInjection.dll')
    previous = OUT / 'previous.exe'
    subprocess.run(['gh', 'release', 'download', '1.5.5-13', '--repo', REPO,
                    '--pattern', 'rustdesk-1.5.5-x86_64.exe', '--output', str(previous)], check=True)
    require(sha256(previous) == OLD_SHA, 'Baseline release digest mismatch')
    print(f'Verified 1.5.5-13 x64 EXE sha256={OLD_SHA}')
elif env['RUNNER_OS'] == 'Linux':
    fetch(artifacts, 'candidate-1.5.5-14-android-arm64-qa', 'rustdesk-1.5.5-14-arm64-v8a-qa.apk', sha)
else:
    raise SystemExit('Unexpected OS')
