#!/bin/bash
set -euo pipefail
ulimit -c 0
[[ $GITHUB_ACTIONS == true && $GITHUB_REPOSITORY == KomeijiReimu/rustdesk && $RUNNER_ENVIRONMENT == github-hosted ]]
[[ $ImageOS == ubuntu24 && $RUNNER_OS == Linux && $(uname -m) == x86_64 && -z ${GH_TOKEN-} && -z ${GITHUB_TOKEN-} ]]
[[ $GITHUB_REF == refs/heads/qa/wan-desktop-5670b4b9baf7-stock-only && $# == 1 && $1 == new-new-stock ]]
cd /opt/rd-qa
exec sudo -n /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root LANG=C.UTF-8 \
    GITHUB_ACTIONS=true RUNNER_ENVIRONMENT=github-hosted RUNNER_OS=Linux IMAGE_OS=ubuntu24 \
    ORIGINAL_PID="$(readlink /proc/self/ns/pid)" ORIGINAL_MNT="$(readlink /proc/self/ns/mnt)" ORIGINAL_NET="$(readlink /proc/self/ns/net)" \
    timeout --kill-after=5s 580s unshare --net --mount --pid --fork --kill-child --mount-proc --propagation private \
    /bin/bash /opt/rd-qa/isolate.sh "$1"
