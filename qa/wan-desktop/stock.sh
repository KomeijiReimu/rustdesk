#!/bin/bash
set -euo pipefail
[[ $GITHUB_ACTIONS == true && $GITHUB_REPOSITORY == KomeijiReimu/rustdesk && $RUNNER_ENVIRONMENT == github-hosted ]]
[[ $ImageOS == ubuntu24 && $RUNNER_OS == Linux && $(uname -m) == x86_64 && -z ${GH_TOKEN-} && -z ${GITHUB_TOKEN-} ]]
[[ $GITHUB_REF == refs/heads/qa/wan-desktop-5670b4b9baf7-stock-only && -x /usr/bin/rustdesk && ! -e /opt/rd-qa/legacy ]]
cd "$RUNNER_TEMP/deb-input"
sudo -n install -d -m 0755 /opt/rd-qa/stock
sudo -n install -m 0755 hbbs hbbr /opt/rd-qa/stock/
sha256sum /opt/rd-qa/stock/{hbbs,hbbr}
test "$(sha256sum /opt/rd-qa/stock/hbbs | cut -d' ' -f1)" = 374c821722b04f6d7ef063c78bc5b4db7109b8b9613508822d803e31fdc5b625
test "$(sha256sum /opt/rd-qa/stock/hbbr | cut -d' ' -f1)" = 3ad04953242db5a9a78d45d41d13b9c6ecff651881e3a7f594f8b36a321e2457
