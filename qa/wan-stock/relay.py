"""Build the isolated hbbr under test; no product checkout, credential or upload."""
from hashlib import sha256
import os
from pathlib import Path
import shutil
import subprocess
import sys

BASE = '73523b31cfd25d77dee862e6fc9f5e1fb5e485ef'
COMMON = '83419b6549636ee39dacef7776c473f5802e08d6'
TREE = '6a42b4c8c7795074658b30302124ceaa684d564e'
TEST = 'relay_server::tests::simultaneous_relay_requests_exchange_data'
PATCH = '7015afef6a0bdf99efcbf883bf73852f85df0e356b5cfbdfb16faa3c6702c984'
LOCK = 'cc121631f7596d4662a638cccde70b63a403a227d3c68c82da001bd021c83365'


def checkout(path, repo, rev):
    path.mkdir(exist_ok=True)
    git = ['git', '-c', 'core.autocrlf=false', '-c', 'core.eol=lf', '-c', 'http.followRedirects=false', '-C', str(path)]
    subprocess.run([*git, 'init', '-q'], check=True)
    subprocess.run([*git, 'fetch', '-q', '--no-tags', '--depth=1',
                    f'https://github.com/rustdesk/{repo}.git', rev], check=True)
    assert subprocess.check_output([*git, 'rev-parse', 'FETCH_HEAD']).decode().strip() == rev
    subprocess.run([*git, 'checkout', '-q', '--detach', rev], check=True)
    assert subprocess.check_output([*git, 'rev-parse', 'HEAD']).decode().strip() == rev
    return git


def prepare(root, patch):
    assert sha256(patch).hexdigest() == PATCH
    git = checkout(root, 'rustdesk-server', BASE)
    assert subprocess.check_output([*git, 'rev-parse', 'HEAD:libs/hbb_common']).decode().strip() == COMMON
    checkout(root/'libs/hbb_common', 'hbb_common', COMMON)
    assert sha256((root/'Cargo.lock').read_bytes()).hexdigest() == LOCK
    src = root/'src/relay_server.rs'
    original = src.read_bytes()
    subprocess.run([*git, 'apply', '--index', '--unidiff-zero', '--whitespace=error', '-'], input=patch, check=True)
    assert subprocess.check_output([*git, 'write-tree']).decode().strip() == TREE
    patched = src.read_bytes()
    assert sha256(patched).hexdigest() == '52c7911978c14a2e483e91a4f6b572f76af45dbdc033b4456bae24fccc386618'
    test = b'\n#[cfg(test)]\nmod tests {'
    assert patched.count(test) == 1 and test not in original
    print('Verified baseline, common, patched tree and patch:', BASE, COMMON, TREE, PATCH)
    return src, original + patched[patched.index(test):], patched


if __name__ == '__main__':
    assert __debug__ and sys.platform == 'win32' and sys.argv[1:] == []
    env = os.environ
    assert env['GITHUB_REPOSITORY'] == 'KomeijiReimu/rustdesk' and env['GITHUB_ACTIONS'] == 'true'
    assert env['GITHUB_REF_NAME'] == 'qa/wan-stock-5670b4b9baf7-exact'
    assert env['RUNNER_ENVIRONMENT'] == 'github-hosted' and env['ImageOS'] == 'win22'
    assert not any(env.get(k) for k in ['GH_TOKEN', 'GITHUB_TOKEN', 'TOKIO_WORKER_THREADS', 'QA_RELAY_CONTROL'])
    assert subprocess.check_output(['rustc', '--version']).startswith(b'rustc 1.100.1 ')
    assert b'host: x86_64-pc-windows-msvc' in subprocess.check_output(['rustc', '-vV'])
    tmp = Path(env['RUNNER_TEMP'])
    root = tmp/'qa-hbbr'
    assert not root.exists()
    stage = tmp/'lan-builds'
    relay = stage/'hbbr.exe'
    assert relay.is_file() and (stage/'hbbs.exe').is_file()
    patch = Path(__file__).with_name('pairing.patch').read_bytes().replace(b'\r\n', b'\n')
    src, red, green = prepare(root, patch)
    assert sha256(red).hexdigest() == 'f5003a0dcf62e80491f4f84cf71a9f9022e89f961de6281c4f933316f48d3da5'
    env.update(CARGO_TARGET_DIR=str(root/'target'), CARGO_PROFILE_DEV_DEBUG='0', CARGO_TERM_COLOR='never')
    assert src.read_bytes() == green and sha256((root/'Cargo.lock').read_bytes()).hexdigest() == LOCK
    subprocess.run(['cargo', 'build', '--locked', '--target', 'x86_64-pc-windows-msvc', '--bin', 'hbbr'], cwd=root, check=True)
    binary = root/'target/x86_64-pc-windows-msvc/debug/hbbr.exe'
    checksum = sha256(binary.read_bytes()).hexdigest()
    assert binary.stat().st_size > 0 and sha256(relay.read_bytes()).hexdigest() != checksum
    relay.rename(stage/'stock-hbbr.exe')
    shutil.copyfile(binary, relay)
    assert sha256(relay.read_bytes()).hexdigest() == checksum
    print('PASS isolated patched hbbr.exe (development build), SHA-256:', checksum)
    (stage/'patched.sha256').write_text(checksum, encoding='ascii')
