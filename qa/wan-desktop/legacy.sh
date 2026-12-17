#!/bin/bash
set -euo pipefail
[[ $GITHUB_ACTIONS == true && $GITHUB_REPOSITORY == KomeijiReimu/rustdesk && $RUNNER_ENVIRONMENT == github-hosted ]]
[[ $ImageOS == ubuntu24 && $RUNNER_OS == Linux && $(uname -m) == x86_64 && -z ${GH_TOKEN-} && -z ${GITHUB_TOKEN-} ]]
[[ $GITHUB_REF == refs/heads/qa/wan-desktop-5670b4b9baf7-supplement && -x /usr/bin/rustdesk && ! -e /opt/rd-qa/legacy ]]
cd "$RUNNER_TEMP/deb-input"
[[ $(dpkg-deb -f legacy.deb Package) == rustdesk && $(dpkg-deb -f legacy.deb Architecture) == amd64 && $(dpkg-deb -f legacy.deb Version) == 1.5.5 ]]
echo '7f1a07302e57aba7e3980d36cc325aef4022db2643624c15cfbb8d0e991eee7e  legacy.deb' | sha256sum -c -
dpkg-deb --extract legacy.deb previous
test -x previous/usr/share/rustdesk/rustdesk
ldd previous/usr/share/rustdesk/rustdesk > legacy-ldd
ldd previous/usr/share/rustdesk/lib/librustdesk.so >> legacy-ldd
if grep -F 'not found' legacy-ldd; then exit 1; fi
sudo -n install -d -m 0755 /opt/rd-qa/legacy/usr/{share,lib} /opt/rd-qa/stock
for dir in share lib; do
    sudo -n cp -a "previous/usr/$dir/rustdesk" "/opt/rd-qa/legacy/usr/$dir/rustdesk"
done
sudo -n install -m 0755 hbbs hbbr /opt/rd-qa/stock/
sha256sum /opt/rd-qa/stock/{hbbs,hbbr} /opt/rd-qa/legacy/usr/share/rustdesk/{rustdesk,lib/librustdesk.so}
test "$(sha256sum /opt/rd-qa/stock/hbbs | cut -d' ' -f1)" = 374c821722b04f6d7ef063c78bc5b4db7109b8b9613508822d803e31fdc5b625
test "$(sha256sum /opt/rd-qa/stock/hbbr | cut -d' ' -f1)" = 3ad04953242db5a9a78d45d41d13b9c6ecff651881e3a7f594f8b36a321e2457
if cmp -s /opt/rd-qa/legacy/usr/share/rustdesk/lib/librustdesk.so /usr/share/rustdesk/lib/librustdesk.so; then exit 1; fi
