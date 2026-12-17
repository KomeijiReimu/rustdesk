"""Run from the Windows product checkout after moving runner/Release to rustdesk/."""

import hashlib
import os
from pathlib import Path
import subprocess
import sys


HEAD = '5670b4b9baf7491f09a1245c81d2be8afbba459d'
COMMON = '903efcea31b1568cb81c4cd5531f2d70a3e453f0'
SOURCE = Path('src/client/wan_route/consent.rs')
SOURCE_SHA = '72f50dc1b6d421e96db9e35b5cb2c65862d3d238c28cd1f8b355c9d8af6cd799'
QA = Path(__file__).with_name('qa.rs')
FILTER = 'client::wan_route::consent::'
TESTS = ('tests::missing_key_keeps_revocation_scope',
         'revocation_qa::missing_key', 'revocation_qa::invalid_key')


def digest(data):
    return hashlib.sha256(data).hexdigest()


def run_tests(source, command):
    original = source.read_bytes()
    if digest(original.replace(b'\r\n', b'\n')) != SOURCE_SHA:
        raise RuntimeError('Unexpected consent.rs; refusing to append QA')
    payload = QA.read_bytes()
    print(f'revocation before={digest(original)} qa={digest(payload)}', flush=True)
    try:
        with source.open('ab') as out:
            out.write(b'\n' + payload)
        print('revocation command:', command, flush=True)
        result = subprocess.run(command, stdout=subprocess.PIPE)
        sys.stdout.buffer.write(result.stdout)
        sys.stdout.buffer.flush()
        result.check_returncode()
        lines = result.stdout.splitlines()
        for name in TESTS:
            if lines.count(f'test {FILTER}{name} ... ok'.encode()) != 1:
                raise RuntimeError(f'Missing or duplicate successful test: {FILTER}{name}')
    finally:
        source.write_bytes(original)
        restored = source.read_bytes()
        if restored != original:
            raise RuntimeError('Failed to restore consent.rs')
        print(f'revocation restored={digest(restored)}', flush=True)


def package_hashes():
    package = Path('rustdesk')
    for name in ('rustdesk.exe', 'librustdesk.dll'):
        if not (package / name).is_file():
            raise RuntimeError(f'Build and stage the product first: missing {name}')
    return {p: digest(p.read_bytes()) for p in package.rglob('*') if p.is_file()}


def main():
    if os.name != 'nt' or len(sys.argv) < 2:
        raise SystemExit('Usage on Windows: python -I -B run.py FEATURES [FILTER ...]')
    for key in ('WAN_REVOCATION_QA_PROFILE', 'WAN_REVOCATION_QA_PHASE'):
        if key in os.environ:
            raise RuntimeError(f'Unexpected child environment: {key}')
    for root, sha in (('.', HEAD), ('libs/hbb_common', COMMON)):
        if subprocess.check_output(['git', '-C', root, 'rev-parse', 'HEAD']).decode().strip() != sha:
            raise RuntimeError(f'Unexpected revision in {root}')
    package = package_hashes()
    print(f'revocation product={HEAD} common={COMMON} package_files={len(package)}')
    command = ['cargo', 'test', '--locked', '--offline', '--release', '--lib',
               '--features', sys.argv[1], '--', *sys.argv[2:], FILTER]
    try:
        run_tests(SOURCE, command)
    finally:
        if package_hashes() != package:
            raise RuntimeError('Staged product changed during testing')
        print('revocation staged package SHA-256 unchanged')


if __name__ == '__main__':
    main()
