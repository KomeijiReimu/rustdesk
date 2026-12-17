#!/usr/bin/env bash
set +x
set -euo pipefail
umask 077

[[ ${GITHUB_ACTIONS-} == true && ${RUNNER_ENVIRONMENT-} == github-hosted &&
   ${RUNNER_TEMP-} == /* && $(uname -sm) == 'Linux x86_64' ]] || exit 64
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
work=$RUNNER_TEMP/work-server
out=$RUNNER_TEMP/qa-servers
mkdir -- "$work"
cd -- "$work"
export TMPDIR=$work CARGO_HOME=$work/cargo CARGO_TARGET_DIR=$work/target
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 GIT_ALLOW_PROTOCOL=https
[[ $(rustc --version) == 'rustc 1.100.1 '* && $(cargo --version) == 'cargo 1.100.1 '* ]] || {
    echo 'Expected rustc and cargo 1.100.1' >&2
    exit 1
}

# PR 734 plus the source-only diff to 9a862abfc921f749ead211d5dcdbb3f37b146291.
base=39b1b3f61b1d48da82e91ac4104dba1abcd3d452
tree=f00873b4f4db54dc251459cdbc3f62e17bb5232c
common=91e2ef68d891bed5d8d96119162aebb7debb4084
common_url=https://github.com/KomeijiReimu/hbb_common.git
git init -q server
cd server
git -c http.followRedirects=false fetch -q --depth=1 --no-tags \
    https://github.com/rustdesk/rustdesk-server.git "$base"
[[ $(git rev-parse FETCH_HEAD) == "$base" ]]
git read-tree "$base"
git apply --unidiff-zero --cached --whitespace=error "$here/9a862ab.patch"
[[ $(git write-tree) == "$tree" && $(git rev-parse :libs/hbb_common) == "$common" ]]
git checkout-index --all
[[ $(git config -f .gitmodules --get submodule.libs/hbb_common.url) == "$common_url" ]]
git init -q libs/hbb_common
git -C libs/hbb_common -c http.followRedirects=false fetch -q --depth=1 --no-tags "$common_url" "$common"
git -C libs/hbb_common checkout -q --detach "$common"
[[ $(git -C libs/hbb_common rev-parse HEAD) == "$common" ]]
printf 'Verified server tree %s, hbb_common %s\n' "$tree" "$common"

# SQLx checks the schema shipped in the pinned upstream tree, not a running server.
DATABASE_URL="sqlite://$PWD/db_v2.sqlite3" SODIUM_USE_PKG_CONFIG=1 \
    cargo build --locked --release --bin hbbs
cd "$work"

# OSS 1.1.16 plus only src/relay_server.rs from d0edb19736df22829603f954ceed4b838740186a.
relay_base=73523b31cfd25d77dee862e6fc9f5e1fb5e485ef
relay_tree=6a42b4c8c7795074658b30302124ceaa684d564e
relay_common=83419b6549636ee39dacef7776c473f5802e08d6
relay_common_url=https://github.com/rustdesk/hbb_common
git init -q relay
cd relay
git -c http.followRedirects=false fetch -q --depth=1 --no-tags \
    https://github.com/rustdesk/rustdesk-server.git "$relay_base"
[[ $(git rev-parse FETCH_HEAD) == "$relay_base" && $(git rev-parse "$relay_base:libs/hbb_common") == "$relay_common" ]]
git read-tree "$relay_base"
[[ $(sha256sum < "$here/relay.patch") == '7015afef6a0bdf99efcbf883bf73852f85df0e356b5cfbdfb16faa3c6702c984  -' ]]
git apply --unidiff-zero --cached --whitespace=error "$here/relay.patch"
[[ $(git write-tree) == "$relay_tree" && $(git rev-parse :libs/hbb_common) == "$relay_common" ]]
git checkout-index --all
[[ $(git config -f .gitmodules --get submodule.libs/hbb_common.url) == "$relay_common_url" ]]
git init -q libs/hbb_common
git -C libs/hbb_common -c http.followRedirects=false fetch -q --depth=1 --no-tags "$relay_common_url.git" "$relay_common"
git -C libs/hbb_common checkout -q --detach "$relay_common"
[[ $(git -C libs/hbb_common rev-parse HEAD) == "$relay_common" ]]
[[ $(rustc --version) == 'rustc 1.100.1 '* && $(cargo --version) == 'cargo 1.100.1 '* ]] || {
    echo 'Expected rustc and cargo 1.100.1 for hbbr' >&2
    exit 1
}
printf 'Verified relay tree %s, hbb_common %s\n' "$relay_tree" "$relay_common"

DATABASE_URL="sqlite://$PWD/db_v2.sqlite3" SODIUM_USE_PKG_CONFIG=1 CARGO_TARGET_DIR="$work/relay-target" \
    cargo build --locked --release --bin hbbr
cd "$work"
mkdir -- "$out"
install -m 0755 target/release/hbbs relay-target/release/hbbr "$out/"
