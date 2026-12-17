#!/bin/bash
set -euo pipefail
[[ $GITHUB_ACTIONS == true && $GITHUB_REPOSITORY == KomeijiReimu/rustdesk && $RUNNER_ENVIRONMENT == github-hosted ]]
[[ $ImageOS == ubuntu24 && $RUNNER_OS == Linux && $(uname -m) == x86_64 && -z ${GH_TOKEN-} && -z ${GITHUB_TOKEN-} ]]
[[ $GITHUB_REF == refs/heads/qa/wan-desktop-5670b4b9baf7-combo && ! -e /opt/rd-qa && ! -e /usr/share/rustdesk && ! -e /usr/bin/rustdesk ]]
base=$RUNNER_TEMP/deb-input
deb=$base/rustdesk-1.5.5-x86_64.deb
[[ -f $deb && $(dpkg-deb -f "$deb" Package) == rustdesk && $(dpkg-deb -f "$deb" Architecture) == amd64 ]]
[[ $(dpkg-deb -f "$deb" Version) == 1.5.5 ]]
cd qa/wan-desktop
sudo -n install -d -m 0755 /opt/rd-qa/profile
sudo -n install -m 0644 isolate.sh settings.py ui-run.py desktop.py side.sh pixels.py net.py /opt/rd-qa/
sudo -n install -m 0644 profile/probe.py /opt/rd-qa/profile/
# Extract only the release bundle and its adjacent libraries. Never execute a package maintainer script.
dpkg-deb --extract "$deb" "$base/unpacked"
test -x "$base/unpacked/usr/share/rustdesk/rustdesk"
sudo -n cp -a "$base/unpacked/usr/share/rustdesk" /usr/share/rustdesk
sudo -n cp -a "$base/unpacked/usr/lib/rustdesk" /usr/lib/rustdesk
sudo -n ln -s /usr/share/rustdesk/rustdesk /usr/bin/rustdesk
ldd /usr/share/rustdesk/rustdesk > "$base/ldd"
ldd /usr/share/rustdesk/lib/librustdesk.so >> "$base/ldd"
if grep -F 'not found' "$base/ldd"; then exit 1; fi
sha256sum "$deb" /usr/share/rustdesk/rustdesk /usr/share/rustdesk/lib/librustdesk.so
echo 'PASS: isolated QA amd64 bundle extracted without postinst, client and core dependencies resolved'
