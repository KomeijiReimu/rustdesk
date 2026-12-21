#!/usr/bin/env bash
set -euo pipefail
umask 077
here=$(cd -- "$(dirname -- "$0")" && pwd)
root=${RUNNER_TEMP:?RUNNER_TEMP must be set}
[[ $root == /* && -d $root && $root != / ]]
work=$(mktemp -d -- "$root/qa15513-gtk.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
unset DISPLAY WAYLAND_DISPLAY XAUTHORITY SESSION_MANAGER GTK_MODULES
export TMPDIR="$work" HOME="$work" XDG_RUNTIME_DIR="$work"
export GDK_BACKEND=x11 GDK_SCALE=1 GDK_DPI_SCALE=1 NO_AT_BRIDGE=1
export GSETTINGS_BACKEND=memory GIO_USE_VFS=local DBUS_SESSION_BUS_ADDRESS=disabled:

# Preserve the production namespace and everything up to the Flutter dispatcher.
python3 - flutter/linux/my_application.cc "$work/cm.inc" <<'PY'
from pathlib import Path
import sys

source = Path(sys.argv[1]).read_bytes()
start = b'namespace {\n\nconst char* cm_bar_string('
end = b'\nvoid cm_drop_bar_call('
if source.count(start) != 1 or source.count(end) != 1:
    sys.exit('CmDropBar extraction markers changed')
body = source[source.index(start):source.index(end)]
if body.count(b'struct CmDropBar {') != 1 or not body.rstrip().endswith(b'};'):
    sys.exit('Unexpected CmDropBar source boundaries')
Path(sys.argv[2]).write_bytes(body + b'}  // namespace\n')
PY

flags=$(pkg-config --cflags --libs gtk+-3.0)
for role in source target; do
    # pkg-config emits a list of compiler/linker arguments.
    g++ -std=c++17 -Wall -Wextra -I"$work" "$here/$role.cc" -o "$work/$role" $flags
done
cd -- "$work"
touch "$work/auth"
xvfb-run -a -f "$work/auth" -s '-screen 0 1024x768x24 -nolisten tcp -noreset' python3 "$here/drive.py"
