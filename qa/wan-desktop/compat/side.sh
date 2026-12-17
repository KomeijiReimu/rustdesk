#!/bin/bash
set +x
set -euo pipefail
umask 077
ulimit -c 0
export PATH=/usr/bin:/bin:/usr/sbin:/sbin

# The caller has already mounted the disposable filesystems and entered
# the peer's net namespace. Exiting PID 1 tears down *all* descendants.
reject() { echo "side-guard: $1" >&2; exit 64; }
[[ ${GITHUB_ACTIONS-} == true && ${RUNNER_ENVIRONMENT-} == github-hosted &&
   $EUID == 0 && $$ == 1 && /proc/self/ns/pid -ef /proc/1/ns/pid && $# == 2 &&
   -n ${QA_OUTER_MNT-} && -n ${QA_OUTER_PID-} && -n ${QA_OUTER_NET-} &&
   $QA_OUTER_MNT != "$(readlink /proc/self/ns/mnt)" &&
   $QA_OUTER_PID != "$(readlink /proc/self/ns/pid)" &&
   $QA_OUTER_NET != "$(readlink /proc/self/ns/net)" ]] || reject namespace
source /etc/os-release
[[ $ID == ubuntu && $VERSION_ID == 24.04 && $(uname -m) == x86_64 ]] || reject image
# The two private mount views can still have the same backing X socket dir.
case $1 in
    host)       user=rdhost id=61043 display=91 screen=1024x768 ;;
    controller) user=rdctl  id=61044 display=92 screen=1440x1024 ;;
    *) reject role ;;
esac
for dir in /run /home /root /tmp; do
    # findmnt also lists the runner's hidden mount below the private tmpfs.
    mountpoint -q "$dir" && [[ $(stat -f -c %T "$dir") == tmpfs ]] || reject mount
    if [[ $(findmnt -n -o FSTYPE --mountpoint "$dir") != tmpfs ]]; then
        echo "visible tmpfs over stacked mount: $dir" >&2
    fi
done
for family in -4 -6; do
    routes=$(ip "$family" route show table all default)
    [[ -z $routes ]] || reject route
done

case $2 in old|new) ;; *) reject build ;; esac
for tree in share lib; do
    target=/usr/$tree/rustdesk
    legacy=/opt/rd-qa/legacy$target
    [[ -d $target && ! -L $target && $(findmnt -n -T "$target" -o PROPAGATION) == private ]] || reject mount
    if [[ $2 == old ]]; then
        [[ -d $legacy && ! -L $legacy && ! $target -ef $legacy ]] || reject build
        mount -n --bind "$legacy" "$target" || reject overlay
        [[ $target -ef $legacy ]] || reject overlay
    else
        [[ ! $target -ef $legacy ]] || reject overlay
    fi
done
[[ /usr/bin/rustdesk -ef /usr/share/rustdesk/rustdesk && -f /usr/share/rustdesk/lib/librustdesk.so ]] || reject build
echo "side-build: $2" >&2

home=/home/$user
runtime=/run/user/$id
[[ $(id -u "$user") == "$id" && $(id -g "$user") == "$id" &&
   $(stat -c %u "$home") == "$id" && -x /usr/bin/rustdesk ]] || reject account
cd "$home"
set -C
exec >side.log 2>&1 </dev/null
install -d -m 1777 /tmp/.X11-unix
install -d -m 0700 -o "$id" -g "$id" "$runtime"
exec setpriv --reuid="$id" --regid="$id" --clear-groups --no-new-privs \
    env -i PATH="$PATH" HOME="$home" USER="$user" LOGNAME="$user" LANG=C.UTF-8 \
    XDG_RUNTIME_DIR="$runtime" XDG_CONFIG_HOME="$home/.config" XDG_SESSION_TYPE=x11 \
    GDK_BACKEND=x11 RUSTDESK_FORCED_DISPLAY_SERVER=x11 NO_AT_BRIDGE=1 \
    LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe LP_NUM_THREADS=2 \
    RD_QA_ISOLATED_SIDE="$1" \
    timeout --foreground --kill-after=5s 600s \
    xvfb-run -n "$display" -s "-screen 0 ${screen}x24 -nolisten tcp -noreset +extension GLX" \
    dbus-run-session -- /usr/bin/python3 -IBu /opt/rd-qa/pixels.py
