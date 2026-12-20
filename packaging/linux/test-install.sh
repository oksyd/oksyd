#!/usr/bin/env bash
set -euo pipefail

# Run only in the disposable release container, never on the developer desktop.
[[ -f /.dockerenv && -r /artifacts/SHA256SUMS && "$EUID" == 0 ]] || exit 1
cd /artifacts
sha256sum --check --strict SHA256SUMS
packages=(oksyd_*_amd64.deb)
[[ ${#packages[@]} == 1 && -f "${packages[0]}" ]]
package="/artifacts/${packages[0]}"
version="$(dpkg-deb --field "$package" Version)"
[[ "${packages[0]}" == "oksyd_${version}_amd64.deb" ]]
[[ "$(dpkg-deb --field "$package" Architecture)" == amd64 ]]
upstream="${version%-*}"
app_version="${upstream/\~/-}"

export DEBIAN_FRONTEND=noninteractive LC_ALL=C.UTF-8
apt-get update
apt-get install -y --no-install-recommends "$package" desktop-file-utils
useradd --create-home tester

check_install() {
  [[ "$(dpkg-query -W -f='${Version}' oksyd)" == "$version" ]]
  for binary in oksyd oksyd-native; do
    [[ "$(runuser -u tester -- "/usr/bin/$binary" --version)" == "$binary $app_version" ]]
  done
  desktop-file-validate /usr/share/applications/io.oksyd.Oksyd.desktop
  local desktop
  desktop="$(runuser -u tester -- oksyd --desktop-integration-status)"
  grep -F '/usr/share/applications/io.oksyd.Oksyd.desktop (installed)' <<<"$desktop"
  grep -F '/usr/share/icons/hicolor/scalable/apps/io.oksyd.Oksyd.svg (installed)' <<<"$desktop"
  runuser -u tester -- oksyd --firefox-integration-status | grep -F '/usr/bin/oksyd-native (available)'
}

check_install
runuser -u tester -- oksyd --install-firefox-integration
manifest=/home/tester/.mozilla/native-messaging-hosts/io.oksyd.passkeys.json
grep -F '"/usr/bin/oksyd-native"' "$manifest"
fingerprint="$(sha256sum "$manifest")"
apt-get purge -y oksyd
[[ ! -e /usr/bin/oksyd && ! -e /usr/bin/oksyd-native ]]
[[ ! -e /usr/share/applications/io.oksyd.Oksyd.desktop ]]
[[ "$(sha256sum "$manifest")" == "$fingerprint" ]]

# Exercise dpkg's upgrade path even on the first release, with a local
# predecessor derived from the verified payload, not a second public asset.
dpkg-deb --raw-extract "$package" /tmp/predecessor
sed -i 's/^Version:.*/Version: 0~test/' /tmp/predecessor/DEBIAN/control
dpkg-deb --build -Znone /tmp/predecessor /tmp/predecessor.deb
dpkg --install /tmp/predecessor.deb
dpkg --install "$package"
check_install
[[ "$(sha256sum "$manifest")" == "$fingerprint" ]]
