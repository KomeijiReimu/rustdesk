#!/bin/bash
set -euo pipefail
ulimit -c 0
[[ $EUID == 0 && $$ == 1 && $GITHUB_ACTIONS == true && $RUNNER_ENVIRONMENT == github-hosted && $IMAGE_OS == ubuntu24 ]]
[[ $ORIGINAL_PID != "$(readlink /proc/self/ns/pid)" && $ORIGINAL_NET != "$(readlink /proc/self/ns/net)" && $ORIGINAL_MNT != "$(readlink /proc/self/ns/mnt)" ]]
[[ $PWD == /opt/rd-qa && $RUNNER_OS == Linux && $(uname -m) == x86_64 && $# == 1 ]]
umask 077
mount -n -t tmpfs -o mode=0700,nodev,nosuid tmpfs /root
mount -n -t tmpfs -o mode=0755,nodev,nosuid tmpfs /home
mount -n -t tmpfs -o mode=0755,nodev,nosuid tmpfs /run
mount -n -t tmpfs -o mode=1777,nodev,nosuid tmpfs /tmp
if [[ -L /etc/resolv.conf ]]; then
    target=$(readlink -m /etc/resolv.conf)
    [[ $target == /run/* ]]
    mkdir -p "$(dirname "$target")"
    touch "$target"
fi
mount -n --bind /dev/null /etc/resolv.conf
[[ /etc/resolv.conf -ef /dev/null && ! -S /run/dbus/system_bus_socket ]]
ip link set lo up
[[ -z $(ip route) && -z $(ip -6 route show default) ]]
case $1 in
    profile) exec /usr/bin/python3 -IBu profile/probe.py ;;
    settings) exec /usr/bin/python3 -IBu ui-run.py ;;
    desktop) exec /usr/bin/python3 -IBu desktop.py ;;
    *) exit 64 ;;
esac
