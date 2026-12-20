#!/usr/bin/env bash
set -euo pipefail

readonly script_dir="$(
  CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1
  pwd
)"
readonly project_root="$(
  CDPATH='' cd -- "${script_dir}/../.." >/dev/null 2>&1
  pwd
)"
readonly application_manifest="${project_root}/Cargo.toml"
readonly assets_dir="${project_root}/resources/assets"
readonly deb_metadata="${script_dir}/deb"
cd -- "${project_root}"

fail() {
  printf 'oksyd package error: %s\n' "$*" >&2
  exit 1
}

require_command() {
  command -v "$1" >/dev/null 2>&1 || fail "required command is unavailable: $1"
}

for command_name in \
  cargo \
  desktop-file-validate \
  dpkg \
  dpkg-deb \
  dpkg-gencontrol \
  dpkg-shlibdeps \
  git \
  gzip \
  install \
  jq \
  lintian \
  rustc
do
  require_command "${command_name}"
done

[[ -f "${project_root}/LICENSE" ]] || fail \
  "LICENSE is required before producing a redistributable package"

if [[ -n "$(git -C "${project_root}" status --porcelain --untracked-files=normal)" ]]; then
  fail "release packages must be built from a clean Git worktree"
fi

metadata="$(cargo metadata --format-version 1 --no-deps --locked)"
version="$(jq -er '.packages[] | select(.name == "oksyd") | .version' <<<"${metadata}")"
target_dir="$(jq -er '.target_directory' <<<"${metadata}")"
deb_version="$(bash "${deb_metadata}/version.sh" "${version}")"

if [[ "${GITHUB_REF_TYPE:-}" == "tag" && "${GITHUB_REF_NAME:-}" != "$version" ]]; then
  fail "release tag ${GITHUB_REF_NAME:-<unset>} does not match Cargo version $version"
fi

readonly rust_host="$(
  rustc -vV | sed -n 's/^host: //p'
)"
case "${rust_host}" in
  x86_64-unknown-linux-gnu)
    readonly deb_architecture="amd64"
    ;;
  *)
    fail "unsupported Debian build host: ${rust_host}"
    ;;
esac

desktop-file-validate \
  "${assets_dir}/io.oksyd.Oksyd.desktop"

cargo build \
  --locked \
  --release \
  --bin oksyd \
  --bin oksyd-native \
  --manifest-path "${application_manifest}"

package_work_dir="$(mktemp -d -t oksyd-deb.XXXXXXXXXX)"
readonly package_work_dir
cleanup() {
  if [[ -n "${package_work_dir}" ]] && [[ -d "${package_work_dir}" ]]; then
    rm -rf -- "${package_work_dir}"
  fi
}
trap cleanup EXIT

readonly package_root="${package_work_dir}/debian/oksyd"
install -d -m 0755 "${package_root}/DEBIAN"
for binary in oksyd oksyd-native; do
  install -D -m 0755 "${target_dir}/release/${binary}" "${package_root}/usr/bin/${binary}"
done
install -D -m 0644 \
  "${assets_dir}/io.oksyd.Oksyd.desktop" \
  "${package_root}/usr/share/applications/io.oksyd.Oksyd.desktop"
install -D -m 0644 \
  "${assets_dir}/io.oksyd.Oksyd.svg" \
  "${package_root}/usr/share/icons/hicolor/scalable/apps/io.oksyd.Oksyd.svg"
install -D -m 0644 \
  "${assets_dir}/io.oksyd.Oksyd-symbolic.svg" \
  "${package_root}/usr/share/icons/hicolor/symbolic/apps/io.oksyd.Oksyd-symbolic.svg"

for icon_size in 16 24 32 48 64 128 256; do
  install -D -m 0644 \
    "${assets_dir}/hicolor/${icon_size}x${icon_size}/apps/io.oksyd.Oksyd.png" \
    "${package_root}/usr/share/icons/hicolor/${icon_size}x${icon_size}/apps/io.oksyd.Oksyd.png"
done

source_date_epoch="$(git log -1 --format=%ct)"
export SOURCE_DATE_EPOCH="${source_date_epoch}"
readonly doc_dir="${package_root}/usr/share/doc/oksyd"
install -D -m 0644 "${deb_metadata}/copyright" "${doc_dir}/copyright"
gzip -9n <"${project_root}/README.md" >"${doc_dir}/README.md.gz"

# dpkg tools resolve debian/control and substvars relative to the source tree.
(
  cd -- "${package_work_dir}"
  install -m 0644 "${deb_metadata}/control" debian/control
  maintainer="$(sed -n 's/^Maintainer: //p' debian/control)"
  released="$(LC_ALL=C date -u -R --date="@${source_date_epoch}")"
  printf 'oksyd (%s) resolute; urgency=medium\n\n  * Upstream release %s.\n\n -- %s  %s\n' \
    "${deb_version}" "${version}" "${maintainer}" "${released}" >debian/changelog
  gzip -9n <debian/changelog >"${doc_dir}/changelog.Debian.gz"
  dpkg-shlibdeps --package=oksyd -Tdebian/substvars \
    debian/oksyd/usr/bin/oksyd debian/oksyd/usr/bin/oksyd-native
  grep -q '^shlibs:Depends=.' debian/substvars || fail "missing shared library dependencies"
  dpkg-gencontrol -poksyd -Pdebian/oksyd
)
find "${package_root}" -exec touch --no-dereference --date="@${source_date_epoch}" {} +

readonly output_dir="${project_root}/dist"
readonly filename="oksyd_${deb_version}_${deb_architecture}.deb"
readonly output_path="${output_dir}/${filename}"
readonly temporary_output="${package_work_dir}/${filename}"
install -d -m 0755 "${output_dir}"
dpkg-deb \
  --build \
  --root-owner-group \
  --compression=xz \
  --compression-level=9 \
  "${package_root}" \
  "${temporary_output}"
dpkg-deb --info "${temporary_output}" >/dev/null
dpkg-deb --contents "${temporary_output}" >/dev/null
lintian --fail-on error -- "${temporary_output}"
install -m 0644 "${temporary_output}" "${output_path}"

printf '%s\n' "${output_path}"
