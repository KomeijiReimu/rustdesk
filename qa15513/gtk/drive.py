"""Run only via test.sh, in its private Xvfb and temporary directory."""

from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import time


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def run(mode):
    folder = Path.cwd() / mode
    folder.mkdir()
    sample = folder / 'local #1.txt'
    sample.write_text('qa15513\n')
    print(f'GTK XDND: {mode}', flush=True)
    with ExitStack() as cleanup:
        def launch(role):
            child = subprocess.Popen([Path.cwd() / role, mode, sample], cwd=folder)
            cleanup.callback(stop, child)
            return child

        target = launch('target')
        source = launch('source')

        def wait_for(name):
            deadline = time.monotonic() + 6
            while not (folder / name).exists():
                for role, child in [('source', source), ('target', target)]:
                    if child.poll() is not None:
                        raise RuntimeError(f'{role} exited {child.returncode} before {name}')
                if time.monotonic() > deadline:
                    raise TimeoutError(f'{mode}: missing {name}')
                time.sleep(0.02)

        def pointer(*args):
            subprocess.run(['xdotool', *map(str, args)], check=True, timeout=4)

        wait_for('source-ready')
        wait_for('target-ready')
        x, y = map(int, (folder / 'target-ready').read_text().split())
        pointer('mousemove', 110, 460, 'sleep', 0.1, 'mousedown', 1,
                'sleep', 0.1, 'mousemove', 155, 455)
        wait_for('drag-begin')
        pointer('mousemove', 270, 290, 'sleep', 0.1, 'mousemove', x, y)
        wait_for('over')
        if mode == 'reenter':
            pointer('sleep', 0.15, 'mousemove', x, 260)
            wait_for('left')
            pointer('mousemove', x, y)
            wait_for('over-again')
        # Give the source a final motion and time to consume XdndStatus.
        pointer('sleep', 0.1, 'mousemove', x + 8, y, 'sleep', 0.2, 'mouseup', 1)
        if source.wait(timeout=8) != 0:
            raise RuntimeError(f'{mode}: source exited {source.returncode}')
        time.sleep(0.2)
        (folder / 'finish').touch()
        if target.wait(timeout=5) != 0:
            raise RuntimeError(f'{mode}: target exited {target.returncode}')
        if sample.read_text() != 'qa15513\n':
            raise RuntimeError('copy changed the source')
        print(f'PASS GTK XDND: {mode}', flush=True)


if __name__ == '__main__':
    if not (os.environ['DISPLAY'].startswith(':') and
            Path(os.environ['XAUTHORITY']).resolve() == Path.cwd() / 'auth' and
            Path.cwd() == Path(os.environ['RUNNER_TEMP']).resolve() / Path.cwd().name and
            Path.cwd().name.startswith('qa15513-gtk.')):
        raise RuntimeError('expected the private xvfb-run environment from test.sh')
    for scenario in ('file', 'reenter', 'text'):
        run(scenario)
